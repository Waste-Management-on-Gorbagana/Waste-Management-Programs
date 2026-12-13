use super::*;
use crate::{
    business::BusinessRecord,
    installations::tests::packed_token,
    tests::account,
    treasury::{ASSOCIATED_TOKEN, VAULT_RECORD_LEN},
};
use sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1;

fn clock() -> Clock {
    Clock {
        unix_timestamp: 1234,
        ..Clock::default()
    }
}

fn store<T: AccountLayout>(info: &AccountInfo<'_>, value: &T) {
    *info.try_borrow_mut_data().unwrap() = Box::leak(encoded(value).unwrap().into_boxed_slice());
}

fn fixture(finalizing: bool) -> (Pubkey, Vec<AccountInfo<'static>>, Vec<u8>) {
    let (master, old, mut data) = super::super::cleanup::tests::fixture();
    let source = &old[10..23];
    let roles: &[usize] = if finalizing {
        &[0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12]
    } else {
        &[0, 1, 3, 5, 6, 7, 8, 9, 10, 11, 12]
    };
    let mut c: Vec<_> = roles.iter().map(|role| source[*role].clone()).collect();
    c.push(account(
        Pubkey::new_unique(),
        system_program::ID,
        0,
        vec![],
        false,
        false,
        false,
    ));
    c.push(old[23].clone());
    for (role, a) in c.iter_mut().enumerate() {
        a.is_writable = if finalizing {
            abi::finalize_writable(role)
        } else {
            abi::drain_writable(role)
        };
    }
    let l = Layout::new(finalizing);
    let mut floor: SovereignV2 = load(&c[1], &COORDINATOR).unwrap();
    let mut pool = EnginePoolV2 {
        account_version: 2,
        bump: 0,
        gor_vault_bump: 0,
        pool_state: EngineState::Trading,
        token_decimals: 0,
        open_vault_count: 2,
        sovereign: c[1].key.to_bytes(),
        coordinator_program: COORDINATOR.to_bytes(),
        creator: c[0].key.to_bytes(),
        token_mint: c[l.mint].key.to_bytes(),
        token_program: c[l.token].key.to_bytes(),
        gor_vault: c[l.gor].key.to_bytes(),
        token_vault: c[l.source].key.to_bytes(),
        rent_refund_recipient: c[0].key.to_bytes(),
        initial_spendable_inventory: 10,
        spendable_token_reserve: 6,
        virtual_gor_offset: 1,
        principal_gor_reserve: 50,
        outstanding_settled_tokens: 4,
        unclaimed_creator_fees: 10,
        cumulative_creator_fees_accrued: 30,
        cumulative_creator_fees_claimed: 20,
        base_price: 1,
        bin_zero_capacity: 1,
        cumulative_gross_buy_token_debits: 11,
        cumulative_net_sell_token_credits: 7,
        core_bins: 5000,
        extension_bins: 1250,
        total_bins: 6250,
        active_bin: 0,
        highest_allocated_page: 0,
        open_bin_array_count: 1,
        fee_policy: InventoryFeePolicyV1::creation_default(10).unwrap(),
    };
    let mut gor = GorVault {
        account_version: 1,
        bump: 0,
        vault_state: VaultState::Active,
        sovereign: c[1].key.to_bytes(),
        engine_pool: c[l.pool].key.to_bytes(),
        rent_refund_recipient: c[0].key.to_bytes(),
        accounted_principal_gor: 50,
        accounted_creator_fees: 10,
    };
    if finalizing {
        floor.lifecycle = Lifecycle::Closed;
        floor.closed_at = 1000;
        floor.event_sequence = 2;
        floor.creator_token_recipient = c[l.destination].key.to_bytes();
        floor.gross_tokens_returned = 8;
        floor.net_tokens_returned = 8;
        floor.total_principal_gor_returned = 50;
        floor.total_creator_fees_returned = 10;
        floor.total_surplus_gor_returned = 3;
        floor.pre_close_outstanding_settled_tokens = 4;
        floor.final_creator_fees_accrued = 30;
        floor.final_creator_fees_claimed = 30;
        floor.remaining_vaults = 2;
        pool.pool_state = EngineState::Unwound;
        pool.spendable_token_reserve = 0;
        pool.principal_gor_reserve = 0;
        pool.outstanding_settled_tokens = 0;
        pool.unclaimed_creator_fees = 0;
        pool.cumulative_creator_fees_claimed = 30;
        pool.open_bin_array_count = 0;
        gor.vault_state = VaultState::Drained;
        gor.accounted_principal_gor = 0;
        gor.accounted_creator_fees = 0;
        for (role, owner) in [(2, COORDINATOR), (8, COORDINATOR), (9, ENGINE)] {
            c[role] = account(*c[role].key, owner, 2_000_000, vec![1], false, true, false);
        }
    }
    store(&c[1], &floor);
    c[l.pool] = account(
        *c[l.pool].key,
        ENGINE,
        5_000_000,
        encoded(&pool).unwrap(),
        false,
        true,
        false,
    );
    c[l.gor] = account(
        *c[l.gor].key,
        ENGINE,
        Rent::default().minimum_balance(GorVault::LEN) + if finalizing { 17 } else { 63 },
        encoded(&gor).unwrap(),
        false,
        true,
        false,
    );
    c[l.source].try_borrow_mut_data().unwrap()[64..72].copy_from_slice(&8u64.to_le_bytes());
    data[0] = if finalizing { FINALIZE } else { DRAIN };
    data[41..49].copy_from_slice(&8u64.to_le_bytes());
    let mut accounts = old[..10].to_vec();
    accounts.extend(c);
    accounts.push(old[24].clone());
    (master, accounts, data)
}

