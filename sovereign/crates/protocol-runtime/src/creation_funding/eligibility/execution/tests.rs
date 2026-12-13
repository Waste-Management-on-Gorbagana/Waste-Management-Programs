use super::super::{
    allocation::tests::allocate,
    commit::tests::native_ownership,
    engine::tests::native_engine,
    tests::{corrupt_data, fixture, maximum_metadata_fixture, transfer, try_corrupt_data},
};
use super::*;
use crate::creation::eligibility::tests::{copy, snapshot, Fixture};
use alloc::{boxed::Box, collections::BTreeSet, vec};
use core::cell::{Cell, RefCell};
use sovereign_protocol_abi::{
    accounts::ProtocolState, admin_approval::AdminTokenDecisionV1,
    events::SovereignEligibilityCreatedV1,
};

#[cfg(any(
    feature = "production-lifecycle",
    all(
        feature = "eligibility-management-sbf-fixture",
        feature = "approval-sbf-fixture"
    )
))]
mod claim_cpi;
#[cfg(feature = "approval-sbf-fixture")]
mod dumpster_validator;
#[cfg(feature = "production-creation")]
mod production_creation_validator;
#[cfg(feature = "production-lifecycle")]
#[path = "tests/dumpster_validator/owner_lifecycle_replay.rs"]
mod production_owner_lifecycle_replay;
mod validator;

fn clock() -> Clock {
    Clock {
        slot: 1234,
        epoch: 42,
        unix_timestamp: 1_900_000_000,
        ..Clock::default()
    }
}

fn emit(
    ids: &ProgramIds,
    instruction: &Instruction,
    infos: &[AccountInfo<'_>],
    seeds: &[&[&[u8]]],
) -> Result<(), RuntimeError> {
    assert_eq!(instruction.program_id, ids.coordinator);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[1].key, &ids.coordinator);
    assert!(infos[1].executable);
    assert!(!infos[0].is_signer);
    assert_eq!(
        instruction.accounts,
        vec![solana_instruction::AccountMeta::new_readonly(
            *infos[0].key,
            true
        )]
    );
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].len(), 2);
    assert_eq!(seeds[0][0], b"__event_authority");
    assert_eq!(
        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
        *infos[0].key
    );
    let mut authority = infos[0].clone();
    authority.is_signer = true;
    crate::dispatch::process_coordinator(&ids.coordinator, ids, &[authority], &instruction.data)
}

fn run(f: &mut Fixture) -> CompletedEligibilityCreation {
    let data = f.data();
    execute_with(
        &f.ids.coordinator,
        &f.ids,
        &mut f.accounts,
        &data,
        (|| Ok(Rent::default()), || Ok(42), || Ok(clock())),
        (
            transfer,
            |i, a, s| allocate(&f.ids.coordinator, i, a, s),
            |i, a, s, e| native_engine(&f.ids, i, a, s, e),
            |i, a, s| native_ownership(&f.ids, i, a, s, None),
            |i, a, s| emit(&f.ids, i, a, s),
        ),
    )
    .unwrap()
}

#[cfg(feature = "production-creation")]
#[test]
fn production_creation_executes_both_eligibility_sources_atomically() {
    use sovereign_protocol_abi::creation_eligibility::{
        CreationEligibilitySourceV1, CreationEvidenceV1,
    };

    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let mut f = crate::creation::eligibility::tests::production_fixture(source);
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = 2_000_000_000;
        **f.accounts[1].try_borrow_mut_lamports().unwrap() = 10;
        for role in TARGET_ROLES {
            **f.accounts[role].try_borrow_mut_lamports().unwrap() = 0;
        }
        let before: u128 = f
            .accounts
            .iter()
            .map(|account| u128::from(account.lamports()))
            .sum();
        let ids = f.ids;
        let data = f.data();
        let completed = execute_with_mode(
            &ids.coordinator,
            &ids,
            &mut f.accounts,
            &data,
            true,
            (|| Ok(Rent::default()), || Ok(42), || Ok(clock())),
            (
                transfer,
                |instruction, accounts, seeds| {
                    allocate(&ids.coordinator, instruction, accounts, seeds)
                },
                |instruction, accounts, seeds, engine| {
                    native_engine(&ids, instruction, accounts, seeds, engine)
                },
                |instruction, accounts, seeds| {
                    native_ownership(&ids, instruction, accounts, seeds, None)
                },
                |instruction, accounts, seeds| emit(&ids, instruction, accounts, seeds),
            ),
        )
        .unwrap();
        completed
            .verify_current_accounts(&ids.coordinator, &ids, &f.accounts)
            .unwrap();
        assert_ne!(completed.event().header.sovereign, [0; 32]);
        assert_eq!(completed.event().header.sequence, 0);
        assert_eq!(completed.event().header.slot, clock().slot);
        match (&source, &completed.event().eligibility.snapshot().evidence) {
            (CreationEligibilitySourceV1::Admin, CreationEvidenceV1::Admin(_))
            | (CreationEligibilitySourceV1::Dumpster, CreationEvidenceV1::Dumpster(_)) => {}
            other => panic!("unexpected production evidence: {other:?}"),
        }
        assert_eq!(f.accounts[3].owner, &ids.coordinator);
        assert_eq!(f.accounts[5].owner, &ids.engine);
        assert_eq!(f.accounts[16].owner, &ids.coordinator);
        assert_eq!(f.accounts[17].owner, &ids.engine);
        assert_eq!(
            before,
            f.accounts
                .iter()
                .map(|account| u128::from(account.lamports()))
                .sum()
        );
    }
}

