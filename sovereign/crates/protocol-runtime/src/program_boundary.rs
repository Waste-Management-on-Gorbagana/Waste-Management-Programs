use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use sovereign_engine_math::MathError;
use sovereign_protocol_abi::errors::{CoordinatorError, EngineError};

use crate::{dispatch::ProgramIds, RuntimeError};

#[derive(Clone, Copy)]
enum CoreProgram {
    Coordinator,
    Engine,
}

pub fn process_coordinator(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    crate::dispatch::process_coordinator(program_id, ids, accounts, data)
        .map_err(|error| program_error(CoreProgram::Coordinator, error))
}

pub fn process_coordinator_with_genesis(
    program_id: &Pubkey,
    ids: &ProgramIds,
    genesis_authority: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    crate::dispatch::process_coordinator_with_genesis(
        program_id,
        ids,
        genesis_authority,
        accounts,
        data,
    )
    .map_err(|error| program_error(CoreProgram::Coordinator, error))
}

pub fn process_engine(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    crate::dispatch::process_engine(program_id, ids, accounts, data)
        .map_err(|error| program_error(CoreProgram::Engine, error))
}

#[cfg(feature = "business-cleanup-fixture")]
pub fn process_coordinator_unused_cleanup(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    crate::business_cleanup::coordinator(program_id, ids, accounts, data)
        .map_err(|error| program_error(CoreProgram::Coordinator, error))
}

#[cfg(feature = "business-settlement-fixture")]
pub fn process_coordinator_business_drain(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let result = if data.starts_with(&sovereign_protocol_abi::events::EVENT_CPI_PREFIX) {
        crate::business_settlement::drain::process_event(program_id, ids, accounts, data)
    } else {
        crate::business_settlement::drain::coordinator(program_id, ids, accounts, data)
    };
    result.map_err(|error| program_error(CoreProgram::Coordinator, error))
}

#[cfg(feature = "business-settlement-fixture")]
pub fn process_coordinator_business_page(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let result = if data.starts_with(&sovereign_protocol_abi::events::EVENT_CPI_PREFIX) {
        crate::business_settlement::pages::process_event(program_id, ids, accounts, data)
    } else {
        crate::business_settlement::pages::coordinator(program_id, ids, accounts, data)
    };
    result.map_err(|error| program_error(CoreProgram::Coordinator, error))
}

#[cfg(feature = "business-settlement-fixture")]
pub fn process_coordinator_business_finalize(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let result = if data.starts_with(&sovereign_protocol_abi::events::EVENT_CPI_PREFIX) {
        crate::business_settlement::finalize::process_event(program_id, ids, accounts, data)
    } else {
        crate::business_settlement::finalize::coordinator(program_id, ids, accounts, data)
    };
    result.map_err(|error| program_error(CoreProgram::Coordinator, error))
}

