use super::*;
use sovereign_protocol_abi::accounts::{EngineState, VaultState};
use sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1;

pub(super) fn fixture(
    inventory: u64,
    outstanding: u64,
    principal: u64,
    accrued: u64,
    claimed: u64,
) -> (EnginePoolV2, GorVault) {
    let pool = EnginePoolV2 {
        account_version: 2,
        bump: 0,
        gor_vault_bump: 0,
        pool_state: EngineState::Trading,
        token_decimals: 9,
        open_vault_count: 2,
        sovereign: [1; 32],
        coordinator_program: [6; 32],
        creator: [2; 32],
        token_mint: [3; 32],
        token_program: sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM.to_bytes(),
        gor_vault: [4; 32],
        token_vault: [5; 32],
        rent_refund_recipient: [2; 32],
        initial_spendable_inventory: inventory,
        spendable_token_reserve: inventory - outstanding,
        virtual_gor_offset: 1,
        principal_gor_reserve: principal,
        outstanding_settled_tokens: outstanding,
        unclaimed_creator_fees: accrued - claimed,
        cumulative_creator_fees_accrued: accrued,
        cumulative_creator_fees_claimed: claimed,
        base_price: 1,
        bin_zero_capacity: 1,
        cumulative_gross_buy_token_debits: outstanding,
        cumulative_net_sell_token_credits: 0,
        core_bins: 5_000,
        extension_bins: 1_250,
        total_bins: 6_250,
        active_bin: 0,
        highest_allocated_page: 0,
        open_bin_array_count: 1,
        fee_policy: InventoryFeePolicyV1::creation_default(inventory).unwrap(),
    };
    let vault = GorVault {
        account_version: 1,
        bump: 0,
        vault_state: VaultState::Active,
        sovereign: pool.sovereign,
        engine_pool: [7; 32],
        rent_refund_recipient: pool.creator,
        accounted_principal_gor: principal,
        accounted_creator_fees: accrued - claimed,
    };
    (pool, vault)
}

fn drained(pool: &mut EnginePoolV2, vault: &mut GorVault) {
    pool.pool_state = EngineState::Unwound;
    pool.spendable_token_reserve = 0;
    pool.principal_gor_reserve = 0;
    pool.outstanding_settled_tokens = 0;
    pool.unclaimed_creator_fees = 0;
    pool.cumulative_creator_fees_claimed = pool.cumulative_creator_fees_accrued;
    vault.vault_state = VaultState::Drained;
    vault.accounted_principal_gor = 0;
    vault.accounted_creator_fees = 0;
}

fn physical(tokens: u64, gor: u64) -> PhysicalVaultBalances {
    PhysicalVaultBalances {
        spendable_tokens: tokens,
        withheld_tokens: 0,
        gor_lamports: gor,
        gor_rent_minimum: 1_000,
    }
}

#[test]
fn immediate_closure_preserves_outstanding_history_and_separates_donations() {
    for state in [EngineState::Trading, EngineState::Paused] {
        let (mut pool, mut vault) = fixture(1_000, 200, 50, 30, 20);
        pool.pool_state = state;
        pool.cumulative_gross_buy_token_debits += 700;
        pool.cumulative_net_sell_token_credits += 700;
        let plan = plan_drain(&pool, &vault, physical(807, 1_063)).unwrap();
        assert_eq!(
            plan,
            DrainAccounting {
                accounted_tokens: 800,
                token_surplus: 7,
                tokens_returned: 807,
                principal_returned: 50,
                creator_fees_returned: 10,
                gor_surplus: 3,
                gor_returned: 63,
                gor_rent_retained: 1_000,
                pre_close_outstanding_tokens: 200,
                final_creator_fees_accrued: 30,
                final_creator_fees_claimed: 30,
            }
        );
        drained(&mut pool, &mut vault);
        validate_drained_accounting(&pool, &vault, plan.pre_close_outstanding_tokens).unwrap();
        assert_eq!(
            (
                pool.cumulative_gross_buy_token_debits,
                pool.cumulative_net_sell_token_credits
            ),
            (900, 700)
        );
        assert!(plan_drain(&pool, &vault, physical(0, 1_000)).is_err());
        assert!(validate_drained_accounting(&pool, &vault, 0).is_err());
    }
}