fn setup(master: &Pubkey, ix: &Instruction, infos: &[AccountInfo<'_>]) -> ProgramResult {
    if ix.program_id == system_program::ID {
        let size = u64::from_le_bytes(ix.data[12..20].try_into().unwrap()) as usize;
        let rent = Rent::default().minimum_balance(size);
        **infos[0].try_borrow_mut_lamports()? -= rent;
        **infos[1].try_borrow_mut_lamports()? += rent;
        infos[1].assign(master);
        *infos[1].try_borrow_mut_data()? = Box::leak(vec![0; size].into_boxed_slice());
    } else {
        assert_eq!(ix.program_id, ASSOCIATED_TOKEN);
        let rent = Rent::default().minimum_balance(165);
        **infos[0].try_borrow_mut_lamports()? -= rent;
        **infos[1].try_borrow_mut_lamports()? += rent;
        infos[1].assign(infos[5].key);
        *infos[1].try_borrow_mut_data()? =
            Box::leak(packed_token(*infos[3].key, *infos[2].key, 0).into_boxed_slice());
    }
    Ok(())
}

fn consumer(c: &[AccountInfo<'_>], finalizing: bool) -> ProgramResult {
    let l = Layout::new(finalizing);
    let tokens = token_account(&c[l.source], &c[l.mint], c[l.pool].key, true)?.amount;
    let amount = token_account(&c[l.destination], &c[l.mint], c[0].key, true)?.amount + tokens;
    c[l.destination].try_borrow_mut_data()?[64..72].copy_from_slice(&amount.to_le_bytes());
    if finalizing {
        for role in abi::FINALIZE_CLOSED_ROLES {
            **c[0].try_borrow_mut_lamports()? += c[role].lamports();
            **c[role].try_borrow_mut_lamports()? = 0;
            *c[role].try_borrow_mut_data()? = Box::leak(Vec::new().into_boxed_slice());
            c[role].assign(&system_program::ID);
        }
    } else {
        let mut floor: SovereignV2 = load(&c[1], &COORDINATOR)?;
        let mut pool: EnginePoolV2 = load(&c[l.pool], &ENGINE)?;
        let mut gor: GorVault = load(&c[l.gor], &ENGINE)?;
        let native = c[l.gor].lamports() - Rent::default().minimum_balance(GorVault::LEN);
        **c[0].try_borrow_mut_lamports()? += native;
        **c[l.gor].try_borrow_mut_lamports()? -= native;
        c[l.source].try_borrow_mut_data()?[64..72].fill(0);
        floor.lifecycle = Lifecycle::Closed;
        floor.closed_at = clock().unix_timestamp;
        floor.event_sequence += 1;
        floor.creator_token_recipient = c[l.destination].key.to_bytes();
        floor.gross_tokens_returned = tokens;
        floor.net_tokens_returned = tokens;
        floor.total_principal_gor_returned = 50;
        floor.total_creator_fees_returned = 10;
        floor.total_surplus_gor_returned = native - 60;
        floor.pre_close_outstanding_settled_tokens = 4;
        floor.final_creator_fees_accrued = 30;
        floor.final_creator_fees_claimed = 30;
        floor.highest_allocated_page_at_close = pool.highest_allocated_page;
        floor.remaining_bin_arrays = pool.open_bin_array_count;
        floor.remaining_vaults = 2;
        pool.pool_state = EngineState::Unwound;
        pool.spendable_token_reserve = 0;
        pool.principal_gor_reserve = 0;
        pool.outstanding_settled_tokens = 0;
        pool.unclaimed_creator_fees = 0;
        pool.cumulative_creator_fees_claimed = 30;
        gor.vault_state = VaultState::Drained;
        gor.accounted_principal_gor = 0;
        gor.accounted_creator_fees = 0;
        store(&c[1], &floor);
        store(&c[l.pool], &pool);
        store(&c[l.gor], &gor);
    }
    Ok(())
}

fn run(master: &Pubkey, accounts: &[AccountInfo<'_>], data: &[u8]) -> ProgramResult {
    process(
        master,
        accounts,
        data,
        || Ok(Rent::default()),
        || Ok(1),
        || Ok(clock()),
        |ix, infos, seeds| {
            if ix.program_id != COORDINATOR {
                return setup(master, ix, infos);
            }
            let finalizing = data[0] == FINALIZE;
            assert_eq!(
                ix.data,
                [
                    if finalizing {
                        abi::FINALIZE_PREFIX.as_slice()
                    } else {
                        abi::DRAIN_PREFIX.as_slice()
                    },
                    &7u64.to_le_bytes()
                ]
                .concat()
            );
            for (seed, expected) in [(seeds[0], accounts[7].key), (seeds[1], accounts[10].key)] {
                assert_eq!(
                    Pubkey::create_program_address(seed, master).unwrap(),
                    *expected
                );
            }
            let child: Vec<_> = infos
                .iter()
                .zip(&ix.accounts)
                .map(|(a, m)| {
                    let mut a = a.clone();
                    a.is_signer = m.is_signer;
                    a.is_writable = m.is_writable;
                    a
                })
                .collect();
            let grant = wm_tool_interface::validate_grant(
                &child[0],
                &wm_tool_interface::CallBinding {
                    master,
                    tool: &COORDINATOR,
                    operation: if finalizing { 4 } else { 3 },
                    nonce: 7,
                    payload: &ix.data,
                    accounts: &child[1..],
                    invocation_height: 2,
                },
            )?;
            assert_eq!(grant.installation, *accounts[5].key);
            let state = bound_installation(master, &accounts[5])?;
            assert_eq!(
                (state.revision, state.obligations, state.cleanup_proof),
                (2, 1, CleanupProof::None)
            );
            assert_eq!(
                BusinessRecord::decode(&accounts[2].try_borrow_data()?)?.tool_nonce,
                8
            );
            consumer(&infos[1..], finalizing)
        },
    )
}

#[test]
fn owner_drain_preserves_obligation_and_exact_accounting_for_all_page_counts() {
    for pages in 1..=49 {
        for paused in [false, true] {
            let (master, accounts, data) = fixture(false);
            let c = &accounts[10..23];
            let mut pool: EnginePoolV2 = load(&c[2], &ENGINE).unwrap();
            pool.highest_allocated_page = pages - 1;
            pool.open_bin_array_count = pages;
            if paused {
                pool.pool_state = EngineState::Paused;
                let mut floor: SovereignV2 = load(&c[1], &COORDINATOR).unwrap();
                floor.lifecycle = Lifecycle::Paused;
                store(&c[1], &floor);
            }
            store(&c[2], &pool);
            let before = c[0].lamports();
            let payer_before = accounts[0].lamports();
            run(&master, &accounts, &data).unwrap();
            let floor: SovereignV2 = load(&c[1], &COORDINATOR).unwrap();
            assert_eq!(
                (floor.remaining_bin_arrays, floor.remaining_vaults),
                (pages, 2)
            );
            assert_eq!(
                (
                    floor.pre_close_outstanding_settled_tokens,
                    floor.final_creator_fees_claimed
                ),
                (4, 30)
            );
            assert_eq!(
                floor.net_tokens_returned + floor.pre_close_outstanding_settled_tokens,
                12
            );
            assert_eq!(c[0].lamports() - before, 63);
            assert_eq!(accounts[0].lamports(), payer_before);
            assert_eq!(accounts[7].lamports(), 0);
            let state = bound_installation(&master, &accounts[5]).unwrap();
            assert_eq!(
                (state.obligations, state.cleanup_proof),
                (1, CleanupProof::None)
            );
        }
    }
}

#[test]
fn third_party_finalization_certifies_only_after_exact_business_recovery() {
    for closing in [false, true] {
        let (master, mut accounts, data) = fixture(true);
        let owner = *accounts[0].key;
        accounts[0] = account(
            Pubkey::new_unique(),
            system_program::ID,
            100_000_000,
            vec![],
            true,
            true,
            false,
        );
        if closing {
            let mut business =
                BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
            business.closing = true;
            accounts[2]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&business.encode().unwrap());
            let mut index = bound_index(&master, &accounts[2], &accounts[4]).unwrap();
            index.closing = true;
            index.beneficiary = owner;
            index.epoch = 7;
            accounts[4]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&index.encode().unwrap());
        }
        let native: u64 = abi::FINALIZE_CLOSED_ROLES
            .iter()
            .map(|role| accounts[10 + role].lamports())
            .sum();
        let before = accounts[10].lamports();
        let payer = accounts[0].lamports();
        run(&master, &accounts, &data).unwrap();
        assert_eq!(accounts[10].lamports() - before, native);
        assert_eq!(accounts[0].lamports(), payer);
        for role in abi::FINALIZE_CLOSED_ROLES {
            assert!(empty_system_account(&accounts[10 + role]));
            assert_eq!(accounts[10 + role].lamports(), 0);
        }
        let state = bound_installation(&master, &accounts[5]).unwrap();
        assert_eq!(
            (state.obligations, state.cleanup_proof),
            (0, CleanupProof::SovereignSettledV1)
        );
        assert!(!state.released);
        assert_eq!(
            BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap())
                .unwrap()
                .tool_installations,
            1
        );
    }
}