fn unique_lamports(accounts: &[AccountInfo<'_>]) -> u128 {
    let mut seen = BTreeSet::new();
    accounts
        .iter()
        .filter(|a| seen.insert(*a.key))
        .map(|a| u128::from(a.lamports()))
        .sum()
}

#[test]
fn executor_lock_reuse_matches_standalone_stages_and_releases_borrows() {
    for kind in [0, 3, 4] {
        let make = || {
            if kind == 4 {
                maximum_metadata_fixture()
            } else {
                fixture(kind)
            }
        };
        let mut atomic = make();
        let completed = run(&mut atomic);
        let mut staged = make();
        let ids = staged.ids;
        let data = staged.data();
        let expected = fund_with(
            &ids.coordinator,
            &ids,
            &staged.accounts,
            &data,
            || Ok(Rent::default()),
            transfer,
        )
        .unwrap()
        .allocate_coordinator_with(&ids.coordinator, &ids, &mut staged.accounts, |i, a, s| {
            allocate(&ids.coordinator, i, a, s)
        })
        .unwrap()
        .prepare_engine_with(&ids.coordinator, &ids, &staged.accounts, || Ok(42))
        .unwrap()
        .invoke_engine_with(
            &ids.coordinator,
            &ids,
            &mut staged.accounts,
            |i, a, s, e| native_engine(&ids, i, a, s, e),
        )
        .unwrap()
        .commit_with(&ids.coordinator, &ids, &staged.accounts, || Ok(clock()))
        .unwrap()
        .initialize_ownership_with(
            &ids.coordinator,
            &ids,
            &mut staged.accounts,
            |i, a, s| allocate(&ids.coordinator, i, a, s),
            |i, a, s| native_ownership(&ids, i, a, s, None),
        )
        .unwrap()
        .complete_event_with(&ids.coordinator, &ids, &staged.accounts, |i, a, s| {
            emit(&ids, i, a, s)
        })
        .unwrap();
        assert_eq!(snapshot(&atomic.accounts), snapshot(&staged.accounts));
        assert_eq!(completed.event(), expected.event());
        assert_eq!(
            completed.owned().committed().invoked().returned(),
            expected.owned().committed().invoked().returned()
        );
        for role in [9, 25]
            .into_iter()
            .filter(|role| *role < atomic.accounts.len())
        {
            let last = atomic.accounts[role].data_len() - 1;
            atomic.accounts[role].try_borrow_mut_data().unwrap()[last] ^= 1;
            assert!(completed
                .verify_current_accounts(&ids.coordinator, &ids, &atomic.accounts)
                .is_err());
            atomic.accounts[role].try_borrow_mut_data().unwrap()[last] ^= 1;
            completed
                .verify_current_accounts(&ids.coordinator, &ids, &atomic.accounts)
                .unwrap();
        }
    }
}

#[test]
fn v3_full_execution_emits_exact_event_once_after_both_ownership_records() {
    for kind in 0..5 {
        let mut f = if kind == 4 {
            maximum_metadata_fixture()
        } else {
            fixture(kind)
        };
        let before = unique_lamports(&f.accounts);
        let observed = f.accounts.clone();
        let trace = RefCell::new(Vec::new());
        let data = f.data();
        let mut emitted = None;
        let completed = execute_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            &data,
            (|| Ok(Rent::default()), || Ok(42), || Ok(clock())),
            (
                |i, a| {
                    trace.borrow_mut().push("transfer");
                    transfer(i, a)
                },
                |i, a, s| {
                    trace.borrow_mut().push("system");
                    allocate(&f.ids.coordinator, i, a, s)
                },
                |i, a, s, e| {
                    trace.borrow_mut().push("engine");
                    native_engine(&f.ids, i, a, s, e)
                },
                |i, a, s| {
                    trace.borrow_mut().push("ownership");
                    native_ownership(&f.ids, i, a, s, None)
                },
                |i, a, s| {
                    trace.borrow_mut().push("event");
                    for (role, name) in [(16, "SovereignOwnershipV1"), (17, "EngineOwnershipV1")] {
                        assert_eq!(
                            &observed[role].try_borrow_data().unwrap()[..8],
                            &sovereign_protocol_abi::discriminator("account", name)
                        );
                    }
                    assert_eq!(i.data.len(), 1297);
                    emitted = Some(SovereignEligibilityCreatedV1::decode_cpi(&i.data).unwrap());
                    emit(&f.ids, i, a, s)
                },
            ),
        )
        .unwrap();
        assert_eq!(
            &trace.borrow()[..],
            &[
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "transfer",
                "system",
                "system",
                "system",
                "system",
                "engine",
                "system",
                "system",
                "ownership",
                "event",
            ]
        );
        assert_eq!(unique_lamports(&f.accounts), before);
        completed
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
        let event = completed.event();
        let committed = completed.owned().committed();
        let sovereign = committed.sovereign();
        let returned = committed.invoked().returned();
        assert_eq!(Some(event), emitted.as_ref());
        assert_eq!(event.header.event_version, 1);
        assert_eq!(event.header.sovereign, f.accounts[3].key.to_bytes());
        assert_eq!(event.header.engine_pool, sovereign.engine_pool);
        assert_eq!(event.header.sovereign_id, sovereign.sovereign_id);
        assert_eq!(event.header.sequence, 0);
        assert_eq!(event.header.slot, clock().slot);
        assert_eq!(event.header.unix_timestamp, sovereign.created_at);
        assert_eq!(event.eligibility, sovereign.eligibility);
        assert_eq!(event.token_mint, sovereign.token_mint);
        assert_eq!(event.token_program, sovereign.token_program);
        assert_eq!(event.policy, sovereign.fee_policy);
        assert_eq!(
            event.actual_inventory_received,
            sovereign.initial_spendable_inventory
        );
        assert_eq!(
            event.source_debit,
            event.actual_inventory_received + event.creation_transfer_fee
        );
        assert_eq!(
            event.min_initial_inventory_received,
            returned.minimum_inventory
        );
        assert_eq!(
            event.creation_fee_paid,
            committed.protocol().creation_fee_lamports
        );
        let vault =
            Account::unpack(&f.accounts[8].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
        assert_eq!(vault.amount, event.actual_spendable_token_vault_balance);
        assert_eq!(f.accounts[7].lamports(), event.actual_gor_vault_balance);
        let wire = event.encode_cpi().unwrap();
        assert_eq!(
            &wire[508..928],
            &f.accounts[3].try_borrow_data().unwrap()[384..804]
        );
        assert!(
            sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1::decode_cpi(&wire)
                .is_err()
        );
    }
}

#[test]
fn v3_full_execution_preserves_prefunding_and_zero_self_treasury_cases() {
    for kind in [0, 2, 3] {
        for mode in ["prefunded", "zero", "self"] {
            let mut f = fixture(kind);
            for role in TARGET_ROLES {
                **f.accounts[role].try_borrow_mut_lamports().unwrap() = u64::MAX;
            }
            if mode == "zero" {
                f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = 0);
                **f.accounts[0].try_borrow_mut_lamports().unwrap() = 0;
            }
            if mode == "self" {
                let creator = f.accounts[0].key.to_bytes();
                f.change::<ProtocolState>(1, |p| p.treasury = creator);
                f.accounts[2] = f.accounts[0].clone();
            }
            let before = unique_lamports(&f.accounts);
            let completed = run(&mut f);
            assert_eq!(unique_lamports(&f.accounts), before);
            for role in TARGET_ROLES {
                assert_eq!(f.accounts[role].lamports(), u64::MAX);
            }
            completed
                .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                .unwrap();
        }
    }
}