#[test]
fn drain_boundaries_follow_wide_integer_solvency_oracle() {
    let values = [0, 1, 2, u64::MAX / 2, u64::MAX - 1, u64::MAX];
    for principal in values {
        for fees in values {
            for actual in values {
                for rent in values {
                    let (pool, vault) = fixture(1, 1, principal, fees, 0);
                    let balances = PhysicalVaultBalances {
                        spendable_tokens: 0,
                        withheld_tokens: 0,
                        gor_lamports: actual,
                        gor_rent_minimum: rent,
                    };
                    let required = u128::from(principal) + u128::from(fees) + u128::from(rent);
                    let result = plan_drain(&pool, &vault, balances);
                    if required <= u128::from(actual) {
                        let plan = result.unwrap();
                        assert_eq!(
                            u128::from(plan.gor_returned) + u128::from(plan.gor_rent_retained),
                            u128::from(actual)
                        );
                        assert_eq!(u128::from(plan.gor_surplus) + required, u128::from(actual));
                        assert_eq!(plan.creator_fees_returned, fees);
                    } else {
                        assert!(result.is_err(), "insolvent principal={principal} fees={fees} actual={actual} rent={rent}");
                    }
                }
            }
        }
    }
}

#[test]
fn generated_drains_conserve_assets_without_changing_accounted_components() {
    let mut seed = 0x5eed_c105_e123_4567u64;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        seed
    };
    for _ in 0..10_000 {
        let inventory = next() | 1;
        let outstanding = next() % inventory;
        let principal = next() / 16;
        let accrued = next() / 16;
        let claimed = next() % (accrued + 1);
        let (pool, vault) = fixture(inventory, outstanding, principal, accrued, claimed);
        let token_donation = (next() / 16).min(u64::MAX - pool.spendable_token_reserve);
        let gor_donation = next() / 16;
        let balances = physical(
            pool.spendable_token_reserve + token_donation,
            1_000 + principal + accrued - claimed + gor_donation,
        );
        let plan = plan_drain(&pool, &vault, balances).unwrap();
        let ordinary = plan_drain(
            &pool,
            &vault,
            physical(
                pool.spendable_token_reserve,
                1_000 + principal + accrued - claimed,
            ),
        )
        .unwrap();
        assert_eq!(
            plan.tokens_returned - ordinary.tokens_returned,
            token_donation
        );
        assert_eq!(plan.gor_returned - ordinary.gor_returned, gor_donation);
        assert_eq!(plan.principal_returned, ordinary.principal_returned);
        assert_eq!(plan.creator_fees_returned, ordinary.creator_fees_returned);
        assert_eq!(
            plan.pre_close_outstanding_tokens,
            ordinary.pre_close_outstanding_tokens
        );
        assert_eq!(
            u128::from(plan.tokens_returned) + u128::from(outstanding),
            u128::from(inventory) + u128::from(token_donation)
        );
        assert_eq!(
            u128::from(plan.principal_returned)
                + u128::from(plan.creator_fees_returned)
                + u128::from(plan.gor_surplus)
                + u128::from(plan.gor_rent_retained),
            u128::from(balances.gor_lamports)
        );
        assert_eq!(
            plan.final_creator_fees_claimed - claimed,
            plan.creator_fees_returned
        );
    }
}