#[test]
fn bad_envelopes_privileges_quotes_and_pending_pages_fail_before_cpi() {
    for finalizing in [false, true] {
        let (master, accounts, data) = fixture(finalizing);
        let reject = |a: &[AccountInfo<'_>], d: &[u8]| {
            process(
                &master,
                a,
                d,
                || Ok(Rent::default()),
                || Ok(1),
                || Ok(clock()),
                |_, _, _| panic!("invalid input reached CPI"),
            )
            .unwrap_err()
        };
        for size in 0..65 {
            assert_eq!(
                reject(&accounts, &data[..size]),
                ProgramError::InvalidInstructionData
            );
        }
        for size in 0..accounts.len() {
            assert_eq!(
                reject(&accounts[..size], &data),
                ProgramError::NotEnoughAccountKeys
            );
        }
        for role in 0..accounts.len() {
            for flag in 0..3 {
                let mut changed = accounts.clone();
                match flag {
                    0 => changed[role].is_writable = !changed[role].is_writable,
                    1 => changed[role].is_signer = !changed[role].is_signer,
                    _ => changed[role].executable = !changed[role].executable,
                }
                reject(&changed, &data);
            }
        }
        for (offset, value, code) in [
            (1, 1u64, 101),
            (9, 8, 102),
            (17, 8, 131),
            (25, 2, 106),
            (33, 2, 123),
            (41, 9, 138),
            (49, u64::MAX, 138),
        ] {
            let mut bad = data.clone();
            bad[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
            assert_eq!(reject(&accounts, &bad), ProgramError::Custom(code));
        }
        if finalizing {
            let mut floor: SovereignV2 = load(&accounts[11], &COORDINATOR).unwrap();
            floor.remaining_bin_arrays = 1;
            store(&accounts[11], &floor);
            reject(&accounts, &data);
        } else {
            let mut other = accounts.clone();
            other[0].key = Box::leak(Box::new(Pubkey::new_unique()));
            reject(&other, &data);
        }
    }
}

#[test]
fn failed_noop_or_corrupt_cpi_never_releases_obligation_or_certifies() {
    for finalizing in [false, true] {
        let count = if finalizing { 25 } else { 24 };
        for mode in 0..count + 2 {
            let (master, accounts, data) = fixture(finalizing);
            let result = process(
                &master,
                &accounts,
                &data,
                || Ok(Rent::default()),
                || Ok(1),
                || Ok(clock()),
                |ix, infos, _| {
                    if ix.program_id != COORDINATOR {
                        return setup(&master, ix, infos);
                    }
                    if mode == count {
                        return Err(ProgramError::Custom(999));
                    }
                    if mode == count + 1 {
                        return Ok(());
                    }
                    consumer(&infos[1..], finalizing)?;
                    **accounts[mode].try_borrow_mut_lamports()? += 1;
                    Ok(())
                },
            );
            assert_eq!(
                result,
                Err(ProgramError::Custom(if mode == count { 999 } else { 136 }))
            );
            let installed = bound_installation(&master, &accounts[5]).unwrap();
            assert_eq!(
                (installed.obligations, installed.cleanup_proof),
                (1, CleanupProof::None)
            );
        }
    }
}

#[test]
fn permissionless_destination_restoration_is_bounded_and_caller_funded() {
    for finalizing in [false, true] {
        for insufficient in [false, true] {
            let (master, mut accounts, mut data) = fixture(finalizing);
            let l = Layout::new(finalizing);
            if finalizing {
                accounts[0] = account(
                    Pubkey::new_unique(),
                    system_program::ID,
                    100_000_000,
                    vec![],
                    true,
                    true,
                    false,
                );
            }
            for role in [6, 10 + l.destination] {
                accounts[role] = account(
                    *accounts[role].key,
                    system_program::ID,
                    0,
                    vec![],
                    false,
                    true,
                    false,
                );
            }
            let mut index = bound_index(&master, &accounts[2], &accounts[4]).unwrap();
            index.open_vaults = 0;
            accounts[4]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&index.encode().unwrap());
            let setup_rent = Rent::default().minimum_balance(VAULT_RECORD_LEN)
                + Rent::default().minimum_balance(165);
            data[57..65].copy_from_slice(&(setup_rent - u64::from(insufficient)).to_le_bytes());
            let before = accounts[0].lamports();
            if insufficient {
                assert_eq!(
                    run(&master, &accounts, &data),
                    Err(ProgramError::Custom(138))
                );
                assert_eq!(
                    bound_installation(&master, &accounts[5])
                        .unwrap()
                        .cleanup_proof,
                    CleanupProof::None
                );
            } else {
                run(&master, &accounts, &data).unwrap();
                assert_eq!(before - accounts[0].lamports(), setup_rent);
                assert_eq!(
                    bound_index(&master, &accounts[2], &accounts[4])
                        .unwrap()
                        .open_vaults,
                    1
                );
            }
        }
    }
}