#[test]
fn v3_full_execution_propagates_each_parent_cpi_failure_and_never_completes_early() {
    for fail_at in 0..18 {
        let mut f = fixture(3);
        let calls = Cell::new(0);
        let step = || {
            let current = calls.get();
            calls.set(current + 1);
            if current == fail_at {
                Err(ProgramError::Custom(875))
            } else {
                Ok(())
            }
        };
        let data = f.data();
        let result = execute_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            &data,
            (|| Ok(Rent::default()), || Ok(42), || Ok(clock())),
            (
                |i, a| {
                    step()?;
                    transfer(i, a)
                },
                |i, a, s| {
                    step()?;
                    allocate(&f.ids.coordinator, i, a, s)
                },
                |i, a, s, e| {
                    step().map_err(RuntimeError::Program)?;
                    native_engine(&f.ids, i, a, s, e)
                },
                |i, a, s| {
                    step()?;
                    native_ownership(&f.ids, i, a, s, None)
                },
                |i, a, s| {
                    step().map_err(RuntimeError::Program)?;
                    emit(&f.ids, i, a, s)
                },
            ),
        );
        assert!(matches!(
            result,
            Err(RuntimeError::Program(ProgramError::Custom(875)))
        ));
        assert_eq!(calls.get(), fail_at + 1);
    }
}

