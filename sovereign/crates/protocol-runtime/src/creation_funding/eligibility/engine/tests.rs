use super::super::{
    allocation::tests::{allocate, fund},
    tests::{corrupt_data, fixture, maximum_metadata_fixture, try_corrupt_data},
};
use super::*;
use crate::creation::eligibility::tests::{copy, snapshot, Fixture};
use alloc::{boxed::Box, vec};

fn allocated(kind: usize) -> (Fixture, AllocatedEligibilityCreation) {
    let f = if kind == 4 {
        maximum_metadata_fixture()
    } else {
        fixture(kind)
    };
    allocate_fixture(f)
}

fn allocate_fixture(mut f: Fixture) -> (Fixture, AllocatedEligibilityCreation) {
    let stage = fund(&f)
        .allocate_coordinator_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
        )
        .unwrap();
    (f, stage)
}

fn prepared(kind: usize) -> (Fixture, PreparedEligibilityEngineCreation) {
    let (f, stage) = allocated(kind);
    let prepared = stage
        .prepare_engine_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(42))
        .unwrap();
    (f, prepared)
}

pub(crate) fn invoked(kind: usize) -> (Fixture, InvokedEligibilityEngineCreation) {
    invoked_fixture(if kind == 4 {
        maximum_metadata_fixture()
    } else {
        fixture(kind)
    })
}

pub(crate) fn invoked_fixture(f: Fixture) -> (Fixture, InvokedEligibilityEngineCreation) {
    let (mut f, allocated) = allocate_fixture(f);
    let prepared = allocated
        .prepare_engine_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(42))
        .unwrap();
    let invoked = prepared
        .invoke_engine_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds, engine| {
                native_engine(&f.ids, instruction, infos, seeds, engine)
            },
        )
        .unwrap();
    (f, invoked)
}

struct Completion {
    changes: Vec<(Pubkey, Pubkey, u64, Vec<u8>)>,
    returned: Vec<u8>,
}

