use super::super::{
    allocation::tests::allocate,
    engine::tests::{invoked, invoked_fixture},
    tests::{corrupt_data, fixture, try_corrupt_data},
};
use super::*;
use crate::creation::eligibility::tests::{copy, snapshot, Fixture};
use sovereign_protocol_abi::creation_eligibility::CreationEligibilitySourceV1;

fn clock() -> Clock {
    Clock {
        slot: 1234,
        epoch: 42,
        unix_timestamp: 1_900_000_000,
        ..Clock::default()
    }
}

fn committed(kind: usize) -> (Fixture, CommittedEligibilityCreation) {
    let (f, invoked) = invoked(kind);
    let committed = invoked
        .commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(clock()))
        .unwrap();
    (f, committed)
}

pub(crate) fn native_ownership(
    ids: &ProgramIds,
    instruction: &Instruction,
    infos: &mut [AccountInfo<'_>],
    seeds: &[&[&[u8]]],
    fail_at: Option<usize>,
) -> Result<(), ProgramError> {
    assert_eq!(instruction.program_id, ids.engine);
    assert_eq!(infos.len(), 6);
    assert_eq!(infos[5].key, &ids.engine);
    assert!(infos[5].executable);
    assert_eq!(seeds.len(), 1);
    assert_eq!(
        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
        *infos[0].key
    );
    let mut child = infos[..5].to_vec();
    for (index, (account, meta)) in child.iter_mut().zip(&instruction.accounts).enumerate() {
        assert_eq!(account.key, &meta.pubkey);
        assert!(!meta.is_writable || account.is_writable);
        assert!(!meta.is_signer || account.is_signer || index == 0);
        account.is_signer = meta.is_signer;
        account.is_writable = meta.is_writable;
    }
    let mut calls = 0;
    let result = crate::engine_initialization::initialize_engine_ownership_with(
        &ids.engine,
        ids,
        &mut child,
        &instruction.data,
        || Ok(Rent::default()),
        |instruction, infos, seeds| {
            let current = calls;
            calls += 1;
            if fail_at == Some(current) {
                return Err(ProgramError::Custom(873));
            }
            allocate(&ids.engine, instruction, infos, seeds)
        },
    );
    if let Err(error) = result {
        return match error {
            RuntimeError::Program(error) => Err(error),
            error => panic!("unexpected Engine ownership error: {error:?}"),
        };
    }
    assert_eq!(calls, 2);
    for (parent, mut inner) in infos.iter_mut().zip(child) {
        inner.is_signer = parent.is_signer;
        inner.is_writable = parent.is_writable;
        *parent = inner;
    }
    Ok(())
}

#[test]
fn v3_commit_writes_exact_source_evidence_and_only_the_three_coordinator_records() {
    for kind in 0..5 {
        let (f, stage) = invoked(kind);
        let before = snapshot(&f.accounts);
        let evidence = stage.creation().token().snapshot().clone();
        let returned = stage.returned().clone();
        let original_protocol = stage.creation().token().protocol().clone();
        let committed = stage
            .commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(clock()))
            .unwrap();
        committed
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
        let decoded: SovereignV3 =
            crate::decode_runtime_account(&f.accounts[3], f.accounts[3].key, &f.ids.coordinator)
                .unwrap();
        assert_eq!(&decoded, committed.sovereign());
        assert_eq!(decoded.eligibility.snapshot(), &evidence);
        assert_eq!(decoded.created_at, clock().unix_timestamp);
        assert_eq!(committed.creation_slot(), clock().slot);
        assert_eq!(decoded.event_sequence, 0);
        assert_eq!(decoded.account_version, 3);
        assert_eq!(
            decoded.initial_spendable_inventory,
            returned.initialization.actual_inventory
        );
        assert_eq!(decoded.fee_policy, returned.policy);
        assert_eq!(decoded.creator, f.accounts[0].key.to_bytes());
        assert_eq!(decoded.engine_pool, f.accounts[5].key.to_bytes());
        assert_eq!(decoded.sovereign_name, f.accounts[4].key.to_bytes());
        assert_eq!(decoded.token_mint, f.accounts[9].key.to_bytes());
        let mut expected_protocol = original_protocol;
        expected_protocol.sovereign_counter += 1;
        assert_eq!(committed.protocol(), &expected_protocol);
        assert_eq!(
            crate::decode_runtime_account::<ProtocolState>(
                &f.accounts[1],
                f.accounts[1].key,
                &f.ids.coordinator
            )
            .unwrap(),
            expected_protocol
        );
        assert_eq!(
            crate::decode_runtime_account::<SovereignName>(
                &f.accounts[4],
                f.accounts[4].key,
                &f.ids.coordinator
            )
            .unwrap(),
            *committed.name()
        );
        assert_eq!(f.accounts[3].data_len(), 1234);
        if evidence.source() == CreationEligibilitySourceV1::Admin {
            assert!(f.accounts[3].try_borrow_data().unwrap()[574..804]
                .iter()
                .all(|byte| *byte == 0));
        }
        for (role, (account, initial)) in f.accounts.iter().zip(&before).enumerate() {
            assert_eq!(account.lamports(), initial.0);
            if ![1, 3, 4].contains(&role) {
                assert_eq!(&**account.try_borrow_data().unwrap(), &initial.1);
            }
        }
    }
}