#[test]
fn v3_full_execution_rejects_denial_bad_input_and_sysvar_errors() {
    for fault in ["denial", "wire", "count", "rent", "epoch", "clock"] {
        let mut f = fixture(2);
        if fault == "denial" {
            f.change::<AdminTokenDecisionV1>(18, |d| d.active = false);
        }
        let mut data = f.data();
        if fault == "wire" {
            data.push(0);
        }
        if fault == "count" {
            f.accounts.pop();
        }
        let before = snapshot(&f.accounts);
        let effects = Cell::new(0);
        let error = || RuntimeError::Program(ProgramError::UnsupportedSysvar);
        let result = execute_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            &data,
            (
                || {
                    if fault == "rent" {
                        Err(error())
                    } else {
                        Ok(Rent::default())
                    }
                },
                || {
                    if fault == "epoch" {
                        Err(error())
                    } else {
                        Ok(42)
                    }
                },
                || {
                    if fault == "clock" {
                        Err(error())
                    } else {
                        Ok(clock())
                    }
                },
            ),
            (
                |i, a| {
                    effects.set(effects.get() + 1);
                    transfer(i, a)
                },
                |i, a, s| {
                    effects.set(effects.get() + 1);
                    allocate(&f.ids.coordinator, i, a, s)
                },
                |i, a, s, e| {
                    effects.set(effects.get() + 1);
                    native_engine(&f.ids, i, a, s, e)
                },
                |_, _, _| panic!("invalid flow must not initialize ownership"),
                |_, _, _| panic!("invalid flow must not emit"),
            ),
        );
        assert!(result.is_err(), "{fault}");
        if ["denial", "wire", "count", "rent"].contains(&fault) {
            assert_eq!(effects.get(), 0);
            assert_eq!(snapshot(&f.accounts), before);
        } else {
            assert_eq!(effects.get(), if fault == "epoch" { 13 } else { 14 });
            assert!(matches!(
                result,
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            ));
        }
    }
}

#[test]
fn v3_event_rejects_each_dependency_change_after_emission() {
    for role in 0..26 {
        for balance in [false, true] {
            let mut f = fixture(3);
            let observed = f.accounts.clone();
            let data = f.data();
            let result = execute_with(
                &f.ids.coordinator,
                &f.ids,
                &mut f.accounts,
                &data,
                (|| Ok(Rent::default()), || Ok(42), || Ok(clock())),
                (
                    transfer,
                    |i, a, s| allocate(&f.ids.coordinator, i, a, s),
                    |i, a, s, e| native_engine(&f.ids, i, a, s, e),
                    |i, a, s| native_ownership(&f.ids, i, a, s, None),
                    |i, a, s| {
                        emit(&f.ids, i, a, s)?;
                        if balance {
                            **observed[role].try_borrow_mut_lamports().unwrap() += 1;
                        } else {
                            try_corrupt_data(&observed[role]).map_err(RuntimeError::Program)?;
                        }
                        Ok(())
                    },
                ),
            );
            assert!(result.is_err(), "{role} {balance}");
        }
    }
}

