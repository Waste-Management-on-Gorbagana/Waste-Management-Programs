use super::*;
use crate::{
    business::BusinessRecord,
    installations::{
        tests::{fixture as stake_fixture, packed_token},
        Installation,
    },
    tests::account,
    tools::ToolRegistration,
    treasury::{TreasuryIndex, INDEX_SEED, VAULT_RECORD_SEED},
};

fn fixture(count: usize) -> (Pubkey, Vec<AccountInfo<'static>>, Vec<u8>) {
    let (master, old, _) = stake_fixture();
    let mut business = BusinessRecord::decode(&old[2].try_borrow_data().unwrap()).unwrap();
    business.treasury_enabled = true;
    old[2]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&business.encode().unwrap());
    let mut installed = Installation::decode(&old[7].try_borrow_data().unwrap()).unwrap();
    installed.principal = 10;
    old[7]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&installed.encode().unwrap());
    let index = TreasuryIndex {
        business: *old[2].key,
        open_vaults: count as u64,
        revision: 1,
        beneficiary: Pubkey::default(),
        epoch: 0,
        closed: false,
        closing: false,
    };
    let index = account(
        Pubkey::find_program_address(&[INDEX_SEED, old[2].key.as_ref()], &master).0,
        master,
        10_000_000,
        index.encode().unwrap().to_vec(),
        false,
        true,
        false,
    );
    let grant = account(
        Pubkey::find_program_address(
            &[
                GRANT_SEED,
                old[2].key.as_ref(),
                old[13].key.as_ref(),
                &7u64.to_le_bytes(),
            ],
            &master,
        )
        .0,
        system_program::ID,
        0,
        vec![],
        false,
        true,
        false,
    );
    let mut accounts = vec![
        old[0].clone(),
        old[1].clone(),
        old[2].clone(),
        old[3].clone(),
        old[4].clone(),
        index,
        old[10].clone(),
        old[7].clone(),
        old[5].clone(),
        old[11].clone(),
        old[8].clone(),
        grant,
        old[9].clone(),
        old[12].clone(),
        old[13].clone(),
    ];
    accounts[4].is_writable = true;
    accounts[10].is_writable = false;
    for i in 0..count {
        let mint = if i == 0 {
            accounts[8].clone()
        } else {
            account(
                Pubkey::new_unique(),
                spl_token::ID,
                10_000_000,
                accounts[8].try_borrow_data().unwrap().to_vec(),
                false,
                false,
                false,
            )
        };
        let source = account(
            vault_address(accounts[4].key, mint.key, &spl_token::ID),
            spl_token::ID,
            2_039_280,
            packed_token(*mint.key, *accounts[4].key, 0),
            false,
            true,
            false,
        );
        let mut bytes = vec![0; 112];
        bytes[..8].copy_from_slice(b"WMVLT001");
        bytes[8..10].copy_from_slice(&[1, 1]);
        bytes[10..42].copy_from_slice(accounts[2].key.as_ref());
        bytes[42..74].copy_from_slice(mint.key.as_ref());
        bytes[74..106].copy_from_slice(spl_token::ID.as_ref());
        let record = account(
            Pubkey::find_program_address(
                &[
                    VAULT_RECORD_SEED,
                    accounts[2].key.as_ref(),
                    mint.key.as_ref(),
                ],
                &master,
            )
            .0,
            master,
            1_670_400,
            bytes,
            false,
            true,
            false,
        );
        accounts.extend([record, source, mint]);
    }
    let mut data = vec![RECYCLE];
    for value in [0u64, 7, 7, 1, 1, 1, count as u64 * 2_039_280] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.push(count as u8);
    (master, accounts, data)
}

