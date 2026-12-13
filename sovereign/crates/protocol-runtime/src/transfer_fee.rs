use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::instructions::TransferFeeQuote;
use spl_token_2022::extension::transfer_fee::TransferFee;

use crate::{mint::load_mint, sysvars::read_clock, token_vault::TokenVaultBalances, RuntimeError};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActiveTransferFee {
    quote: TransferFeeQuote,
    schedule: Option<TransferFee>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenTransferAmounts {
    pub gross: u64,
    pub withheld: u64,
    pub net: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenAccountSnapshot {
    pub address: Pubkey,
    pub balances: TokenVaultBalances,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenTransferPlan {
    amounts: TokenTransferAmounts,
    expected_source: TokenAccountSnapshot,
    expected_destination: TokenAccountSnapshot,
}

impl TokenTransferPlan {
    fn new(
        amounts: TokenTransferAmounts,
        source: TokenAccountSnapshot,
        destination: TokenAccountSnapshot,
    ) -> Result<Self, RuntimeError> {
        if source.address == destination.address {
            return Err(RuntimeError::AccountRelationship);
        }
        let source_spendable = source
            .balances
            .spendable_tokens
            .checked_sub(amounts.gross)
            .ok_or(RuntimeError::InsufficientTokenBalance)?;
        let destination_spendable = destination
            .balances
            .spendable_tokens
            .checked_add(amounts.net)
            .ok_or(RuntimeError::TokenCreditOverflow)?;
        let destination_withheld = destination
            .balances
            .withheld_tokens
            .checked_add(amounts.withheld)
            .ok_or(RuntimeError::TransferFeeCalculationFailed)?;
        Ok(Self {
            amounts,
            expected_source: TokenAccountSnapshot {
                balances: TokenVaultBalances {
                    spendable_tokens: source_spendable,
                    ..source.balances
                },
                ..source
            },
            expected_destination: TokenAccountSnapshot {
                balances: TokenVaultBalances {
                    spendable_tokens: destination_spendable,
                    withheld_tokens: destination_withheld,
                },
                ..destination
            },
        })
    }

    pub fn amounts(&self) -> TokenTransferAmounts {
        self.amounts
    }

    pub(crate) fn expected_accounts(&self) -> [TokenAccountSnapshot; 2] {
        [self.expected_source, self.expected_destination]
    }

    pub fn validate_post_transfer(
        &self,
        source: TokenAccountSnapshot,
        destination: TokenAccountSnapshot,
    ) -> Result<TokenTransferAmounts, RuntimeError> {
        if source.address != self.expected_source.address
            || destination.address != self.expected_destination.address
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if source.balances != self.expected_source.balances
            || destination.balances != self.expected_destination.balances
        {
            return Err(RuntimeError::TransferFeeBalanceMismatch);
        }
        Ok(self.amounts)
    }
}

impl ActiveTransferFee {
    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    pub(crate) fn has_transfer_fee_config(&self) -> bool {
        self.schedule.is_some()
    }

    pub fn plan_transfer(
        &self,
        gross: u64,
        source: TokenAccountSnapshot,
        destination: TokenAccountSnapshot,
    ) -> Result<TokenTransferPlan, RuntimeError> {
        TokenTransferPlan::new(self.for_gross(gross)?, source, destination)
    }

    pub fn plan_exact_net_transfer(
        &self,
        net: u64,
        gross_limit: u64,
        source: TokenAccountSnapshot,
        destination: TokenAccountSnapshot,
    ) -> Result<TokenTransferPlan, RuntimeError> {
        TokenTransferPlan::new(self.for_exact_net(net, gross_limit)?, source, destination)
    }

    pub fn quote(&self) -> TransferFeeQuote {
        self.quote
    }

    pub fn validate_quote(&self, quoted: &TransferFeeQuote) -> Result<(), RuntimeError> {
        if *quoted != self.quote {
            return Err(RuntimeError::TransferFeeQuoteStale);
        }
        Ok(())
    }

    pub fn for_gross(&self, gross: u64) -> Result<TokenTransferAmounts, RuntimeError> {
        let withheld = match self.schedule {
            Some(schedule) => schedule
                .calculate_fee(gross)
                .ok_or(RuntimeError::TransferFeeCalculationFailed)?,
            None => 0,
        };
        let net = gross
            .checked_sub(withheld)
            .ok_or(RuntimeError::TransferFeeCalculationFailed)?;
        Ok(TokenTransferAmounts {
            gross,
            withheld,
            net,
        })
    }

    pub fn for_exact_net(
        &self,
        net: u64,
        gross_limit: u64,
    ) -> Result<TokenTransferAmounts, RuntimeError> {
        let gross = match self.schedule {
            Some(schedule) => schedule
                .calculate_pre_fee_amount(net)
                .ok_or(RuntimeError::InverseTransferFeeFailed)?,
            None => net,
        };
        if gross > gross_limit {
            return Err(RuntimeError::InverseTransferFeeFailed);
        }
        let amounts = self
            .for_gross(gross)
            .map_err(|_| RuntimeError::InverseTransferFeeFailed)?;
        if amounts.net != net {
            return Err(RuntimeError::InverseTransferFeeFailed);
        }
        Ok(amounts)
    }
}

pub fn load_transfer_fee(
    mint_account: &AccountInfo<'_>,
    expected_mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<ActiveTransferFee, RuntimeError> {
    load_transfer_fee_with_epoch(mint_account, expected_mint, token_program, || {
        read_clock().map(|clock| clock.epoch)
    })
}

pub fn validate_transfer_fee_quote(
    mint_account: &AccountInfo<'_>,
    expected_mint: &Pubkey,
    token_program: &Pubkey,
    quoted: &TransferFeeQuote,
) -> Result<ActiveTransferFee, RuntimeError> {
    let active = load_transfer_fee(mint_account, expected_mint, token_program)?;
    active.validate_quote(quoted)?;
    Ok(active)
}

pub(crate) fn load_transfer_fee_with_epoch(
    mint_account: &AccountInfo<'_>,
    expected_mint: &Pubkey,
    token_program: &Pubkey,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<ActiveTransferFee, RuntimeError> {
    let mint = load_mint(mint_account, expected_mint, token_program)?;
    let Some(config) = mint.transfer_fee_config else {
        return Ok(ActiveTransferFee {
            quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
            schedule: None,
        });
    };
    let epoch = read_epoch()?;
    let schedule = *config.get_epoch_fee(epoch);
    Ok(ActiveTransferFee {
        quote: TransferFeeQuote {
            epoch,
            basis_points: schedule.transfer_fee_basis_points.into(),
            maximum_fee: schedule.maximum_fee.into(),
        },
        schedule: Some(schedule),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mint::tests::{base_mint, mint_bytes};
    use solana_program_error::ProgramError;
    use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
    use spl_token_2022::extension::transfer_fee::TransferFeeConfig;

    fn config() -> TransferFeeConfig {
        TransferFeeConfig {
            older_transfer_fee: TransferFee {
                epoch: 0.into(),
                transfer_fee_basis_points: 100.into(),
                maximum_fee: 7.into(),
            },
            newer_transfer_fee: TransferFee {
                epoch: 42.into(),
                transfer_fee_basis_points: 250.into(),
                maximum_fee: 19.into(),
            },
            ..TransferFeeConfig::default()
        }
    }

    fn active_fee(basis_points: u16, maximum_fee: u64) -> ActiveTransferFee {
        ActiveTransferFee {
            quote: TransferFeeQuote {
                epoch: 7,
                basis_points,
                maximum_fee,
            },
            schedule: Some(TransferFee {
                epoch: 0.into(),
                transfer_fee_basis_points: basis_points.into(),
                maximum_fee: maximum_fee.into(),
            }),
        }
    }

    fn snapshot(address: u8, spendable_tokens: u64, withheld_tokens: u64) -> TokenAccountSnapshot {
        TokenAccountSnapshot {
            address: Pubkey::new_from_array([address; 32]),
            balances: TokenVaultBalances {
                spendable_tokens,
                withheld_tokens,
            },
        }
    }

    #[test]
    fn transfer_plan_checks_exact_debit_credit_and_withheld_changes() {
        let active = active_fee(100, 7);
        let source = snapshot(1, 1000, 13);
        let destination = snapshot(2, 2000, 17);
        let plan = active.plan_transfer(101, source, destination).unwrap();
        let amounts = TokenTransferAmounts {
            gross: 101,
            withheld: 2,
            net: 99,
        };
        assert_eq!(plan.amounts(), amounts);
        assert_eq!(
            plan.validate_post_transfer(snapshot(1, 899, 13), snapshot(2, 2099, 19)),
            Ok(amounts)
        );
        assert_eq!(source, snapshot(1, 1000, 13));
        assert_eq!(destination, snapshot(2, 2000, 17));
        for (source, destination) in [
            (snapshot(1, 900, 13), snapshot(2, 2099, 19)),
            (snapshot(1, 898, 13), snapshot(2, 2099, 19)),
            (snapshot(1, 899, 12), snapshot(2, 2099, 19)),
            (snapshot(1, 899, 14), snapshot(2, 2099, 19)),
            (snapshot(1, 899, 13), snapshot(2, 2098, 19)),
            (snapshot(1, 899, 13), snapshot(2, 2100, 19)),
            (snapshot(1, 899, 13), snapshot(2, 2099, 18)),
            (snapshot(1, 899, 13), snapshot(2, 2099, 20)),
        ] {
            assert_eq!(
                plan.validate_post_transfer(source, destination),
                Err(RuntimeError::TransferFeeBalanceMismatch)
            );
        }
        assert_eq!(
            plan.validate_post_transfer(snapshot(3, 899, 13), snapshot(2, 2099, 19)),
            Err(RuntimeError::AccountRelationship)
        );
        assert_eq!(
            plan.validate_post_transfer(snapshot(1, 899, 13), snapshot(3, 2099, 19)),
            Err(RuntimeError::AccountRelationship)
        );
    }

    #[test]
    fn transfer_plans_reject_aliases_insufficient_funds_and_credit_overflow() {
        let active = active_fee(100, 7);
        assert_eq!(
            active.plan_transfer(0, snapshot(1, 0, 0), snapshot(1, 0, 0)),
            Err(RuntimeError::AccountRelationship)
        );
        assert_eq!(
            active.plan_transfer(2, snapshot(1, 1, 100), snapshot(2, 0, 0)),
            Err(RuntimeError::InsufficientTokenBalance)
        );
        assert_eq!(
            active.plan_transfer(2, snapshot(1, 2, 0), snapshot(2, u64::MAX, 0)),
            Err(RuntimeError::TokenCreditOverflow)
        );
        assert_eq!(
            active.plan_transfer(2, snapshot(1, 2, 0), snapshot(2, 0, u64::MAX)),
            Err(RuntimeError::TransferFeeCalculationFailed)
        );
        let boundary = active
            .plan_transfer(
                2,
                snapshot(1, 2, u64::MAX),
                snapshot(2, u64::MAX - 1, u64::MAX - 1),
            )
            .unwrap();
        assert_eq!(
            boundary
                .validate_post_transfer(snapshot(1, 0, u64::MAX), snapshot(2, u64::MAX, u64::MAX)),
            Ok(TokenTransferAmounts {
                gross: 2,
                withheld: 1,
                net: 1
            })
        );
        let zero_net = active
            .plan_transfer(1, snapshot(1, 1, 0), snapshot(2, u64::MAX, 0))
            .unwrap();
        assert_eq!(
            zero_net.validate_post_transfer(snapshot(1, 0, 0), snapshot(2, u64::MAX, 1)),
            Ok(TokenTransferAmounts {
                gross: 1,
                withheld: 1,
                net: 0
            })
        );
        let no_fee = ActiveTransferFee {
            quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
            schedule: None,
        };
        let maximum = no_fee
            .plan_transfer(u64::MAX, snapshot(1, u64::MAX, 0), snapshot(2, 0, 0))
            .unwrap();
        assert_eq!(
            maximum.validate_post_transfer(snapshot(1, 0, 0), snapshot(2, u64::MAX, 0)),
            Ok(TokenTransferAmounts {
                gross: u64::MAX,
                withheld: 0,
                net: u64::MAX
            })
        );
    }

    #[test]
    fn exact_net_plan_leaves_unused_sell_input_and_preserves_existing_surplus() {
        let active = active_fee(100, 7);
        let source = snapshot(1, 1000, 13);
        let vault = snapshot(2, 5000, 17);
        let gross_limit = 500;
        let plan = active
            .plan_exact_net_transfer(99, gross_limit, source, vault)
            .unwrap();
        assert_eq!(
            plan.amounts(),
            TokenTransferAmounts {
                gross: 100,
                withheld: 1,
                net: 99
            }
        );
        assert_eq!(gross_limit - plan.amounts().gross, 400);
        assert_eq!(
            plan.validate_post_transfer(snapshot(1, 900, 13), snapshot(2, 5099, 18)),
            Ok(plan.amounts())
        );
        assert_eq!(
            plan.validate_post_transfer(snapshot(1, 500, 13), snapshot(2, 5099, 18)),
            Err(RuntimeError::TransferFeeBalanceMismatch)
        );
        assert_eq!(
            plan.validate_post_transfer(snapshot(1, 900, 13), snapshot(2, 99, 18)),
            Err(RuntimeError::TransferFeeBalanceMismatch)
        );
        assert_eq!(
            active.plan_exact_net_transfer(99, 99, source, vault),
            Err(RuntimeError::InverseTransferFeeFailed)
        );
        assert_eq!(
            active.plan_exact_net_transfer(99, gross_limit, snapshot(1, 99, 13), vault),
            Err(RuntimeError::InsufficientTokenBalance)
        );
        assert_eq!(
            active.plan_exact_net_transfer(99, gross_limit, source, snapshot(2, u64::MAX - 98, 17)),
            Err(RuntimeError::TokenCreditOverflow)
        );
    }

    #[test]
    fn gross_amounts_use_ceiling_fees_caps_and_checked_maximum_width_values() {
        let active = active_fee(100, 7);
        for (gross, withheld, net) in [
            (0, 0, 0),
            (1, 1, 0),
            (100, 1, 99),
            (101, 2, 99),
            (700, 7, 693),
            (701, 7, 694),
            (u64::MAX, 7, u64::MAX - 7),
        ] {
            assert_eq!(
                active.for_gross(gross),
                Ok(TokenTransferAmounts {
                    gross,
                    withheld,
                    net
                })
            );
        }
        let maximum = active_fee(9999, u64::MAX).for_gross(u64::MAX).unwrap();
        assert_eq!(maximum.net, u64::MAX / 10000);
        assert_eq!(maximum.withheld, u64::MAX - maximum.net);
        for active in [
            active_fee(0, u64::MAX),
            active_fee(9999, 0),
            ActiveTransferFee {
                quote: TransferFeeQuote {
                    epoch: 0,
                    basis_points: 0,
                    maximum_fee: 0,
                },
                schedule: None,
            },
        ] {
            assert_eq!(
                active.for_gross(u64::MAX),
                Ok(TokenTransferAmounts {
                    gross: u64::MAX,
                    withheld: 0,
                    net: u64::MAX
                })
            );
            assert_eq!(
                active.for_exact_net(u64::MAX, u64::MAX),
                active.for_gross(u64::MAX)
            );
        }
    }

    #[test]
    fn inverse_amounts_are_exact_minimal_and_within_the_gross_limit() {
        for basis_points in [0, 1, 100, 3333, 9999] {
            for maximum_fee in [0, 1, 7, u64::MAX] {
                let active = active_fee(basis_points, maximum_fee);
                for net in 0..64 {
                    let amounts = active.for_exact_net(net, u64::MAX).unwrap();
                    assert_eq!(amounts.net, net);
                    assert_eq!(amounts.gross - amounts.withheld, net);
                    assert_eq!(active.for_gross(amounts.gross).unwrap(), amounts);
                    assert_eq!(active.for_exact_net(net, amounts.gross), Ok(amounts));
                    if amounts.gross > 0 {
                        assert!(active.for_gross(amounts.gross - 1).unwrap().net < net);
                        assert_eq!(
                            active.for_exact_net(net, amounts.gross - 1),
                            Err(RuntimeError::InverseTransferFeeFailed)
                        );
                    }
                }
            }
        }
        let active = active_fee(100, 7);
        assert_eq!(
            active.for_exact_net(u64::MAX, u64::MAX),
            Err(RuntimeError::InverseTransferFeeFailed)
        );
        assert_eq!(
            active.for_exact_net(u64::MAX - 7, u64::MAX).unwrap().gross,
            u64::MAX
        );
        assert_eq!(active.for_exact_net(99, 101).unwrap().gross, 100);
    }

    #[test]
    fn epoch_schedule_selection_and_quote_matching_are_exact() {
        let key = Pubkey::new_from_array([1; 32]);
        let program = TOKEN_2022_PROGRAM;
        let mut data = mint_bytes(base_mint(), Some(config()));
        let mut lamports = 1;
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &program,
            false,
            0,
        );
        for epoch in [0, 41, 42, 43, u64::MAX] {
            let active =
                load_transfer_fee_with_epoch(&account, &key, &program, || Ok(epoch)).unwrap();
            let (basis_points, maximum_fee) = if epoch < 42 { (100, 7) } else { (250, 19) };
            let expected = TransferFeeQuote {
                epoch,
                basis_points,
                maximum_fee,
            };
            assert_eq!(active.quote(), expected);
            assert_eq!(active.validate_quote(&expected), Ok(()));
            for invalid in [
                TransferFeeQuote {
                    epoch: epoch ^ 1,
                    ..expected
                },
                TransferFeeQuote {
                    basis_points: basis_points ^ 1,
                    ..expected
                },
                TransferFeeQuote {
                    maximum_fee: maximum_fee ^ 1,
                    ..expected
                },
            ] {
                assert_eq!(
                    active.validate_quote(&invalid),
                    Err(RuntimeError::TransferFeeQuoteStale)
                );
            }
        }
        assert_eq!(
            load_transfer_fee(&account, &key, &program),
            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
    }

    #[test]
    fn schedule_loading_revalidates_mint_state_and_propagates_clock_errors() {
        let key = Pubkey::new_from_array([1; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        let program = TOKEN_2022_PROGRAM;
        let mut data = mint_bytes(base_mint(), Some(config()));
        let mut lamports = 1;
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &program,
            false,
            0,
        );
        let original = load_transfer_fee_with_epoch(&account, &key, &program, || Ok(42)).unwrap();
        assert_eq!(
            load_transfer_fee_with_epoch(&account, &key, &program, || Err(RuntimeError::Program(
                ProgramError::InvalidArgument
            ))),
            Err(RuntimeError::Program(ProgramError::InvalidArgument))
        );
        assert_eq!(
            validate_transfer_fee_quote(&account, &key, &program, &original.quote()),
            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
        let held = account.try_borrow_mut_data().unwrap();
        assert_eq!(
            load_transfer_fee_with_epoch(&account, &wrong, &program, || panic!(
                "mint identity must precede clock retrieval"
            )),
            Err(RuntimeError::Abi(
                sovereign_protocol_abi::AbiError::AddressMismatch
            ))
        );
        assert_eq!(
            load_transfer_fee_with_epoch(&account, &key, &program, || panic!(
                "mint borrowing must precede clock retrieval"
            )),
            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
        );
        drop(held);
        let mut changed = config();
        changed.newer_transfer_fee.maximum_fee = 20.into();
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&mint_bytes(base_mint(), Some(changed)));
        let refreshed = load_transfer_fee_with_epoch(&account, &key, &program, || Ok(42)).unwrap();
        assert_eq!(refreshed.quote().maximum_fee, 20);
        assert_eq!(
            refreshed.validate_quote(&original.quote()),
            Err(RuntimeError::TransferFeeQuoteStale)
        );
        changed.transfer_fee_config_authority = Some(key).try_into().unwrap();
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&mint_bytes(base_mint(), Some(changed)));
        assert_eq!(
            load_transfer_fee_with_epoch(&account, &key, &program, || panic!(
                "unsafe mint policy must precede clock retrieval"
            )),
            Err(RuntimeError::MintPolicy)
        );
    }

    #[test]
    fn absent_fee_extension_has_one_zero_quote_but_zero_fee_config_uses_clock() {
        let key = Pubkey::new_from_array([1; 32]);
        let zero = TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let mut data = mint_bytes(base_mint(), None);
            let mut lamports = 1;
            let account = AccountInfo::new(
                &key,
                false,
                false,
                &mut lamports,
                &mut data,
                &program,
                false,
                0,
            );
            let active = load_transfer_fee_with_epoch(&account, &key, &program, || {
                panic!("no-extension quote must not depend on epoch")
            })
            .unwrap();
            assert_eq!(active.quote(), zero);
            assert_eq!(
                validate_transfer_fee_quote(&account, &key, &program, &zero),
                Ok(active)
            );
            for invalid in [
                TransferFeeQuote { epoch: 1, ..zero },
                TransferFeeQuote {
                    basis_points: 1,
                    ..zero
                },
                TransferFeeQuote {
                    maximum_fee: 1,
                    ..zero
                },
            ] {
                assert_eq!(
                    validate_transfer_fee_quote(&account, &key, &program, &invalid),
                    Err(RuntimeError::TransferFeeQuoteStale)
                );
            }
        }
        let program = TOKEN_2022_PROGRAM;
        let mut data = mint_bytes(base_mint(), Some(TransferFeeConfig::default()));
        let mut lamports = 1;
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &program,
            false,
            0,
        );
        let active = load_transfer_fee_with_epoch(&account, &key, &program, || Ok(99)).unwrap();
        assert_eq!(active.quote(), TransferFeeQuote { epoch: 99, ..zero });
        assert_eq!(
            active.validate_quote(&zero),
            Err(RuntimeError::TransferFeeQuoteStale)
        );
    }
}