impl Completion {
    fn new(stage: &PreparedEligibilityEngineCreation, accounts: &[AccountInfo<'_>]) -> Self {
        let changes = stage
            .model
            .expected
            .accounts
            .iter()
            .map(|(role, change)| {
                (
                    *accounts[*role].key,
                    change.owner,
                    change.lamports,
                    change.data.clone().unwrap_or_else(|| {
                        assert_eq!(*role, 6);
                        sovereign_protocol_abi::encode_account(stage.state().page_zero()).unwrap()
                    }),
                )
            })
            .collect();
        let addresses = stage.allocated.funded.plan().creation().addresses();
        let returned = sovereign_protocol_abi::return_data::encode_engine_return(
            &addresses.sovereign.address,
            &addresses.engine_pool.address,
            stage.expected_return(),
        )
        .unwrap();
        Self { changes, returned }
    }

    fn install(&self, infos: &mut [AccountInfo<'_>]) {
        for (key, owner, balance, data) in &self.changes {
            let account = infos.iter_mut().find(|account| account.key == key).unwrap();
            account.owner = Box::leak(Box::new(*owner));
            **account.try_borrow_mut_lamports().unwrap() = *balance;
            *account.try_borrow_mut_data().unwrap() = Box::leak(data.clone().into_boxed_slice());
        }
    }
}

pub(crate) fn native_engine(
    ids: &ProgramIds,
    instruction: &Instruction,
    infos: &mut [AccountInfo<'_>],
    seeds: &[&[&[u8]]],
    engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    native_engine_at_epoch(ids, instruction, infos, seeds, engine, 42)
}

pub(crate) fn native_engine_at_epoch(
    ids: &ProgramIds,
    instruction: &Instruction,
    infos: &mut [AccountInfo<'_>],
    seeds: &[&[&[u8]]],
    engine: &Pubkey,
    epoch: u64,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    assert_eq!(engine, &ids.engine);
    assert_eq!(instruction.program_id, ids.engine);
    assert_eq!(infos.len(), 11);
    assert_eq!(infos[10].key, engine);
    assert!(infos[10].executable);
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0][0], b"sovereign");
    assert_eq!(
        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
        *infos[0].key
    );
    let mut child = infos[..10].to_vec();
    for (index, (account, meta)) in child.iter_mut().zip(&instruction.accounts).enumerate() {
        assert_eq!(account.key, &meta.pubkey);
        assert!(!meta.is_writable || account.is_writable);
        assert!(!meta.is_signer || account.is_signer || index == 0);
        account.is_signer = meta.is_signer;
        account.is_writable = meta.is_writable;
    }
    let result = crate::engine_initialization::tests::execute_fee_policy_creation_fixture(
        ids,
        &mut child,
        &instruction.data,
        &Rent::default(),
        epoch,
        |instruction, infos, seeds| allocate(&ids.engine, instruction, infos, seeds),
    );
    result
        .installed()
        .verify_current_accounts(engine, ids, &child)
        .unwrap();
    for (parent, mut inner) in infos.iter_mut().zip(child) {
        inner.is_signer = parent.is_signer;
        inner.is_writable = parent.is_writable;
        *parent = inner;
    }
    Ok(Some((*engine, result.encoded_return().to_vec())))
}

#[test]
fn v3_engine_invokes_and_reconciles_native_initialization_for_both_sources() {
    for kind in 0..5 {
        let (mut f, stage) = prepared(kind);
        let before = snapshot(&f.accounts);
        let expected = stage.expected_return().clone();
        let plan = stage.allocated.funded.plan().creation().clone();
        let mut calls = 0;
        let invoked = stage
            .invoke_engine_with(
                &f.ids.coordinator,
                &f.ids,
                &mut f.accounts,
                |instruction, infos, seeds, engine| {
                    calls += 1;
                    native_engine(&f.ids, instruction, infos, seeds, engine)
                },
            )
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(invoked.returned(), &expected);
        assert_eq!(invoked.creation(), &plan);
        assert_eq!(invoked.rent(), &Rent::default());
        invoked
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
        assert_eq!(
            invoked.state().pool().spendable_token_reserve,
            expected.initialization.actual_inventory
        );
        for (role, (account, initial)) in f.accounts.iter().zip(&before).enumerate() {
            assert_eq!(account.lamports(), initial.0);
            if ![5, 6, 7, 8, 10].contains(&role) {
                assert_eq!(&**account.try_borrow_data().unwrap(), &initial.1);
            }
        }
        for role in [3, 4] {
            assert!(f.accounts[role]
                .try_borrow_data()
                .unwrap()
                .iter()
                .all(|byte| *byte == 0));
        }
        for role in [16, 17] {
            assert!(f.accounts[role].data_is_empty());
            assert_eq!(
                f.accounts[role].owner,
                &solana_system_interface::program::ID
            );
        }
    }
}

#[test]
fn v3_engine_financial_model_and_instruction_equal_genuine_legacy_plans() {
    use sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM;
    for (kind, program, withheld) in [
        (0, LEGACY_TOKEN_PROGRAM, None),
        (1, TOKEN_2022_PROGRAM, None),
        (2, TOKEN_2022_PROGRAM, Some(777)),
    ] {
        let (f, stage) = prepared(kind);
        let (_, legacy) = Fixture::from_legacy(program, withheld);
        let model = prepare_fee_policy_engine_model(
            &legacy,
            &stage.allocated.funded.plan().accounts()[2..6],
            (&f.accounts, [5, 6, 7, 8, 9, 10]),
            &Rent::default(),
            || Ok(42),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(model.state, stage.model.state);
        assert_eq!(model.returned, stage.model.returned);
        assert_eq!(model.expected, stage.model.expected);
        assert_eq!(
            fee_policy_creation_engine_instruction(&legacy, model.returned.transfer_fee).unwrap(),
            stage.engine_instruction().unwrap(),
        );
    }
}

#[test]
fn v3_engine_preserves_excess_prefunding_self_treasury_and_zero_funding() {
    use sovereign_protocol_abi::accounts::ProtocolState;
    for kind in 0..4 {
        for mode in ["excess", "self_treasury", "zero_funding"] {
            let mut f = fixture(kind);
            if mode == "self_treasury" {
                let creator = f.accounts[0].key.to_bytes();
                f.change::<ProtocolState>(1, |p| p.treasury = creator);
                f.accounts[2] = f.accounts[0].clone();
            } else {
                for role in TARGET_ROLES {
                    **f.accounts[role].try_borrow_mut_lamports().unwrap() = u64::MAX;
                }
            }
            if mode == "zero_funding" {
                f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = 0);
                **f.accounts[0].try_borrow_mut_lamports().unwrap() = 0;
            }
            let (mut f, allocated) = allocate_fixture(f);
            let before = snapshot(&f.accounts);
            let prepared = allocated
                .prepare_engine_with(&f.ids.coordinator, &f.ids, &f.accounts, || Ok(42))
                .unwrap();
            assert_eq!(snapshot(&f.accounts), before);
            let invoked = prepared
                .invoke_engine_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |instruction, infos, seeds, engine| {
                        native_engine(&f.ids, instruction, infos, seeds, engine)
                    },
                )
                .unwrap();
            invoked
                .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                .unwrap();
            for (account, initial) in f.accounts.iter().zip(&before) {
                assert_eq!(account.lamports(), initial.0, "{kind} {mode}");
            }
        }
    }
}

#[test]
fn v3_engine_planning_checks_epoch_errors_drift_and_borrows() {
    for fault in ["epoch", "drift", "borrow"] {
        let (f, stage) = allocated(2);
        let observed = f.accounts[18].clone();
        let mut held = None;
        let result = stage.prepare_engine_with(&f.ids.coordinator, &f.ids, &f.accounts, || {
            match fault {
                "epoch" => return Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                "drift" => corrupt_data(&observed),
                "borrow" => held = Some(observed.try_borrow_mut_data().unwrap()),
                _ => unreachable!(),
            }
            Ok(42)
        });
        assert!(result.is_err(), "{fault}");
        drop(held);
    }
    for kind in [0, 3] {
        let (f, stage) = allocated(kind);
        let _ = stage
            .prepare_engine_with(&f.ids.coordinator, &f.ids, &f.accounts, || {
                panic!("fee-free tokens do not need an epoch read")
            })
            .unwrap();
    }
}

#[test]
fn v3_engine_rejects_stale_inputs_and_context_before_invocation() {
    for role in 0..26 {
        for fault in [
            "data",
            "lamports",
            "key",
            "owner",
            "signer",
            "writable",
            "executable",
            "borrow_data",
            "borrow_lamports",
        ] {
            let (mut f, stage) = prepared(3);
            match fault {
                "data" => corrupt_data(&f.accounts[role]),
                "lamports" => **f.accounts[role].try_borrow_mut_lamports().unwrap() += 1,
                "key" => f.accounts[role].key = &LEGACY_TOKEN_PROGRAM,
                "owner" => f.accounts[role].owner = &LEGACY_TOKEN_PROGRAM,
                "signer" => f.accounts[role].is_signer = !f.accounts[role].is_signer,
                "writable" => f.accounts[role].is_writable = !f.accounts[role].is_writable,
                "executable" => f.accounts[role].executable = !f.accounts[role].executable,
                "borrow_data" | "borrow_lamports" => {}
                _ => unreachable!(),
            }
            let borrowed = f.accounts[role].clone();
            let data = (fault == "borrow_data").then(|| borrowed.try_borrow_mut_data().unwrap());
            let lamports =
                (fault == "borrow_lamports").then(|| borrowed.try_borrow_mut_lamports().unwrap());
            assert!(
                stage
                    .invoke_engine_with(
                        &f.ids.coordinator,
                        &f.ids,
                        &mut f.accounts,
                        |_, _, _, _| panic!("stale input precedes CPI"),
                    )
                    .is_err(),
                "{role} {fault}"
            );
            drop((data, lamports));
        }
    }
    for fault in ["context", "coordinator", "engine", "short", "extra"] {
        let (mut f, stage) = prepared(3);
        let mut ids = f.ids;
        match fault {
            "coordinator" => ids.coordinator = LEGACY_TOKEN_PROGRAM,
            "engine" => ids.engine = LEGACY_TOKEN_PROGRAM,
            "short" => {
                f.accounts.pop();
            }
            "extra" => f.accounts.push(copy(&f.accounts[0])),
            _ => {}
        }
        assert!(stage
            .invoke_engine_with(
                if fault == "context" {
                    &f.ids.engine
                } else {
                    &f.ids.coordinator
                },
                &ids,
                &mut f.accounts,
                |_, _, _, _| panic!("wrong context precedes CPI"),
            )
            .is_err());
    }
}

#[test]
fn v3_engine_rejects_missing_wrong_or_changed_returns_and_propagates_cpi_errors() {
    for fault in [
        "error",
        "error_after",
        "noop",
        "missing",
        "producer",
        "short",
        "long",
    ] {
        let (mut f, stage) = prepared(3);
        let mut completion = Completion::new(&stage, &f.accounts);
        let result = stage.invoke_engine_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |_, infos, _, engine| {
                if fault == "error" {
                    return Err(RuntimeError::Program(ProgramError::Custom(872)));
                }
                if fault != "noop" {
                    completion.install(infos);
                }
                match fault {
                    "error_after" => return Err(RuntimeError::Program(ProgramError::Custom(872))),
                    "missing" => return Ok(None),
                    "short" => {
                        completion.returned.pop();
                    }
                    "long" => completion.returned.push(0),
                    _ => {}
                }
                Ok(Some((
                    if fault == "producer" {
                        f.ids.coordinator
                    } else {
                        *engine
                    },
                    completion.returned,
                )))
            },
        );
        assert!(result.is_err(), "{fault}");
        if fault.starts_with("error") {
            assert!(matches!(
                result,
                Err(RuntimeError::Program(ProgramError::Custom(872)))
            ));
        }
    }
    for offset in 0..342 {
        let (mut f, stage) = prepared(3);
        let mut completion = Completion::new(&stage, &f.accounts);
        assert_eq!(completion.returned.len(), 342);
        completion.returned[offset] ^= 1;
        assert!(
            stage
                .invoke_engine_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |_, infos, _, engine| {
                        completion.install(infos);
                        Ok(Some((*engine, completion.returned)))
                    },
                )
                .is_err(),
            "return byte {offset}"
        );
    }
}

