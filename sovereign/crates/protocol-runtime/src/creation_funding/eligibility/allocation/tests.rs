use super::super::tests::{
    corrupt_data, fixture, maximum_metadata_fixture, transfer, try_corrupt_data,
};
use super::*;
use crate::creation::eligibility::tests::{copy, snapshot, Fixture};
use alloc::{boxed::Box, vec};
use solana_system_interface::instruction::SystemInstruction;

pub(crate) fn fund(f: &Fixture) -> FundedEligibilityCreation {
    fund_with(
        &f.ids.coordinator,
        &f.ids,
        &f.accounts,
        &f.data(),
        || Ok(Rent::default()),
        transfer,
    )
    .unwrap()
}

pub(crate) fn allocate(
    program: &Pubkey,
    instruction: &Instruction,
    infos: &mut [AccountInfo<'_>],
    seeds: &[&[&[u8]]],
) -> Result<(), ProgramError> {
    assert_eq!(instruction.program_id, solana_system_interface::program::ID);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[1].key, &instruction.program_id);
    assert!(infos[1].executable);
    assert_eq!(seeds.len(), 1);
    assert_eq!(
        Pubkey::create_program_address(seeds[0], program).unwrap(),
        *infos[0].key
    );
    assert_eq!(
        instruction.accounts,
        vec![solana_instruction::AccountMeta::new(*infos[0].key, true)]
    );
    match bincode::deserialize(&instruction.data).unwrap() {
        SystemInstruction::Allocate { space } => {
            assert!(infos[0].data_is_empty());
            assert_eq!(infos[0].owner, &solana_system_interface::program::ID);
            *infos[0].try_borrow_mut_data()? =
                Box::leak(vec![0; space as usize].into_boxed_slice());
        }
        SystemInstruction::Assign { owner } => {
            infos[0].owner = Box::leak(Box::new(owner));
        }
        _ => panic!("unexpected allocation instruction"),
    }
    Ok(())
}

#[test]
fn v3_allocation_creates_exact_zeroed_coordinator_targets_without_more_funding() {
    for kind in 0..4 {
        for prefund in [0, 1, u64::MAX] {
            let mut f = fixture(kind);
            for role in TARGET_ROLES {
                **f.accounts[role].try_borrow_mut_lamports().unwrap() = prefund;
            }
            let funded = fund(&f);
            let plan = funded.plan().clone();
            let before = snapshot(&f.accounts);
            let originals = f.accounts.clone();
            let mut calls = 0;
            let allocated = funded
                .allocate_coordinator_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |instruction, infos, seeds| {
                        let (role, length) = [(3, 1234), (4, 138)][calls / 2];
                        assert_eq!(infos[0].key, originals[role].key);
                        let expected = if calls % 2 == 0 {
                            SystemInstruction::Allocate { space: length }
                        } else {
                            SystemInstruction::Assign {
                                owner: f.ids.coordinator,
                            }
                        };
                        assert_eq!(
                            bincode::deserialize::<SystemInstruction>(&instruction.data).unwrap(),
                            expected
                        );
                        assert_eq!(
                            seeds[0][0],
                            if role == 3 {
                                &b"sovereign"[..]
                            } else {
                                &b"sovereign_name"[..]
                            }
                        );
                        calls += 1;
                        allocate(&f.ids.coordinator, instruction, infos, seeds)
                    },
                )
                .unwrap();
            assert_eq!(calls, 4);
            assert_eq!(allocated.funded().plan(), &plan);
            assert_eq!(allocated.funded().rent(), &Rent::default());
            allocated
                .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                .unwrap();
            for (role, account) in f.accounts.iter().enumerate() {
                assert_eq!(account.lamports(), before[role].0);
                assert_eq!(account.key, originals[role].key);
                assert_eq!(account.is_signer, originals[role].is_signer);
                assert_eq!(account.is_writable, originals[role].is_writable);
                if role == 3 || role == 4 {
                    assert_eq!(account.owner, &f.ids.coordinator);
                    assert_eq!(
                        &**account.try_borrow_data().unwrap(),
                        &vec![0; if role == 3 { 1234 } else { 138 }]
                    );
                } else {
                    assert_eq!(account.owner, originals[role].owner);
                    assert_eq!(&**account.try_borrow_data().unwrap(), &before[role].1);
                }
            }
            assert!(prepare_eligibility_creation(
                &f.ids.coordinator,
                &f.ids,
                &f.accounts,
                &f.data()
            )
            .is_err());
        }
    }
}