#[test]
fn inconsistent_live_accounting_and_unsupported_withheld_balances_reject() {
    for case in 0..13 {
        let (mut pool, mut vault) = fixture(1_000, 200, 50, 30, 20);
        let mut balances = physical(807, 1_063);
        match case {
            0 => pool.spendable_token_reserve = 801,
            1 => pool.outstanding_settled_tokens = 201,
            2 => pool.cumulative_gross_buy_token_debits = 199,
            3 => pool.cumulative_net_sell_token_credits = 201,
            4 => pool.cumulative_creator_fees_claimed = 31,
            5 => pool.unclaimed_creator_fees = 9,
            6 => vault.accounted_principal_gor = 49,
            7 => vault.accounted_creator_fees = 9,
            8 => vault.vault_state = VaultState::Drained,
            9 => pool.pool_state = EngineState::Unwound,
            10 => balances.spendable_tokens = 799,
            11 => balances.gor_lamports = 1_059,
            _ => balances.withheld_tokens = 1,
        }
        assert!(plan_drain(&pool, &vault, balances).is_err(), "case {case}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_drain_accounts_for_current_transfer_fee_and_vault_withheld() {
    use crate::closure_accounting::plan_owner_drain;
    use crate::token_vault::TokenVaultBalances;
    use crate::transfer_fee::{load_transfer_fee_with_epoch, TokenAccountSnapshot};
    use solana_account_info::AccountInfo;
    use solana_pubkey::Pubkey;
    use sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM;
    use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};

    let mint = Pubkey::new_from_array([3; 32]);
    let config = TransferFeeConfig {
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
    };
    let mut data = crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), Some(config));
    let mut lamports = 1;
    let mint_account = AccountInfo::new(
        &mint,
        false,
        false,
        &mut lamports,
        &mut data,
        &TOKEN_2022_PROGRAM,
        false,
        0,
    );
    let (pool, vault) = fixture(1_000, 200, 50, 30, 20);
    let source = TokenAccountSnapshot {
        address: Pubkey::new_from_array(pool.token_vault),
        balances: TokenVaultBalances {
            spendable_tokens: 807,
            withheld_tokens: 13,
        },
    };
    let destination = TokenAccountSnapshot {
        address: Pubkey::new_from_array([8; 32]),
        balances: TokenVaultBalances {
            spendable_tokens: 2_000,
            withheld_tokens: 17,
        },
    };
    for (epoch, fee) in [(0, 7), (42, 19)] {
        let active =
            load_transfer_fee_with_epoch(&mint_account, &mint, &TOKEN_2022_PROGRAM, || Ok(epoch))
                .unwrap();
        let plan = plan_owner_drain(
            &pool,
            &vault,
            1_063,
            1_000,
            100,
            &active,
            [source, destination],
        )
        .unwrap();
        assert_eq!(plan.accounting.token_surplus, 7);
        assert_eq!(plan.accounting.gor_returned, 63);
        assert_eq!(plan.recipient_gor_after, 163);
        assert_eq!(plan.vault_withheld_to_harvest, 13);
        let amounts = plan.transfer.amounts();
        assert_eq!(
            (amounts.gross, amounts.withheld, amounts.net),
            (807, fee, 807 - fee)
        );
        let mut after_source = source;
        after_source.balances.spendable_tokens = 0;
        let mut after_destination = destination;
        after_destination.balances.spendable_tokens += amounts.net;
        after_destination.balances.withheld_tokens += fee;
        assert_eq!(
            plan.transfer
                .validate_post_transfer(after_source, after_destination),
            Ok(amounts)
        );
        after_source.balances.withheld_tokens = 0;
        assert_eq!(
            plan.transfer
                .validate_post_transfer(after_source, after_destination),
            Err(RuntimeError::TransferFeeBalanceMismatch)
        );
        assert!(plan_owner_drain(
            &pool,
            &vault,
            1_063,
            1_000,
            u64::MAX,
            &active,
            [source, destination]
        )
        .is_err());
        assert!(plan_owner_drain(
            &pool,
            &vault,
            1_059,
            1_000,
            100,
            &active,
            [source, destination]
        )
        .is_err());
        assert!(plan_owner_drain(
            &pool,
            &vault,
            1_063,
            1_000,
            100,
            &active,
            [destination, destination]
        )
        .is_err());
        assert!(
            plan_owner_drain(&pool, &vault, 1_063, 1_000, 100, &active, [source, source]).is_err()
        );
        let mut full_destination = destination;
        full_destination.balances.withheld_tokens = u64::MAX;
        assert!(plan_owner_drain(
            &pool,
            &vault,
            1_063,
            1_000,
            100,
            &active,
            [source, full_destination]
        )
        .is_err());
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_late_assets_plan_separates_transfer_harvest_and_rent() {
    use crate::closure_accounting::{plan_owner_late_assets, OwnerLateAssetsInputs};
    use crate::token_vault::TokenVaultBalances;
    use crate::transfer_fee::{load_transfer_fee_with_epoch, TokenAccountSnapshot};
    use solana_account_info::AccountInfo;
    use solana_pubkey::Pubkey;
    use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
    use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};

    for fee_mint in [false, true] {
        let mint = Pubkey::new_from_array([3; 32]);
        let token_program = if fee_mint {
            TOKEN_2022_PROGRAM
        } else {
            LEGACY_TOKEN_PROGRAM
        };
        let config = fee_mint.then_some(TransferFeeConfig {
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
        });
        let mut data = crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), config);
        let mut lamports = 1;
        let mint_account = AccountInfo::new(
            &mint,
            false,
            false,
            &mut lamports,
            &mut data,
            &token_program,
            false,
            0,
        );
        let active =
            load_transfer_fee_with_epoch(&mint_account, &mint, &token_program, || Ok(42)).unwrap();
        let (mut pool, mut vault) = fixture(1_000, 200, 50, 30, 20);
        drained(&mut pool, &mut vault);
        pool.open_bin_array_count = 0;
        let source = TokenAccountSnapshot {
            address: Pubkey::new_from_array(pool.token_vault),
            balances: TokenVaultBalances {
                spendable_tokens: 807,
                withheld_tokens: if fee_mint { 13 } else { 0 },
            },
        };
        let destination = TokenAccountSnapshot {
            address: Pubkey::new_from_array([8; 32]),
            balances: TokenVaultBalances {
                spendable_tokens: 2_000,
                withheld_tokens: if fee_mint { 17 } else { 0 },
            },
        };
        let inputs = OwnerLateAssetsInputs {
            pre_close_outstanding_tokens: 200,
            physical: PhysicalVaultBalances {
                spendable_tokens: 807,
                withheld_tokens: source.balances.withheld_tokens,
                gor_lamports: 1_063,
                gor_rent_minimum: 1_000,
            },
            gor_recipient_lamports: 100,
            mint_withheld_amount: fee_mint.then_some(30),
        };
        let plan =
            plan_owner_late_assets(&pool, &vault, inputs, &active, [source, destination]).unwrap();
        let fee = if fee_mint { 19 } else { 0 };
        let amounts = plan.transfer.amounts();
        assert_eq!(
            (amounts.gross, amounts.withheld, amounts.net),
            (807, fee, 807 - fee)
        );
        assert_eq!(
            plan.vault_withheld_to_harvest,
            source.balances.withheld_tokens
        );
        assert_eq!(plan.mint_withheld_after, fee_mint.then_some(43));
        assert_eq!(
            (
                plan.late_gor,
                plan.gor_rent_retained,
                plan.gor_recipient_after
            ),
            (63, 1_000, 163)
        );
        let mut after_source = source;
        after_source.balances.spendable_tokens = 0;
        let mut after_destination = destination;
        after_destination.balances.spendable_tokens += amounts.net;
        after_destination.balances.withheld_tokens += fee;
        assert_eq!(
            plan.transfer
                .validate_post_transfer(after_source, after_destination),
            Ok(amounts)
        );

        let mut empty_source = source;
        empty_source.balances.spendable_tokens = 0;
        let mut empty_inputs = inputs;
        empty_inputs.physical.spendable_tokens = 0;
        let empty = plan_owner_late_assets(
            &pool,
            &vault,
            empty_inputs,
            &active,
            [empty_source, destination],
        )
        .unwrap();
        assert_eq!(empty.transfer.amounts().gross, 0);
        assert_eq!(
            empty.vault_withheld_to_harvest,
            source.balances.withheld_tokens
        );

        for case in 0..15 {
            let mut p = pool.clone();
            let mut g = vault.clone();
            let mut i = inputs;
            let mut s = source;
            let mut d = destination;
            match case {
                0 => p.open_bin_array_count = 1,
                1 => p.open_vault_count = 1,
                2 => s.address = Pubkey::new_unique(),
                3 => i.physical.spendable_tokens += 1,
                4 => i.mint_withheld_amount = if fee_mint { None } else { Some(0) },
                5 if fee_mint => i.mint_withheld_amount = Some(u64::MAX),
                5 => {
                    s.balances.withheld_tokens = 1;
                    i.physical.withheld_tokens = 1;
                }
                6 => i.physical.gor_lamports = 999,
                7 => i.gor_recipient_lamports = u64::MAX,
                8 => d.balances.spendable_tokens = u64::MAX,
                9 if fee_mint => d.balances.withheld_tokens = u64::MAX,
                9 => d.balances.withheld_tokens = 1,
                10 => p.principal_gor_reserve = 1,
                11 => d.address = s.address,
                12 => g.vault_state = VaultState::Active,
                13 => i.pre_close_outstanding_tokens += 1,
                _ => i.physical.withheld_tokens += 1,
            }
            assert!(
                plan_owner_late_assets(&p, &g, i, &active, [s, d]).is_err(),
                "fee_mint={fee_mint} case={case}"
            );
        }
    }
}