#[test]
fn v3_commit_rechecks_every_dependency_after_clock_without_partial_writes() {
    for role in 0..26 {
        for balance in [false, true] {
            let (f, stage) = invoked(3);
            let observed = f.accounts.clone();
            let mut after_clock = None;
            let result = stage.commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || {
                let changed = if balance {
                    **observed[role].try_borrow_mut_lamports().unwrap() += 1;
                    Ok(())
                } else {
                    try_corrupt_data(&observed[role])
                };
                after_clock = Some(snapshot(&observed));
                changed.map_err(RuntimeError::Program)?;
                Ok(clock())
            });
            assert!(result.is_err(), "{role} {balance}");
            assert_eq!(snapshot(&f.accounts), after_clock.unwrap());
        }
    }
    let (f, stage) = invoked(0);
    let before = snapshot(&f.accounts);
    assert!(matches!(
        stage.commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || Err(
            RuntimeError::Program(ProgramError::UnsupportedSysvar)
        )),
        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
    ));
    assert_eq!(snapshot(&f.accounts), before);
}

#[test]
fn v3_commit_acquires_all_write_borrows_before_changing_any_record() {
    for role in [1, 3, 4] {
        let (f, stage) = invoked(3);
        let before = snapshot(&f.accounts);
        let held = f.accounts[role].try_borrow_data().unwrap();
        let result = stage.commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(clock()));
        assert!(matches!(
            result,
            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
        ));
        drop(held);
        assert_eq!(snapshot(&f.accounts), before);
    }
}

#[test]
fn v3_commit_rejects_stale_context_and_flags_before_clock() {
    for fault in [
        "context",
        "engine",
        "count",
        "key",
        "owner",
        "signer",
        "writable",
        "executable",
    ] {
        let (mut f, stage) = invoked(3);
        let mut ids = f.ids;
        match fault {
            "engine" => ids.engine = LEGACY_TOKEN_PROGRAM,
            "count" => {
                f.accounts.pop();
            }
            "key" => f.accounts[3].key = &LEGACY_TOKEN_PROGRAM,
            "owner" => f.accounts[3].owner = &LEGACY_TOKEN_PROGRAM,
            "signer" => f.accounts[3].is_signer = true,
            "writable" => f.accounts[3].is_writable = false,
            "executable" => f.accounts[3].executable = true,
            _ => {}
        }
        let before = snapshot(&f.accounts);
        assert!(stage
            .commit_with(
                if fault == "context" {
                    &f.ids.engine
                } else {
                    &f.ids.coordinator
                },
                &ids,
                &f.accounts,
                || panic!("invalid context precedes clock"),
            )
            .is_err());
        assert_eq!(snapshot(&f.accounts), before);
    }
}