#[test]
fn v3_engine_rejects_correct_returns_with_changed_dependencies_or_borrows() {
    for kind in [0, 3, 4] {
        let count = if kind == 3 { 26 } else { 19 };
        for role in 0..count {
            for fault in ["data", "balance", "borrow_data", "borrow_balance"] {
                let (mut f, stage) = prepared(kind);
                let observed = f.accounts.clone();
                let completion = Completion::new(&stage, &f.accounts);
                let mut held_data = None;
                let mut held_balance = None;
                let result = stage.invoke_engine_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |_, infos, _, engine| {
                        completion.install(infos);
                        match fault {
                            "data" => {
                                try_corrupt_data(&observed[role]).map_err(RuntimeError::Program)?
                            }
                            "balance" => **observed[role].try_borrow_mut_lamports().unwrap() += 1,
                            "borrow_data" => {
                                held_data = Some(
                                    observed[role]
                                        .try_borrow_mut_data()
                                        .map_err(RuntimeError::Program)?,
                                )
                            }
                            "borrow_balance" => {
                                held_balance =
                                    Some(observed[role].try_borrow_mut_lamports().unwrap())
                            }
                            _ => unreachable!(),
                        }
                        Ok(Some((*engine, completion.returned)))
                    },
                );
                assert!(result.is_err(), "{kind} {role} {fault}");
                drop((held_data, held_balance));
            }
        }
    }
    for inner_role in 0..11 {
        for fault in ["key", "owner", "signer", "writable", "executable"] {
            let (mut f, stage) = prepared(3);
            let completion = Completion::new(&stage, &f.accounts);
            assert!(
                stage
                    .invoke_engine_with(
                        &f.ids.coordinator,
                        &f.ids,
                        &mut f.accounts,
                        |_, infos, _, engine| {
                            completion.install(infos);
                            match fault {
                                "key" => infos[inner_role].key = &LEGACY_TOKEN_PROGRAM,
                                "owner" => infos[inner_role].owner = &LEGACY_TOKEN_PROGRAM,
                                "signer" => {
                                    infos[inner_role].is_signer = !infos[inner_role].is_signer
                                }
                                "writable" => {
                                    infos[inner_role].is_writable = !infos[inner_role].is_writable
                                }
                                "executable" => {
                                    infos[inner_role].executable = !infos[inner_role].executable
                                }
                                _ => unreachable!(),
                            }
                            Ok(Some((*engine, completion.returned)))
                        },
                    )
                    .is_err(),
                "{inner_role} {fault}"
            );
        }
    }
}