#[test]
fn business_withheld_rejection_precedes_physical_solvency_errors() {
    let (pool, vault) = fixture(1_000, 200, 50, 30, 20);
    let mut balances = physical(0, 0);
    balances.withheld_tokens = 1;
    assert_eq!(
        plan_drain(&pool, &vault, balances),
        Err(RuntimeError::TokenAccountPolicy)
    );
}

#[test]
fn late_assets_do_not_accumulate_into_original_drain_totals() {
    let (mut pool, mut vault) = fixture(u64::MAX, 1, 0, u64::MAX, u64::MAX);
    let original = plan_drain(&pool, &vault, physical(u64::MAX, 1_000)).unwrap();
    drained(&mut pool, &mut vault);
    for _ in 0..3 {
        let late = plan_late_assets(&pool, &vault, 1, physical(u64::MAX, u64::MAX)).unwrap();
        assert_eq!(late.tokens, u64::MAX);
        assert_eq!(
            u128::from(late.gor) + u128::from(late.gor_rent),
            u128::from(u64::MAX)
        );
        assert_eq!(original.tokens_returned, u64::MAX);
        assert_eq!(pool.cumulative_creator_fees_claimed, u64::MAX);
    }
    assert_eq!(
        plan_late_assets(&pool, &vault, 1, physical(0, 1_000)).unwrap(),
        LateAssets {
            tokens: 0,
            gor: 0,
            gor_rent: 1_000
        }
    );
}

#[test]
fn drained_state_rejects_residual_liabilities_and_forged_history() {
    for case in 0..12 {
        let (mut pool, mut vault) = fixture(1_000, 200, 50, 30, 20);
        drained(&mut pool, &mut vault);
        let mut history = 200;
        match case {
            0 => pool.spendable_token_reserve = 1,
            1 => pool.principal_gor_reserve = 1,
            2 => pool.outstanding_settled_tokens = 1,
            3 => pool.unclaimed_creator_fees = 1,
            4 => vault.accounted_principal_gor = 1,
            5 => vault.accounted_creator_fees = 1,
            6 => pool.cumulative_creator_fees_claimed = 29,
            7 => pool.cumulative_gross_buy_token_debits = 201,
            8 => history = 1_001,
            9 => history = 0,
            10 => pool.pool_state = EngineState::Trading,
            _ => vault.vault_state = VaultState::Active,
        }
        assert!(
            validate_drained_accounting(&pool, &vault, history).is_err(),
            "case {case}"
        );
    }
}