#[test]
fn v3_allocation_stops_at_each_failed_noop_or_corrupt_system_cpi() {
    for kind in [0, 3] {
        for step in 0..4 {
            for fault in [
                "error",
                "error_after",
                "noop",
                "data",
                "size",
                "lamports",
                "owner",
                "key",
                "signer",
                "writable",
                "executable",
                "system_key",
                "system_writable",
            ] {
                let mut f = fixture(kind);
                let funded = fund(&f);
                let mut calls = 0;
                let result = funded.allocate_coordinator_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &mut f.accounts,
                    |instruction, infos, seeds| {
                        let current = calls;
                        calls += 1;
                        if current == step && fault == "error" {
                            return Err(ProgramError::Custom(871));
                        }
                        if current == step && fault == "noop" {
                            return Ok(());
                        }
                        allocate(&f.ids.coordinator, instruction, infos, seeds)?;
                        if current == step {
                            match fault {
                                "error_after" => return Err(ProgramError::Custom(871)),
                                "data" => corrupt_data(&infos[0]),
                                "size" => {
                                    *infos[0].try_borrow_mut_data()? =
                                        Box::leak(vec![0; 910].into_boxed_slice())
                                }
                                "lamports" => **infos[0].try_borrow_mut_lamports()? += 1,
                                "owner" => infos[0].owner = &LEGACY_TOKEN_PROGRAM,
                                "key" => infos[0].key = &LEGACY_TOKEN_PROGRAM,
                                "signer" => infos[0].is_signer = !infos[0].is_signer,
                                "writable" => infos[0].is_writable = !infos[0].is_writable,
                                "executable" => infos[0].executable = !infos[0].executable,
                                "system_key" => infos[1].key = &LEGACY_TOKEN_PROGRAM,
                                "system_writable" => infos[1].is_writable = true,
                                _ => unreachable!(),
                            }
                        }
                        Ok(())
                    },
                );
                assert!(result.is_err(), "{kind} {step} {fault}");
                assert_eq!(calls, step + 1);
                if fault.starts_with("error") {
                    assert!(matches!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(871)))
                    ));
                }
            }
        }
    }
}

#[test]
fn v3_allocation_checks_every_dependency_after_each_cpi_including_maximum_metadata() {
    for kind in [0, 3, 4] {
        let count = if kind == 3 { 26 } else { 19 };
        for step in 0..4 {
            for role in 0..count {
                for balance in [false, true] {
                    let mut f = if kind == 4 {
                        maximum_metadata_fixture()
                    } else {
                        fixture(kind)
                    };
                    let funded = fund(&f);
                    let observed = f.accounts.clone();
                    let mut calls = 0;
                    let result = funded.allocate_coordinator_with(
                        &f.ids.coordinator,
                        &f.ids,
                        &mut f.accounts,
                        |instruction, infos, seeds| {
                            allocate(&f.ids.coordinator, instruction, infos, seeds)?;
                            let current = calls;
                            calls += 1;
                            if current == step {
                                if balance {
                                    **observed[role].try_borrow_mut_lamports()? += 1;
                                } else {
                                    try_corrupt_data(&observed[role])?;
                                }
                            }
                            Ok(())
                        },
                    );
                    assert!(result.is_err(), "{kind} {step} {role} {balance}");
                    assert_eq!(calls, step + 1);
                }
            }
        }
    }
    let mut f = maximum_metadata_fixture();
    let allocated = fund(&f)
        .allocate_coordinator_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
        )
        .unwrap();
    assert_eq!(f.accounts[9].data_len(), 65_885);
    allocated
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .unwrap();
}

#[test]
fn v3_allocation_rejects_stale_funding_and_borrows_before_any_cpi() {
    for role in 0..26 {
        for fault in [
            "key",
            "owner",
            "signer",
            "writable",
            "executable",
            "data",
            "lamports",
            "borrow_data",
            "borrow_lamports",
        ] {
            let mut f = fixture(3);
            let funded = fund(&f);
            match fault {
                "key" => f.accounts[role].key = &LEGACY_TOKEN_PROGRAM,
                "owner" => f.accounts[role].owner = &LEGACY_TOKEN_PROGRAM,
                "signer" => f.accounts[role].is_signer = !f.accounts[role].is_signer,
                "writable" => f.accounts[role].is_writable = !f.accounts[role].is_writable,
                "executable" => f.accounts[role].executable = !f.accounts[role].executable,
                "data" => corrupt_data(&f.accounts[role]),
                "lamports" => **f.accounts[role].try_borrow_mut_lamports().unwrap() += 1,
                "borrow_data" | "borrow_lamports" => {}
                _ => unreachable!(),
            }
            let borrowed = f.accounts[role].clone();
            let data = (fault == "borrow_data").then(|| borrowed.try_borrow_mut_data().unwrap());
            let lamports =
                (fault == "borrow_lamports").then(|| borrowed.try_borrow_mut_lamports().unwrap());
            let result = funded.allocate_coordinator_with(
                &f.ids.coordinator,
                &f.ids,
                &mut f.accounts,
                |_, _, _| panic!("stale or borrowed input must precede CPI"),
            );
            assert!(result.is_err(), "{role} {fault}");
            if fault.starts_with("borrow") {
                assert!(matches!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                ));
            }
            drop((data, lamports));
        }
    }
    for fault in ["context", "engine", "coordinator", "count", "extra"] {
        let mut f = fixture(3);
        let funded = fund(&f);
        let mut ids = f.ids;
        match fault {
            "engine" => ids.engine = LEGACY_TOKEN_PROGRAM,
            "coordinator" => ids.coordinator = LEGACY_TOKEN_PROGRAM,
            "count" => {
                f.accounts.pop();
            }
            "extra" => f.accounts.push(copy(&f.accounts[0])),
            _ => {}
        }
        assert!(funded
            .allocate_coordinator_with(
                if fault == "context" {
                    &f.ids.engine
                } else {
                    &f.ids.coordinator
                },
                &ids,
                &mut f.accounts,
                |_, _, _| panic!("context must precede CPI"),
            )
            .is_err());
    }
}