#[test]
fn exact_recipient_capacity_succeeds_and_one_more_is_rejected() {
    for finalizing in [false, true] {
        for overflow in [false, true] {
            let (master, accounts, data) = fixture(finalizing);
            let l = Layout::new(finalizing);
            accounts[10 + l.destination].try_borrow_mut_data().unwrap()[64..72]
                .copy_from_slice(&(u64::MAX - 8 + u64::from(overflow)).to_le_bytes());
            let native = if finalizing {
                abi::FINALIZE_CLOSED_ROLES
                    .iter()
                    .map(|role| accounts[10 + role].lamports())
                    .sum()
            } else {
                63
            };
            **accounts[10].try_borrow_mut_lamports().unwrap() = u64::MAX - native;
            if overflow {
                assert_eq!(
                    run(&master, &accounts, &data),
                    Err(ProgramError::ArithmeticOverflow)
                );
            } else {
                run(&master, &accounts, &data).unwrap();
                assert_eq!(accounts[10].lamports(), u64::MAX);
            }
        }
    }
}

#[test]
fn transferred_owner_controls_drain_and_closed_business_index_tracks_actual_owner() {
    for finalizing in [false, true] {
        let (master, mut accounts, mut data) = fixture(finalizing);
        let next_owner = Pubkey::new_unique();
        crate::business::tests::set_owner(&mut accounts, next_owner);
        let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
        business.ownership_epoch = 8;
        business.closing = true;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&business.encode().unwrap());
        let mut index = bound_index(&master, &accounts[2], &accounts[4]).unwrap();
        index.closing = true;
        index.beneficiary = next_owner;
        index.epoch = 8;
        accounts[4]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&index.encode().unwrap());
        data[9..17].copy_from_slice(&8u64.to_le_bytes());
        if !finalizing {
            assert_eq!(
                run(&master, &accounts, &data),
                Err(ProgramError::InvalidAccountData)
            );
            accounts[0].key = Box::leak(Box::new(next_owner));
        }
        run(&master, &accounts, &data).unwrap();
    }
}