#[test]
fn v3_engine_page_comparison_checks_every_byte_before_digest_adoption() {
    let (mut f, stage) = prepared(0);
    let completion = Completion::new(&stage, &f.accounts);
    for (key, owner, balance, bytes) in &completion.changes {
        let account = f
            .accounts
            .iter_mut()
            .find(|account| account.key == key)
            .unwrap();
        account.owner = Box::leak(Box::new(*owner));
        **account.try_borrow_mut_lamports().unwrap() = *balance;
        *account.try_borrow_mut_data().unwrap() = Box::leak(bytes.clone().into_boxed_slice());
    }
    let page = &f.accounts[6];
    let key = Pubkey::new_from_array(
        stage
            .allocated
            .funded
            .plan()
            .creation()
            .addresses()
            .page_zero
            .address,
    );
    for offset in 0..3184 {
        page.try_borrow_mut_data().unwrap()[offset] ^= 1;
        assert!(
            verify_creation_page(page, &key, &f.ids.engine, stage.state().page_zero()).is_err(),
            "page byte {offset}"
        );
        page.try_borrow_mut_data().unwrap()[offset] ^= 1;
    }
    verify_creation_page(page, &key, &f.ids.engine, stage.state().page_zero()).unwrap();
}

#[test]
fn v3_engine_invoked_receipt_rejects_later_drift_without_committing_records() {
    let (mut f, stage) = prepared(3);
    let completion = Completion::new(&stage, &f.accounts);
    let invoked = stage
        .invoke_engine_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |_, infos, _, engine| {
                completion.install(infos);
                Ok(Some((*engine, completion.returned)))
            },
        )
        .unwrap();
    for role in 0..26 {
        let original = f.accounts[role].clone();
        f.accounts[role] = copy(&original);
        corrupt_data(&f.accounts[role]);
        assert!(invoked
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        f.accounts[role] = original;
        invoked
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
    }
    *f.accounts[3].try_borrow_mut_data().unwrap() = Box::leak(vec![0; 910].into_boxed_slice());
    assert!(invoked
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .is_err());
}