#[test]
fn v3_ownership_initializes_both_native_records_without_transferring_lamports() {
    for kind in 0..5 {
        let (mut f, stage) = committed(kind);
        let before = snapshot(&f.accounts);
        let mut calls = 0;
        let owned = stage
            .initialize_ownership_with(
                &f.ids.coordinator,
                &f.ids,
                &mut f.accounts,
                |instruction, infos, seeds| {
                    assert_eq!(seeds[0][0], b"sovereign_ownership_v1");
                    calls += 1;
                    allocate(&f.ids.coordinator, instruction, infos, seeds)
                },
                |instruction, infos, seeds| {
                    native_ownership(&f.ids, instruction, infos, seeds, None)
                },
            )
            .unwrap();
        assert_eq!(calls, 2);
        owned
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
        assert_eq!(
            crate::decode_runtime_account::<SovereignOwnershipV1>(
                &f.accounts[16],
                f.accounts[16].key,
                &f.ids.coordinator
            )
            .unwrap(),
            *owned.coordinator()
        );
        assert_eq!(
            crate::decode_runtime_account::<EngineOwnershipV1>(
                &f.accounts[17],
                f.accounts[17].key,
                &f.ids.engine
            )
            .unwrap(),
            *owned.engine()
        );
        assert_eq!(owned.coordinator().authority, owned.engine().authority);
        assert_eq!(
            owned.coordinator().authority.current_owner,
            f.accounts[0].key.to_bytes()
        );
        assert_eq!(
            owned.coordinator().authority.original_creator,
            f.accounts[0].key.to_bytes()
        );
        assert_eq!(
            owned.coordinator().authority.sovereign,
            f.accounts[3].key.to_bytes()
        );
        assert_eq!(
            owned.coordinator().authority.engine_pool,
            f.accounts[5].key.to_bytes()
        );
        assert!(!owned.coordinator().authority.permanently_locked);
        assert_eq!(owned.coordinator().authority.ownership_revision, 0);
        assert!(!owned.coordinator().offer.active);
        assert_eq!(owned.coordinator().sale_nonce, 0);
        assert_eq!(f.accounts[16].data_len(), 205);
        assert_eq!(f.accounts[17].data_len(), 147);
        for (role, (account, initial)) in f.accounts.iter().zip(&before).enumerate() {
            assert_eq!(account.lamports(), initial.0);
            if ![16, 17].contains(&role) {
                assert_eq!(&**account.try_borrow_data().unwrap(), &initial.1);
            }
        }
        assert_eq!(owned.committed().sovereign().event_sequence, 0);
    }
}

#[test]
fn v3_ownership_stops_at_every_coordinator_and_engine_cpi_failure() {
    for phase in 0..5 {
        let (mut f, stage) = committed(3);
        let mut calls = 0;
        let result = stage.initialize_ownership_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds| {
                let current = calls;
                calls += 1;
                if phase == current {
                    return Err(ProgramError::Custom(873));
                }
                allocate(&f.ids.coordinator, instruction, infos, seeds)
            },
            |instruction, infos, seeds| {
                if phase == 2 {
                    return Err(ProgramError::Custom(873));
                }
                native_ownership(&f.ids, instruction, infos, seeds, Some(phase - 3))
            },
        );
        assert!(matches!(
            result,
            Err(RuntimeError::Program(ProgramError::Custom(873)))
        ));
        assert_eq!(calls, if phase < 2 { phase + 1 } else { 2 });
    }
}

#[test]
fn v3_ownership_rechecks_all_dependencies_at_every_parent_cpi_boundary() {
    for step in 0..3 {
        for role in 0..26 {
            for balance in [false, true] {
                let (mut f, stage) = committed(3);
                let observed = f.accounts.clone();
                let corrupt = || -> Result<(), ProgramError> {
                    if balance {
                        **observed[role].try_borrow_mut_lamports().unwrap() += 1;
                    } else {
                        try_corrupt_data(&observed[role])?;
                    }
                    Ok(())
                };
                let mut calls = 0;
                let result = stage.initialize_ownership_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |instruction, infos, seeds| {
                        allocate(&f.ids.coordinator, instruction, infos, seeds)?;
                        let current = calls;
                        calls += 1;
                        if current == step {
                            corrupt()?;
                        }
                        Ok(())
                    },
                    |instruction, infos, seeds| {
                        assert_eq!(step, 2);
                        native_ownership(&f.ids, instruction, infos, seeds, None)?;
                        corrupt()?;
                        Ok(())
                    },
                );
                assert!(result.is_err(), "{step} {role} {balance}");
                assert_eq!(calls, if step == 0 { 1 } else { 2 });
            }
        }
    }
}