#[test]
fn plain_token_2022_and_late_donations_preserve_original_history() {
    for finalizing in [false, true] {
        for token_amount in [0, 8, u64::MAX] {
            if !finalizing && token_amount == 0 {
                continue;
            }
            let (master, mut accounts, mut data) = fixture(finalizing);
            let l = Layout::new(finalizing);
            let token = spl_token_2022::ID;
            accounts[10 + l.token].key = Box::leak(Box::new(token));
            for role in [l.mint, l.source, l.destination] {
                accounts[10 + role].assign(&token);
            }
            let destination =
                crate::treasury::vault_address(accounts[10].key, accounts[10 + l.mint].key, &token);
            accounts[10 + l.destination].key = Box::leak(Box::new(destination));
            accounts[6]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&vault_record_bytes(
                    accounts[2].key,
                    accounts[10 + l.mint].key,
                    &token,
                ));
            let mut floor: SovereignV2 = load(&accounts[11], &COORDINATOR).unwrap();
            floor.token_program = token.to_bytes();
            if finalizing {
                floor.creator_token_recipient = destination.to_bytes();
            }
            store(&accounts[11], &floor);
            let mut pool: EnginePoolV2 = load(&accounts[10 + l.pool], &ENGINE).unwrap();
            pool.token_program = token.to_bytes();
            store(&accounts[10 + l.pool], &pool);
            accounts[10 + l.source].try_borrow_mut_data().unwrap()[64..72]
                .copy_from_slice(&token_amount.to_le_bytes());
            data[41..49].copy_from_slice(&token_amount.to_le_bytes());
            run(&master, &accounts, &data).unwrap();
            assert_eq!(
                token_account(
                    &accounts[10 + l.destination],
                    &accounts[10 + l.mint],
                    accounts[10].key,
                    true
                )
                .unwrap()
                .amount,
                token_amount
            );
        }
    }
}

#[test]
fn nonexecutable_data_corruption_after_successful_cpi_is_detected() {
    for finalizing in [false, true] {
        let l = Layout::new(finalizing);
        for role in [1, 2, 3, 4, 5, 6, 7, 10 + l.mint, 10 + l.destination] {
            let (master, accounts, data) = fixture(finalizing);
            assert_eq!(
                process(
                    &master,
                    &accounts,
                    &data,
                    || Ok(Rent::default()),
                    || Ok(1),
                    || Ok(clock()),
                    |ix, infos, _| {
                        if ix.program_id != COORDINATOR {
                            return setup(&master, ix, infos);
                        }
                        consumer(&infos[1..], finalizing)?;
                        accounts[role].try_borrow_mut_data()?[0] ^= 1;
                        Ok(())
                    }
                ),
                Err(ProgramError::Custom(136))
            );
        }
    }
}