#[test]
fn v3_event_receiver_authenticates_signer_context_and_exact_wire() {
    let mut f = fixture(0);
    let completed = run(&mut f);
    let wire = completed.event().encode_cpi().unwrap();
    let mut authority = f.accounts[14].clone();
    authority.is_signer = true;
    for end in 0..wire.len() {
        assert!(process_event_cpi(
            &f.ids.coordinator,
            &f.ids,
            &[authority.clone()],
            &wire[..end]
        )
        .is_err());
    }
    for offset in [0, 8, 16, 443, 475, 613, 698, 952, 1034] {
        let mut changed = wire.clone();
        changed[offset] ^= 1;
        assert!(
            process_event_cpi(&f.ids.coordinator, &f.ids, &[authority.clone()], &changed).is_err(),
            "{offset}"
        );
    }
    let mut extra = wire.clone();
    extra.push(0);
    assert!(process_event_cpi(&f.ids.coordinator, &f.ids, &[authority.clone()], &extra).is_err());
    for fault in [
        "signer",
        "writable",
        "executable",
        "key",
        "count",
        "program",
        "engine",
    ] {
        let mut signer = authority.clone();
        let mut ids = f.ids;
        match fault {
            "signer" => signer.is_signer = false,
            "writable" => signer.is_writable = true,
            "executable" => signer.executable = true,
            "key" => signer.key = &LEGACY_TOKEN_PROGRAM,
            "engine" => ids.engine = LEGACY_TOKEN_PROGRAM,
            _ => {}
        }
        let inputs = if fault == "count" {
            vec![signer.clone(), signer]
        } else {
            vec![signer]
        };
        assert!(
            process_event_cpi(
                if fault == "program" {
                    &ids.engine
                } else {
                    &ids.coordinator
                },
                &ids,
                &inputs,
                &wire,
            )
            .is_err(),
            "{fault}"
        );
    }
    #[cfg(all(
        not(feature = "eligibility-sbf-fixture"),
        not(feature = "production-creation")
    ))]
    assert!(matches!(
        crate::dispatch::process_coordinator(&f.ids.coordinator, &f.ids, &f.accounts, &f.data()),
        Err(RuntimeError::Coordinator(
            sovereign_protocol_abi::errors::CoordinatorError::InvalidInstructionData
        ))
    ));
    completed
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .unwrap();
}

#[test]
fn v3_completed_receipt_rejects_later_drift() {
    let mut f = fixture(3);
    let completed = run(&mut f);
    for role in 0..26 {
        let original = f.accounts[role].clone();
        f.accounts[role] = copy(&original);
        corrupt_data(&f.accounts[role]);
        assert!(completed
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        assert!(completed
            .owned()
            .prepare_event_checked(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        f.accounts[role] = original;
    }

    completed
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .unwrap();
    *f.accounts[3].try_borrow_mut_data().unwrap() = Box::leak(vec![0; 910].into_boxed_slice());
    assert!(completed
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .is_err());
}

#[test]
fn v3_full_execution_checks_fresh_denial_and_reactivation_for_both_sources() {
    use sovereign_protocol_abi::creation_eligibility::CreationEligibilitySourceV1;
    for kind in [2, 3] {
        let mut f = fixture(kind);
        if kind == 3 {
            let admin = Fixture::recorded(CreationEligibilitySourceV1::Admin);
            f.accounts[18] = copy(&admin.accounts[18]);
        }
        let _ = prepare_eligibility_creation(&f.ids.coordinator, &f.ids, &f.accounts, &f.data())
            .unwrap();
        f.change::<AdminTokenDecisionV1>(18, |d| {
            d.active = false;
            d.revision = 2;
        });
        let before = snapshot(&f.accounts);
        let data = f.data();
        assert!(execute_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            &data,
            (
                || panic!("denied before rent"),
                || panic!("denied before epoch"),
                || panic!("denied before clock")
            ),
            (
                |_, _| panic!("denied before transfer"),
                |_, _, _| panic!("denied before allocation"),
                |_, _, _, _| panic!("denied before Engine"),
                |_, _, _| panic!("denied before ownership"),
                |_, _, _| panic!("denied before event"),
            ),
        )
        .is_err());
        assert_eq!(snapshot(&f.accounts), before);
        f.change::<AdminTokenDecisionV1>(18, |d| {
            d.active = true;
            d.revision = 3;
            d.approval_generation = 2;
        });
        let completed = run(&mut f);
        assert_eq!(
            completed
                .event()
                .eligibility
                .snapshot()
                .admin_decision_revision,
            3
        );
    }
}