#[test]
fn v3_allocated_receipt_rejects_later_layout_or_dependency_changes() {
    let mut f = fixture(3);
    let allocated = fund(&f)
        .allocate_coordinator_with(
            &f.ids.coordinator,
            &f.ids,
            &mut f.accounts,
            |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
        )
        .unwrap();
    for role in 0..26 {
        let original = f.accounts[role].clone();
        f.accounts[role] = copy(&original);
        corrupt_data(&f.accounts[role]);
        assert!(allocated
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        f.accounts[role] = original;
        allocated
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
    }
    *f.accounts[3].try_borrow_mut_data().unwrap() = Box::leak(vec![0; 910].into_boxed_slice());
    assert!(allocated
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .is_err());
}

#[test]
fn v3_funded_allocated_targets_feed_the_native_fee_policy_engine_pipeline() {
    use sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction;
    for kind in 0..5 {
        let mut f = if kind == 4 {
            maximum_metadata_fixture()
        } else {
            fixture(kind)
        };
        let allocated = fund(&f)
            .allocate_coordinator_with(
                &f.ids.coordinator,
                &f.ids,
                &mut f.accounts,
                |instruction, infos, seeds| allocate(&f.ids.coordinator, instruction, infos, seeds),
            )
            .unwrap();
        let creation = allocated.funded().plan().creation();
        let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
            &f.accounts[9],
            f.accounts[9].key,
            f.accounts[11].key,
            || Ok(42),
        )
        .unwrap();
        let amounts = fee
            .for_gross(creation.terms().requested_inventory())
            .unwrap();
        let instruction = creation.initialize_pool_instruction_with_data(
            EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
                sovereign_id: creation.terms().sovereign_id(),
                base_price: creation.terms().base_price(),
                requested_inventory: creation.terms().requested_inventory(),
                min_initial_inventory_received: creation.terms().min_initial_inventory_received(),
                transfer_fee_quote: fee.quote(),
            }
            .encode()
            .unwrap(),
        );
        let roles = [3, 5, 0, 9, 10, 8, 7, 6, 11, 13];
        let mut inner = roles.map(|role| f.accounts[role].clone());
        for (index, (account, meta)) in inner.iter_mut().zip(&instruction.accounts).enumerate() {
            assert_eq!(account.key, &meta.pubkey);
            assert!(!meta.is_writable || account.is_writable);
            assert!(!meta.is_signer || account.is_signer || index == 0);
            account.is_signer = meta.is_signer;
            account.is_writable = meta.is_writable;
        }
        let before = snapshot(&inner);
        let mut calls = 0;
        let receipt = crate::engine_initialization::tests::execute_fee_policy_creation_fixture(
            &f.ids,
            &mut inner,
            &instruction.data,
            allocated.funded().rent(),
            42,
            |instruction, infos, seeds| {
                calls += 1;
                allocate(&f.ids.engine, instruction, infos, seeds)
            },
        );
        assert_eq!(calls, 8);
        receipt
            .installed()
            .verify_current_accounts(&f.ids.engine, &f.ids, &inner)
            .unwrap();
        assert_eq!(
            receipt.returned().initialization.actual_inventory,
            amounts.net
        );
        assert_eq!(
            receipt.returned().initialization.source_debit,
            amounts.gross
        );
        assert_eq!(
            receipt.returned().initialization.creation_transfer_fee,
            amounts.withheld
        );
        let state = creation
            .plan_initial_fee_policy_engine_state(amounts.net)
            .unwrap();
        for (role, expected) in [
            (
                1,
                sovereign_protocol_abi::encode_account(state.pool()).unwrap(),
            ),
            (
                6,
                sovereign_protocol_abi::encode_account(state.gor_vault()).unwrap(),
            ),
            (
                7,
                sovereign_protocol_abi::encode_account(state.page_zero()).unwrap(),
            ),
        ] {
            assert_eq!(inner[role].owner, &f.ids.engine);
            assert_eq!(&**inner[role].try_borrow_data().unwrap(), &expected);
        }
        assert_eq!(snapshot(&inner[..1]), before[..1]);
        assert_eq!(inner[5].owner, f.accounts[11].key);
        for (account, initial) in inner.iter().zip(&before) {
            assert_eq!(account.lamports(), initial.0);
        }
        assert!(allocated
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .is_err());
        for role in [16, 17] {
            assert_eq!(
                f.accounts[role].owner,
                &solana_system_interface::program::ID
            );
            assert!(f.accounts[role].data_is_empty());
        }
    }
}