fn program_error(program: CoreProgram, error: RuntimeError) -> ProgramError {
    let custom = |coordinator: CoordinatorError, engine: EngineError| {
        ProgramError::Custom(match program {
            CoreProgram::Coordinator => coordinator.code(),
            CoreProgram::Engine => engine.code(),
        })
    };
    match error {
        RuntimeError::FeePolicyRevisionMismatch => ProgramError::InvalidAccountData,
        RuntimeError::FeePolicyTradingUnavailable => custom(
            CoordinatorError::InvalidTradingMode,
            EngineError::PoolNotTrading,
        ),
        RuntimeError::FeePolicy(error) => {
            use sovereign_engine_math::fee_policy::FeePolicyError;
            match error {
                FeePolicyError::Math(error) => program_error(program, RuntimeError::Math(error)),
                FeePolicyError::ArithmeticOverflow => custom(
                    CoordinatorError::ArithmeticOverflow,
                    EngineError::ArithmeticOverflow,
                ),
                FeePolicyError::TraderFeeExceeded => custom(
                    CoordinatorError::SwapFeeExceedsTraderMaximum,
                    EngineError::FeeOutOfRange,
                ),
                FeePolicyError::FeeExceedsProtocolCap => custom(
                    CoordinatorError::SwapFeeOutOfRange,
                    EngineError::FeeOutOfRange,
                ),
                FeePolicyError::InvalidExposure => custom(
                    CoordinatorError::EngineStateMismatch,
                    EngineError::AccountingMismatch,
                ),
                FeePolicyError::InsufficientBudget => ProgramError::InsufficientFunds,
                FeePolicyError::InvalidInventory
                | FeePolicyError::InvalidTierCount
                | FeePolicyError::InvalidThreshold
                | FeePolicyError::InvalidFee
                | FeePolicyError::InvalidAmount
                | FeePolicyError::BuyNoFill => ProgramError::InvalidArgument,
            }
        }
        RuntimeError::Program(error) => error,
        RuntimeError::Coordinator(error) => match program {
            CoreProgram::Coordinator => ProgramError::Custom(error.code()),
            CoreProgram::Engine => ProgramError::InvalidAccountData,
        },
        RuntimeError::Engine(error) => match program {
            CoreProgram::Engine => ProgramError::Custom(error.code()),
            CoreProgram::Coordinator => ProgramError::InvalidAccountData,
        },
        RuntimeError::WrongProgram => ProgramError::IncorrectProgramId,
        RuntimeError::OperationMismatch => ProgramError::InvalidInstructionData,
        RuntimeError::UnsupportedTokenProgram => custom(
            CoordinatorError::UnsupportedTokenProgram,
            EngineError::UnsupportedTokenProgram,
        ),
        RuntimeError::UnsupportedMintExtension => match program {
            CoreProgram::Coordinator => {
                ProgramError::Custom(CoordinatorError::UnsupportedMintExtension.code())
            }
            CoreProgram::Engine => ProgramError::InvalidAccountData,
        },
        RuntimeError::UnsafeFreezeAuthority => match program {
            CoreProgram::Coordinator => {
                ProgramError::Custom(CoordinatorError::UnsafeFreezeAuthority.code())
            }
            CoreProgram::Engine => ProgramError::InvalidAccountData,
        },
        RuntimeError::GorVaultInsolvent => custom(
            CoordinatorError::EngineStateMismatch,
            EngineError::GorVaultInsolvent,
        ),
        RuntimeError::TokenVaultInsolvent => custom(
            CoordinatorError::EngineStateMismatch,
            EngineError::TokenVaultInsolvent,
        ),
        RuntimeError::VaultAccountingMismatch => custom(
            CoordinatorError::EngineStateMismatch,
            EngineError::AccountingMismatch,
        ),
        RuntimeError::TransferFeeQuoteStale => custom(
            CoordinatorError::TransferFeeQuoteStale,
            EngineError::TransferFeeQuoteStale,
        ),
        RuntimeError::TransferFeeCalculationFailed => custom(
            CoordinatorError::TransferFeeCalculationFailed,
            EngineError::TransferFeeCalculationFailed,
        ),
        RuntimeError::TransferFeeBalanceMismatch => custom(
            CoordinatorError::TransferFeeBalanceMismatch,
            EngineError::TransferFeeBalanceMismatch,
        ),
        RuntimeError::SellSlippageExceeded => custom(
            CoordinatorError::SlippageExceeded,
            EngineError::SellSlippageExceeded,
        ),
        RuntimeError::BuySlippageExceeded => custom(
            CoordinatorError::SlippageExceeded,
            EngineError::BuySlippageExceeded,
        ),
        RuntimeError::Math(MathError::ArithmeticOverflow) | RuntimeError::TokenCreditOverflow => {
            custom(
                CoordinatorError::ArithmeticOverflow,
                EngineError::ArithmeticOverflow,
            )
        }
        RuntimeError::Math(MathError::DivisionByZero) => match program {
            CoreProgram::Coordinator => ProgramError::InvalidArgument,
            CoreProgram::Engine => ProgramError::Custom(EngineError::DivisionByZero.code()),
        },
        RuntimeError::BuyRefundMismatch => custom(
            CoordinatorError::EngineStateMismatch,
            EngineError::BuyRefundMismatch,
        ),
        RuntimeError::InverseTransferFeeFailed => match program {
            CoreProgram::Coordinator => ProgramError::InvalidArgument,
            CoreProgram::Engine => {
                ProgramError::Custom(EngineError::InverseTransferFeeFailed.code())
            }
        },
        RuntimeError::TokenSurplusRequiresSweep => match program {
            CoreProgram::Coordinator => ProgramError::InvalidAccountData,
            CoreProgram::Engine => {
                ProgramError::Custom(EngineError::TokenSurplusRequiresSweep.code())
            }
        },
        RuntimeError::Math(
            MathError::BuyNoFill
            | MathError::SellNoFill
            | MathError::PriceBelowFloor
            | MathError::UnsupportedDecimals
            | MathError::InvalidBasePrice
            | MathError::ZeroCapacity
            | MathError::InvalidBinIndex
            | MathError::InvalidAmount
            | MathError::InvalidFee,
        )
        | RuntimeError::SwapFeeExceeded => ProgramError::InvalidArgument,
        RuntimeError::InsufficientTokenBalance => ProgramError::InsufficientFunds,
        RuntimeError::Abi(_)
        | RuntimeError::Metas(_)
        | RuntimeError::Pda(_)
        | RuntimeError::ExecutableDataAccount
        | RuntimeError::Return(_)
        | RuntimeError::AccountRelationship
        | RuntimeError::TokenAccountPolicy
        | RuntimeError::MintPolicy
        | RuntimeError::TokenSettlementMismatch
        | RuntimeError::BinAccountingMismatch
        | RuntimeError::SellCursorUnresolved => ProgramError::InvalidAccountData,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_protocol_abi::{
        instructions::{CoordinatorInstruction, EngineInstruction, TransferFeeQuote},
        AbiError,
    };

    #[test]
    fn fee_policy_update_errors_preserve_runtime_and_reject_invalid_updates() {
        use crate::fee_policy::FeePolicyUpdateError;
        let cases = [
            (
                FeePolicyUpdateError::Runtime(RuntimeError::Program(ProgramError::Custom(9876))),
                ProgramError::Custom(9876),
            ),
            (
                FeePolicyUpdateError::UnauthorizedOwner,
                ProgramError::Custom(CoordinatorError::UnauthorizedAuthority.code()),
            ),
            (
                FeePolicyUpdateError::RevisionMismatch,
                ProgramError::InvalidAccountData,
            ),
            (
                FeePolicyUpdateError::RateExceedsProtocolCap,
                ProgramError::Custom(CoordinatorError::SwapFeeOutOfRange.code()),
            ),
            (
                FeePolicyUpdateError::OwnershipNonceExhausted,
                ProgramError::ArithmeticOverflow,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                program_error(CoreProgram::Coordinator, RuntimeError::from(error)),
                expected
            );
        }
    }

    #[test]
    fn fee_policy_boundary_preserves_failures_and_classifies_trade_rejections() {
        use crate::fee_policy::FeePolicyPricingError;
        use sovereign_engine_math::fee_policy::FeePolicyError;
        let cases = [
            (
                FeePolicyPricingError::Runtime(RuntimeError::Program(ProgramError::Custom(9876))),
                ProgramError::Custom(9876),
                ProgramError::Custom(9876),
            ),
            (
                FeePolicyPricingError::RevisionMismatch,
                ProgramError::InvalidAccountData,
                ProgramError::InvalidAccountData,
            ),
            (
                FeePolicyPricingError::TradingUnavailable,
                ProgramError::Custom(CoordinatorError::InvalidTradingMode.code()),
                ProgramError::Custom(EngineError::PoolNotTrading.code()),
            ),
            (
                FeePolicyPricingError::Policy(FeePolicyError::TraderFeeExceeded),
                ProgramError::Custom(CoordinatorError::SwapFeeExceedsTraderMaximum.code()),
                ProgramError::Custom(EngineError::FeeOutOfRange.code()),
            ),
            (
                FeePolicyPricingError::Policy(FeePolicyError::ArithmeticOverflow),
                ProgramError::Custom(CoordinatorError::ArithmeticOverflow.code()),
                ProgramError::Custom(EngineError::ArithmeticOverflow.code()),
            ),
            (
                FeePolicyPricingError::Policy(FeePolicyError::Math(MathError::DivisionByZero)),
                ProgramError::InvalidArgument,
                ProgramError::Custom(EngineError::DivisionByZero.code()),
            ),
        ];
        for (error, coordinator, engine) in cases {
            assert_eq!(
                program_error(CoreProgram::Coordinator, error.clone().into()),
                coordinator
            );
            assert_eq!(program_error(CoreProgram::Engine, error.into()), engine);
        }
    }

    #[test]
    fn boundary_classifies_mint_safety_without_changing_allowed_authorities() {
        use crate::mint::tests::{base_mint, mint_bytes};
        use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
        use spl_token_2022::{
            extension::{
                transfer_hook::TransferHook, BaseStateWithExtensionsMut, ExtensionType,
                StateWithExtensionsMut,
            },
            state::Mint,
        };
        let mint = Pubkey::new_from_array([1; 32]);
        let unsupported = Pubkey::new_from_array([99; 32]);
        for token_program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in ["valid", "freeze", "unsupported", "borrow", "hook"] {
                if case == "hook" && token_program == LEGACY_TOKEN_PROGRAM {
                    continue;
                }
                let mut base = base_mint();
                if case == "freeze" {
                    base.freeze_authority = Some(mint).into();
                }
                let mut data = if case == "hook" {
                    let length = ExtensionType::try_calculate_account_len::<Mint>(&[
                        ExtensionType::TransferHook,
                    ])
                    .unwrap();
                    let mut bytes = alloc::vec![0; length];
                    {
                        let mut state =
                            StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut bytes)
                                .unwrap();
                        state.init_extension::<TransferHook>(true).unwrap();
                        state.base = base;
                        state.pack_base();
                        state.init_account_type().unwrap();
                    }
                    bytes
                } else {
                    mint_bytes(base, None)
                };
                let original = data.clone();
                let mut lamports = 1;
                let account = AccountInfo::new(
                    &mint,
                    false,
                    false,
                    &mut lamports,
                    &mut data,
                    &token_program,
                    false,
                    0,
                );
                let held = if case == "borrow" || case == "unsupported" {
                    Some(account.try_borrow_mut_data().unwrap())
                } else {
                    None
                };
                let result = crate::mint::load_mint(
                    &account,
                    &mint,
                    if case == "unsupported" {
                        &unsupported
                    } else {
                        &token_program
                    },
                );
                if case == "valid" {
                    let loaded = result.unwrap();
                    assert_eq!(loaded.base, base);
                    assert!(loaded.base.mint_authority.is_some());
                    assert!(loaded.transfer_fee_config.is_none());
                } else {
                    let (expected, coordinator, engine) = match case {
                        "freeze" => (
                            RuntimeError::UnsafeFreezeAuthority,
                            ProgramError::Custom(6603),
                            ProgramError::InvalidAccountData,
                        ),
                        "hook" => (
                            RuntimeError::UnsupportedMintExtension,
                            ProgramError::Custom(6601),
                            ProgramError::InvalidAccountData,
                        ),
                        "unsupported" => (
                            RuntimeError::UnsupportedTokenProgram,
                            ProgramError::Custom(6600),
                            ProgramError::Custom(6600),
                        ),
                        "borrow" => (
                            RuntimeError::Program(ProgramError::AccountBorrowFailed),
                            ProgramError::AccountBorrowFailed,
                            ProgramError::AccountBorrowFailed,
                        ),
                        _ => unreachable!(),
                    };
                    assert_eq!(result, Err(expected.clone()), "{case}");
                    assert_eq!(
                        program_error(CoreProgram::Coordinator, expected.clone()),
                        coordinator
                    );
                    assert_eq!(program_error(CoreProgram::Engine, expected), engine);
                }
                drop(held);
                assert_eq!(account.lamports(), 1);
                assert_eq!(&**account.try_borrow_data().unwrap(), original);
            }
        }
    }

    #[test]
    fn engine_swaps_reject_freeze_authority_before_transfers() {
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
        use spl_token_2022::state::Mint;
        for token_program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for buy in [true, false] {
                crate::buy_settlement::tests::with_engine_accounts(
                    token_program,
                    "normal",
                    |infos, request, _| {
                        {
                            let mut data = infos[3].try_borrow_mut_data().unwrap();
                            let mut mint = Mint::unpack(&data).unwrap();
                            mint.freeze_authority = Some(*infos[0].key).into();
                            Mint::pack(mint, &mut data).unwrap();
                        }
                        let instruction = if buy {
                            EngineInstruction::Buy {
                                gor_input: 1_000,
                                min_tokens_out: 1,
                                effective_fee_bps: 50,
                                transfer_fee_quote: request.quote,
                            }
                        } else {
                            EngineInstruction::Sell {
                                token_input: 1,
                                min_gor_out: 1,
                                effective_fee_bps: 50,
                                transfer_fee_quote: request.quote,
                            }
                        };
                        let cpi = solana_instruction::Instruction {
                            program_id: request.engine_program,
                            data: instruction.encode().unwrap(),
                            accounts: infos
                                .iter()
                                .map(|account| solana_instruction::AccountMeta {
                                    pubkey: *account.key,
                                    is_signer: account.is_signer,
                                    is_writable: account.is_writable,
                                })
                                .collect(),
                        };
                        let before: alloc::vec::Vec<_> = infos
                            .iter()
                            .map(|account| {
                                (
                                    account.lamports(),
                                    account.try_borrow_data().unwrap().to_vec(),
                                )
                            })
                            .collect();
                        let result = if buy {
                            crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                &cpi,
                                infos,
                                &request.coordinator_program,
                            )
                            .map(|_| ())
                        } else {
                            crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                &cpi,
                                infos,
                                &request.coordinator_program,
                            )
                            .map(|_| ())
                        };
                        assert_eq!(result, Err(RuntimeError::UnsafeFreezeAuthority));
                        for (account, (lamports, data)) in infos.iter().zip(before) {
                            assert_eq!(account.lamports(), lamports);
                            assert_eq!(&**account.try_borrow_data().unwrap(), data);
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn boundary_classifies_live_vault_failures_without_engine_transfers() {
        use sovereign_protocol_abi::{
            accounts::{EnginePool, GorVault},
            encode_account,
            pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
            AccountLayout,
        };
        for token_program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for buy in [true, false] {
                for case in [
                    "gor_rent",
                    "gor_reserve",
                    "principal",
                    "fees",
                    "tokens",
                    "borrow",
                ] {
                    crate::buy_settlement::tests::with_engine_accounts(
                        token_program,
                        "normal",
                        |infos, request, rent| {
                            let pool: EnginePool = crate::decode_runtime_account(
                                &infos[1],
                                infos[1].key,
                                &request.engine_program,
                            )
                            .unwrap();
                            let (expected, engine_code) = match case {
                                "gor_rent" | "gor_reserve" => {
                                    let minimum = rent.minimum_balance(GorVault::LEN);
                                    **infos[4].try_borrow_mut_lamports().unwrap() =
                                        if case == "gor_rent" {
                                            minimum - 1
                                        } else {
                                            minimum
                                                + pool.principal_gor_reserve
                                                + pool.unclaimed_creator_fees
                                                - 1
                                        };
                                    (RuntimeError::GorVaultInsolvent, ProgramError::Custom(6700))
                                }
                                "principal" | "fees" => {
                                    let mut vault: GorVault = crate::decode_runtime_account(
                                        &infos[4],
                                        infos[4].key,
                                        &request.engine_program,
                                    )
                                    .unwrap();
                                    if case == "principal" {
                                        vault.accounted_principal_gor += 1;
                                    } else {
                                        vault.accounted_creator_fees += 1;
                                    }
                                    infos[4]
                                        .try_borrow_mut_data()
                                        .unwrap()
                                        .copy_from_slice(&encode_account(&vault).unwrap());
                                    (
                                        RuntimeError::VaultAccountingMismatch,
                                        ProgramError::Custom(6702),
                                    )
                                }
                                "tokens" => {
                                    crate::token_transfer::tests::set_token_amount(
                                        &infos[5],
                                        pool.spendable_token_reserve - 1,
                                    )
                                    .unwrap();
                                    (
                                        RuntimeError::TokenVaultInsolvent,
                                        ProgramError::Custom(6701),
                                    )
                                }
                                "borrow" => (
                                    RuntimeError::Program(ProgramError::AccountBorrowFailed),
                                    ProgramError::AccountBorrowFailed,
                                ),
                                _ => unreachable!(),
                            };
                            let instruction = if buy {
                                EngineInstruction::Buy {
                                    gor_input: 1_000,
                                    min_tokens_out: 1,
                                    effective_fee_bps: 50,
                                    transfer_fee_quote: request.quote,
                                }
                            } else {
                                EngineInstruction::Sell {
                                    token_input: 1,
                                    min_gor_out: 1,
                                    effective_fee_bps: 50,
                                    transfer_fee_quote: request.quote,
                                }
                            };
                            let cpi = solana_instruction::Instruction {
                                program_id: request.engine_program,
                                data: instruction.encode().unwrap(),
                                accounts: infos
                                    .iter()
                                    .map(|account| solana_instruction::AccountMeta {
                                        pubkey: *account.key,
                                        is_signer: account.is_signer,
                                        is_writable: account.is_writable,
                                    })
                                    .collect(),
                            };
                            let before: alloc::vec::Vec<_> = infos
                                .iter()
                                .map(|account| {
                                    (
                                        account.lamports(),
                                        account.try_borrow_data().unwrap().to_vec(),
                                    )
                                })
                                .collect();
                            let borrowed = if case == "borrow" {
                                Some(infos[4].try_borrow_mut_data().unwrap())
                            } else {
                                None
                            };
                            let result = if buy {
                                crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                    &cpi,
                                    infos,
                                    &request.coordinator_program,
                                )
                                .map(|_| ())
                            } else {
                                crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                    &cpi,
                                    infos,
                                    &request.coordinator_program,
                                )
                                .map(|_| ())
                            };
                            assert_eq!(result, Err(expected.clone()), "buy={buy}, case={case}");
                            assert_eq!(
                                result.map_err(|error| program_error(CoreProgram::Engine, error)),
                                Err(engine_code)
                            );
                            assert_eq!(
                                program_error(CoreProgram::Coordinator, expected),
                                if case == "borrow" {
                                    ProgramError::AccountBorrowFailed
                                } else {
                                    ProgramError::Custom(7008)
                                }
                            );
                            drop(borrowed);
                            for (account, (lamports, bytes)) in infos.iter().zip(before) {
                                assert_eq!(account.lamports(), lamports, "{case}");
                                assert_eq!(&**account.try_borrow_data().unwrap(), bytes, "{case}");
                            }
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn boundary_reports_source_classified_engine_swap_errors_without_mutation() {
        use sovereign_protocol_abi::{
            accounts::{EnginePool, Sovereign},
            encode_account,
            pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        };
        for token_program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for (case, expected) in [
                ("buy_zero", EngineError::BuyZeroInput),
                ("buy_no_fill", EngineError::BuyNoFill),
                ("sell_zero", EngineError::SellZeroInput),
                ("sell_no_fill", EngineError::SellNoFill),
                ("sell_floor", EngineError::PriceBelowFloor),
            ] {
                crate::buy_settlement::tests::with_engine_accounts(
                    token_program,
                    "normal",
                    |infos, request, _| {
                        let ids = ProgramIds {
                            coordinator: request.coordinator_program,
                            engine: request.engine_program,
                        };
                        if case == "sell_floor" {
                            let mut sovereign: Sovereign = crate::decode_runtime_account(
                                &infos[0],
                                infos[0].key,
                                &ids.coordinator,
                            )
                            .unwrap();
                            let mut pool: EnginePool =
                                crate::decode_runtime_account(&infos[1], infos[1].key, &ids.engine)
                                    .unwrap();
                            let floor = sovereign_engine_math::price(
                                u128::from(pool.principal_gor_reserve),
                                1,
                                pool.token_decimals,
                            )
                            .unwrap()
                                + 1;
                            sovereign.base_price = floor;
                            pool.base_price = floor;
                            infos[0]
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(&encode_account(&sovereign).unwrap());
                            infos[1]
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(&encode_account(&pool).unwrap());
                        }
                        let instruction = if case.starts_with("buy") {
                            EngineInstruction::Buy {
                                gor_input: if case == "buy_zero" { 0 } else { 1 },
                                min_tokens_out: 1,
                                effective_fee_bps: 50,
                                transfer_fee_quote: request.quote,
                            }
                        } else {
                            EngineInstruction::Sell {
                                token_input: if case == "sell_zero" { 0 } else { 1 },
                                min_gor_out: 1,
                                effective_fee_bps: if case == "sell_no_fill" { 10 } else { 50 },
                                transfer_fee_quote: request.quote,
                            }
                        };
                        let cpi = solana_instruction::Instruction {
                            program_id: ids.engine,
                            data: instruction.encode().unwrap(),
                            accounts: infos
                                .iter()
                                .map(|account| solana_instruction::AccountMeta {
                                    pubkey: *account.key,
                                    is_signer: account.is_signer,
                                    is_writable: account.is_writable,
                                })
                                .collect(),
                        };
                        let before: alloc::vec::Vec<_> = infos
                            .iter()
                            .map(|account| {
                                (
                                    account.lamports(),
                                    account.try_borrow_data().unwrap().to_vec(),
                                )
                            })
                            .collect();
                        let result = if case.starts_with("buy") {
                            crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                &cpi,
                                infos,
                                &ids.coordinator,
                            )
                            .map(|_| ())
                        } else {
                            crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                &cpi,
                                infos,
                                &ids.coordinator,
                            )
                            .map(|_| ())
                        };
                        assert_eq!(result, Err(RuntimeError::Engine(expected)), "{case}");
                        assert_eq!(
                            result.map_err(|error| program_error(CoreProgram::Engine, error)),
                            Err(ProgramError::Custom(expected.code()))
                        );
                        if case.ends_with("zero") {
                            assert_eq!(
                                process_engine(&ids.engine, &ids, infos, &cpi.data),
                                Err(ProgramError::Custom(expected.code()))
                            );
                            let mut unsigned = infos.to_vec();
                            unsigned[0].is_signer = false;
                            assert_eq!(
                                process_engine(&ids.engine, &ids, &unsigned, &cpi.data),
                                Err(ProgramError::MissingRequiredSignature)
                            );
                        }
                        for (account, (lamports, bytes)) in infos.iter().zip(before) {
                            assert_eq!(account.lamports(), lamports, "{case}");
                            assert_eq!(&**account.try_borrow_data().unwrap(), bytes, "{case}");
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn boundary_preserves_invoked_errors_and_separates_local_namespaces() {
        for (error, _) in EngineError::ALL {
            assert_eq!(
                program_error(CoreProgram::Engine, RuntimeError::Engine(*error)),
                ProgramError::Custom(error.code())
            );
            assert_eq!(
                program_error(CoreProgram::Coordinator, RuntimeError::Engine(*error)),
                ProgramError::InvalidAccountData
            );
            assert_eq!(
                program_error(
                    CoreProgram::Coordinator,
                    RuntimeError::Program(ProgramError::Custom(error.code()))
                ),
                ProgramError::Custom(error.code())
            );
        }
        for role in [CoreProgram::Coordinator, CoreProgram::Engine] {
            for error in [
                ProgramError::Custom(6000),
                ProgramError::Custom(7008),
                ProgramError::Custom(u32::MAX),
                ProgramError::AccountBorrowFailed,
                ProgramError::InsufficientFunds,
                ProgramError::UnsupportedSysvar,
            ] {
                assert_eq!(
                    program_error(role, RuntimeError::Program(error.clone())),
                    error
                );
            }
            assert_eq!(
                program_error(role, RuntimeError::Abi(AbiError::OwnerMismatch)),
                ProgramError::InvalidAccountData
            );
            assert_eq!(
                program_error(role, RuntimeError::Math(MathError::BuyNoFill)),
                ProgramError::InvalidArgument
            );
        }
        for (error, coordinator, engine) in [
            (RuntimeError::TransferFeeQuoteStale, 6605, 6601),
            (RuntimeError::TransferFeeCalculationFailed, 6606, 6602),
            (RuntimeError::TransferFeeBalanceMismatch, 6607, 6603),
            (RuntimeError::BuySlippageExceeded, 7000, 6402),
            (RuntimeError::SellSlippageExceeded, 7000, 6502),
            (RuntimeError::BuyRefundMismatch, 7008, 6403),
            (
                RuntimeError::Math(MathError::ArithmeticOverflow),
                6000,
                6300,
            ),
        ] {
            assert_eq!(
                program_error(CoreProgram::Coordinator, error.clone()),
                ProgramError::Custom(coordinator)
            );
            assert_eq!(
                program_error(CoreProgram::Engine, error),
                ProgramError::Custom(engine)
            );
        }
        assert_eq!(
            program_error(
                CoreProgram::Coordinator,
                RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow)
            ),
            ProgramError::Custom(6000)
        );
        assert_eq!(
            program_error(
                CoreProgram::Engine,
                RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow)
            ),
            ProgramError::InvalidAccountData
        );
    }

    #[test]
    fn boundary_accepts_only_signed_canonical_event_receivers() {
        use sovereign_protocol_abi::{
            discriminator,
            events::{BuyExecuted, SellExecuted, EVENT_CPI_PREFIX},
            pda::CoordinatorPda,
        };
        let ids = ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        let address = Pubkey::new_from_array(
            CoordinatorPda::EventAuthority
                .derive(&ids.coordinator.to_bytes())
                .unwrap()
                .address,
        );
        let owner = Pubkey::default();
        let mut lamports = 0;
        let mut data = [];
        let mut authority = AccountInfo::new(
            &address,
            true,
            false,
            &mut lamports,
            &mut data,
            &owner,
            false,
            0,
        );
        for (name, length) in [
            ("BuyExecuted", BuyExecuted::RECORD_LEN),
            ("SellExecuted", SellExecuted::RECORD_LEN),
        ] {
            let mut wire = EVENT_CPI_PREFIX.to_vec();
            wire.extend_from_slice(&discriminator("event", name));
            wire.resize(length + 8, 0);
            wire[16] = 1;
            assert_eq!(
                process_coordinator(
                    &ids.coordinator,
                    &ids,
                    core::slice::from_ref(&authority),
                    &wire
                ),
                Ok(())
            );
            authority.is_signer = false;
            assert_eq!(
                process_coordinator(
                    &ids.coordinator,
                    &ids,
                    core::slice::from_ref(&authority),
                    &wire
                ),
                Err(ProgramError::MissingRequiredSignature)
            );
            authority.is_signer = true;
            wire.push(0);
            assert_eq!(
                process_coordinator(
                    &ids.coordinator,
                    &ids,
                    core::slice::from_ref(&authority),
                    &wire
                ),
                Err(ProgramError::InvalidAccountData)
            );
        }
        assert_eq!(authority.lamports(), 0);
        assert!(authority.try_borrow_data().unwrap().is_empty());
    }

    #[test]
    fn boundary_propagates_dispatch_rejection_instead_of_success() {
        let ids = ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        assert_eq!(
            process_coordinator(&ids.engine, &ids, &[], &[]),
            Err(ProgramError::IncorrectProgramId)
        );
        assert_eq!(
            process_engine(&ids.coordinator, &ids, &[], &[]),
            Err(ProgramError::IncorrectProgramId)
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &[]),
            Err(ProgramError::Custom(6005))
        );
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &[]),
            Err(ProgramError::InvalidInstructionData)
        );
        let quote = TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        let buy = CoordinatorInstruction::SwapBuy {
            gor_input: 1_000,
            min_tokens_out: 39,
            max_swap_fee_bps: 50,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        let engine_buy = EngineInstruction::Buy {
            gor_input: 1_000,
            min_tokens_out: 39,
            effective_fee_bps: 50,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &buy),
            Err(ProgramError::InvalidAccountData)
        );
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &engine_buy),
            Err(ProgramError::InvalidAccountData)
        );
    }
}