fn allocate_grant(master: &Pubkey, infos: &[AccountInfo<'_>]) -> ProgramResult {
    let amount = Rent::default().minimum_balance(GRANT_LEN);
    **infos[0].try_borrow_mut_lamports()? -= amount;
    **infos[1].try_borrow_mut_lamports()? += amount;
    infos[1].assign(master);
    *infos[1].try_borrow_mut_data()? = Box::leak(vec![0; GRANT_LEN].into_boxed_slice());
    Ok(())
}

#[test]
fn committed_nonce_and_bounded_grant_precede_cpi_and_reconcile_one_to_four_sources() {
    for count in 1..=MAX_BATCH {
        let (master, accounts, data) = fixture(count);
        let owner_before = accounts[0].lamports();
        let authority_before = accounts[4].lamports();
        let mut calls = 0;
        process(
            &master,
            &accounts,
            &data,
            || Ok(Rent::default()),
            || Ok(1),
            |ix, infos, seeds| {
                calls += 1;
                if ix.program_id == system_program::ID {
                    assert_eq!(seeds[0][0], GRANT_SEED);
                    return allocate_grant(&master, infos);
                }
                assert_eq!(ix.program_id, *accounts[14].key);
                assert_eq!(
                    BusinessRecord::decode(&accounts[2].try_borrow_data()?)?.tool_nonce,
                    8
                );
                let installed = Installation::decode(&accounts[7].try_borrow_data()?)?;
                assert!(installed.used);
                assert_eq!(installed.cleanup_proof, CleanupProof::None);
                assert_eq!(installed.obligations, 1);
                assert_eq!(installed.revision, 2);
                assert_eq!(seeds.len(), 2);
                for (seeds, expected) in [(seeds[0], accounts[11].key), (seeds[1], accounts[4].key)]
                {
                    assert_eq!(
                        Pubkey::create_program_address(seeds, &master).unwrap(),
                        *expected
                    );
                }
                assert_eq!(infos.len(), 4 + 2 * count);
                let forwarded: Vec<_> = infos
                    .iter()
                    .zip(&ix.accounts)
                    .map(|(info, meta)| {
                        let mut copy = info.clone();
                        copy.is_signer = meta.is_signer;
                        copy.is_writable = meta.is_writable;
                        copy
                    })
                    .collect();
                let grant = wm_tool_interface::validate_grant(
                    &forwarded[0],
                    &wm_tool_interface::CallBinding {
                        master: &master,
                        tool: &ix.program_id,
                        operation: 1,
                        nonce: 7,
                        payload: &ix.data,
                        accounts: &forwarded[1..],
                        invocation_height: 2,
                    },
                )?;
                assert_eq!(grant.installation, *accounts[7].key);
                assert_eq!(ix.data[0], 2);
                for source in infos[3..infos.len() - 1]
                    .chunks_exact(2)
                    .map(|pair| &pair[0])
                {
                    **infos[1].try_borrow_mut_lamports()? += source.lamports();
                    **source.try_borrow_mut_lamports()? = 0;
                    *source.try_borrow_mut_data()? = &mut [];
                    source.assign(&system_program::ID);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            accounts[0].lamports(),
            owner_before + count as u64 * 1_670_400
        );
        assert_eq!(
            accounts[4].lamports(),
            authority_before + count as u64 * 2_039_280
        );
        assert_eq!(accounts[11].lamports(), 0);
        assert!(accounts[11]
            .try_borrow_data()
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        let index = TreasuryIndex::decode(&accounts[5].try_borrow_data().unwrap()).unwrap();
        assert_eq!((index.open_vaults, index.revision), (0, 2));
        let installed = Installation::decode(&accounts[7].try_borrow_data().unwrap()).unwrap();
        assert!(installed.used);
        assert_eq!(installed.cleanup_proof, CleanupProof::RecyclerV1);
        assert_eq!(installed.obligations, 0);
    }
}

#[test]
fn a_new_operation_cannot_certify_unknown_legacy_use() {
    let (master, accounts, data) = fixture(1);
    let mut installed = Installation::decode(&accounts[7].try_borrow_data().unwrap()).unwrap();
    installed.used = true;
    installed.cleanup_proof = CleanupProof::None;
    accounts[7]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&installed.encode().unwrap());
    assert_eq!(
        process(
            &master,
            &accounts,
            &data,
            || unreachable!(),
            || unreachable!(),
            |_, _, _| unreachable!()
        ),
        Err(ProgramError::Custom(137))
    );
}

#[test]
fn payload_lengths_counts_and_privilege_roles_reject_before_cpi() {
    let (master, accounts, data) = fixture(1);
    for length in 0..=60 {
        if length == 58 {
            continue;
        }
        let mut changed = data.clone();
        changed.resize(length, 0);
        assert_eq!(
            process(
                &master,
                &accounts,
                &changed,
                || unreachable!(),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
    for count in [0, 5, 255] {
        let mut changed = data.clone();
        changed[57] = count;
        assert_eq!(
            process(
                &master,
                &accounts,
                &changed,
                || unreachable!(),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
    for position in 0..accounts.len() {
        let mut changed = accounts.clone();
        changed[position].is_writable = !changed[position].is_writable;
        assert_eq!(
            process(
                &master,
                &changed,
                &data,
                || unreachable!(),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::InvalidAccountData)
        );
    }
    for (offset, error) in [
        (1, 101),
        (9, 102),
        (17, 131),
        (25, 106),
        (33, 106),
        (41, 123),
    ] {
        let mut changed = data.clone();
        changed[offset] += 1;
        assert_eq!(
            process(
                &master,
                &accounts,
                &changed,
                || unreachable!(),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::Custom(error))
        );
    }
}

#[test]
fn rejects_protected_nonempty_untracked_and_unsupported_sources() {
    for case in 0..8 {
        let (master, mut accounts, data) = fixture(1);
        match case {
            0 => accounts[16] = accounts[9].clone(),
            1 => accounts[16] = accounts[10].clone(),
            2 => accounts[15].assign(&system_program::ID),
            3 => accounts[16].try_borrow_mut_data().unwrap()[64] = 1,
            4 => accounts[17].assign(&spl_token_2022::ID),
            5 => accounts[16].try_borrow_mut_data().unwrap()[108] = 2,
            6 => accounts[16].try_borrow_mut_data().unwrap()[72] = 1,
            _ => accounts[15].try_borrow_mut_data().unwrap()[9] = 0,
        }
        assert!(process(
            &master,
            &accounts,
            &data,
            || unreachable!(),
            || unreachable!(),
            |_, _, _| unreachable!()
        )
        .is_err());
    }
}

#[test]
fn rejects_paused_retired_deficient_unsettled_or_closing_installations() {
    for case in 0..7 {
        let (master, accounts, data) = fixture(1);
        let expected = match case {
            0 => {
                accounts[1].try_borrow_mut_data().unwrap()[137] = 1;
                100
            }
            1 => {
                accounts[6].try_borrow_mut_data().unwrap()[9] = 2;
                129
            }
            2 => {
                let mut policy =
                    ToolRegistration::decode(&accounts[6].try_borrow_data().unwrap()).unwrap();
                policy.required_stake_units = 11;
                accounts[6]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&policy.encode().unwrap());
                134
            }
            3 => {
                accounts[1].try_borrow_mut_data().unwrap()[105] = 2;
                133
            }
            4 => {
                let mut state =
                    Installation::decode(&accounts[7].try_borrow_data().unwrap()).unwrap();
                state.used = true;
                state.obligations = 1;
                accounts[7]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&state.encode().unwrap());
                132
            }
            5 => {
                accounts[2].try_borrow_mut_data().unwrap()[193] = 3;
                121
            }
            _ => {
                accounts[6].try_borrow_mut_data().unwrap()[9] = 1;
                129
            }
        };
        assert_eq!(
            process(
                &master,
                &accounts,
                &data,
                || unreachable!(),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::Custom(expected))
        );
    }
}

#[test]
fn rejects_overflows_minimum_recovery_wrong_grant_and_underfunded_stake() {
    for case in 0..7 {
        let (master, mut accounts, mut data) = fixture(1);
        match case {
            0 => {
                accounts[2].try_borrow_mut_data().unwrap()[200..208]
                    .copy_from_slice(&u64::MAX.to_le_bytes());
                data[17..25].copy_from_slice(&u64::MAX.to_le_bytes());
            }
            1 => {
                accounts[7].try_borrow_mut_data().unwrap()[184..192]
                    .copy_from_slice(&u64::MAX.to_le_bytes());
                data[25..33].copy_from_slice(&u64::MAX.to_le_bytes());
            }
            2 => {
                accounts[5].try_borrow_mut_data().unwrap()[50..58]
                    .copy_from_slice(&u64::MAX.to_le_bytes());
                data[41..49].copy_from_slice(&u64::MAX.to_le_bytes());
            }
            3 => data[49..57].copy_from_slice(&u64::MAX.to_le_bytes()),
            4 => accounts[11].key = Box::leak(Box::new(Pubkey::new_unique())),
            5 => accounts[10].try_borrow_mut_data().unwrap()[64] = 9,
            _ => **accounts[4].try_borrow_mut_lamports().unwrap() = u64::MAX,
        }
        assert!(process(
            &master,
            &accounts,
            &data,
            || unreachable!(),
            || Ok(1),
            |_, _, _| unreachable!()
        )
        .is_err());
    }
}

#[test]
fn tool_errors_and_success_without_settlement_propagate_instead_of_finalizing() {
    for returns_error in [true, false] {
        let (master, accounts, data) = fixture(1);
        let error = process(
            &master,
            &accounts,
            &data,
            || Ok(Rent::default()),
            || Ok(1),
            |ix, infos, _| {
                if ix.program_id == system_program::ID {
                    allocate_grant(&master, infos)
                } else if returns_error {
                    Err(ProgramError::Custom(7005))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(
            error,
            ProgramError::Custom(if returns_error { 7005 } else { 136 })
        );
        assert_eq!(
            TreasuryIndex::decode(&accounts[5].try_borrow_data().unwrap())
                .unwrap()
                .open_vaults,
            1
        );
    }
}