#[test]
fn v3_ownership_rejects_noops_corrupted_records_and_changed_cpi_identities() {
    for step in 0..3 {
        for fault in [
            "noop",
            "key",
            "owner",
            "signer",
            "writable",
            "executable",
            "size",
            "data",
        ] {
            let (mut f, stage) = committed(3);
            let corrupt = |infos: &mut [AccountInfo<'_>], target: usize| match fault {
                "key" => infos[target].key = &LEGACY_TOKEN_PROGRAM,
                "owner" => infos[target].owner = &LEGACY_TOKEN_PROGRAM,
                "signer" => infos[target].is_signer = !infos[target].is_signer,
                "writable" => infos[target].is_writable = !infos[target].is_writable,
                "executable" => infos[target].executable = true,
                "size" => {
                    *infos[target].try_borrow_mut_data().unwrap() =
                        Box::leak(alloc::vec![0; 204].into_boxed_slice())
                }
                "data" => corrupt_data(&infos[target]),
                _ => {}
            };
            let mut calls = 0;
            assert!(
                stage
                    .initialize_ownership_with(
                        &f.ids.coordinator,
                        &f.ids,
                        &mut f.accounts,
                        |instruction, infos, seeds| {
                            let current = calls;
                            calls += 1;
                            if current == step && fault == "noop" {
                                return Ok(());
                            }
                            allocate(&f.ids.coordinator, instruction, infos, seeds)?;
                            if current == step {
                                corrupt(infos, 0);
                            }
                            Ok(())
                        },
                        |instruction, infos, seeds| {
                            assert_eq!(step, 2);
                            if fault == "noop" {
                                return Ok(());
                            }
                            native_ownership(&f.ids, instruction, infos, seeds, None)?;
                            corrupt(infos, 3);
                            Ok(())
                        },
                    )
                    .is_err(),
                "{step} {fault}"
            );
        }
    }
}

#[test]
fn v3_ownership_preserves_prefunding_self_treasury_and_zero_funding() {
    for kind in 0..4 {
        for mode in ["excess", "self_treasury", "zero_funding"] {
            let mut f = fixture(kind);
            for role in TARGET_ROLES {
                **f.accounts[role].try_borrow_mut_lamports().unwrap() = u64::MAX;
            }
            if mode == "self_treasury" {
                let creator = f.accounts[0].key.to_bytes();
                f.change::<ProtocolState>(1, |p| p.treasury = creator);
                f.accounts[2] = f.accounts[0].clone();
            }
            if mode == "zero_funding" {
                f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = 0);
                **f.accounts[0].try_borrow_mut_lamports().unwrap() = 0;
            }
            let (mut f, invoked) = invoked_fixture(f);
            let before = snapshot(&f.accounts);
            let committed = invoked
                .commit_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(clock()))
                .unwrap();
            let owned = committed
                .initialize_ownership_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |instruction, infos, seeds| {
                        allocate(&f.ids.coordinator, instruction, infos, seeds)
                    },
                    |instruction, infos, seeds| {
                        native_ownership(&f.ids, instruction, infos, seeds, None)
                    },
                )
                .unwrap();
            owned
                .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                .unwrap();
            for (account, initial) in f.accounts.iter().zip(&before) {
                assert_eq!(account.lamports(), initial.0, "{kind} {mode}");
            }
        }
    }
}

#[test]
fn v3_ownership_propagates_borrows_before_cpi_and_before_final_installation() {
    for role in 0..26 {
        for data in [false, true] {
            let (mut f, committed) = committed(3);
            let borrowed = f.accounts[role].clone();
            let held_data = data.then(|| borrowed.try_borrow_mut_data().unwrap());
            let held_balance = (!data).then(|| borrowed.try_borrow_mut_lamports().unwrap());
            assert!(matches!(
                committed.initialize_ownership_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |_, _, _| panic!("borrow must precede System CPI"),
                    |_, _, _| panic!("borrow must precede Engine CPI"),
                ),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            ));
            drop((held_data, held_balance));
        }
    }
    let (mut f, committed) = committed(3);
    let coordinator_ownership = f.accounts[16].clone();
    let mut held = None;
    let result = committed.initialize_ownership_with(
        &f.ids.coordinator,
        &f.ids,
        &mut f.accounts,
        |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
        |instruction, infos, seeds| {
            native_ownership(&f.ids, instruction, infos, seeds, None)?;
            held = Some(coordinator_ownership.try_borrow_data().unwrap());
            Ok(())
        },
    );
    assert!(matches!(
        result,
        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
    ));
    drop(held);
    assert!(f.accounts[16]
        .try_borrow_data()
        .unwrap()
        .iter()
        .all(|byte| *byte == 0));
}

#[test]
fn v3_owned_receipt_checks_every_dependency_and_both_ownership_records() {
    let (mut f, stage) = committed(3);
    let owned = stage
        .initialize_ownership_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
            |instruction, infos, seeds| native_ownership(&f.ids, instruction, infos, seeds, None),
        )
        .unwrap();
    for role in 0..26 {
        let original = f.accounts[role].clone();
        f.accounts[role] = copy(&original);
        corrupt_data(&f.accounts[role]);
        assert!(owned
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        f.accounts[role] = original;
        owned
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
    }
}
