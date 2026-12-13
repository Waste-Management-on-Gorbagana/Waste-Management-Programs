use super::*;
use crate::creation::eligibility::tests::{copy, snapshot, Fixture};
use sovereign_protocol_abi::{
    accounts::ProtocolState, admin_approval::AdminTokenDecisionV1,
    creation_eligibility::CreationEligibilitySourceV1, pda::TOKEN_2022_PROGRAM,
};

const FEE: u64 = 50_000_000;

#[cfg(feature = "production-registry")]
fn production_funding_fixture(source: CreationEligibilitySourceV1) -> Fixture {
    let f = crate::creation::eligibility::tests::production_fixture(source);
    f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = FEE);
    **f.accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
    for role in TARGET_ROLES {
        **f.accounts[role].try_borrow_mut_lamports().unwrap() = 0;
    }
    f
}

#[cfg(feature = "production-registry")]
#[test]
fn production_funding_quotes_both_sources_without_mutation_or_dispatch() {
    use sovereign_protocol_abi::creation_eligibility::CreationEvidenceV1;

    let mut budgets = Vec::new();
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let f = production_funding_fixture(source);
        let before = snapshot(&f.accounts);
        let plan =
            prepare_production_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
                Ok(Rent::default())
            })
            .unwrap()
            .plan;
        assert_eq!(snapshot(&f.accounts), before);
        assert!(matches!(
            (&source, &plan.creation().token().snapshot().evidence),
            (
                CreationEligibilitySourceV1::Admin,
                CreationEvidenceV1::Admin(_)
            ) | (
                CreationEligibilitySourceV1::Dumpster,
                CreationEvidenceV1::Dumpster(_)
            )
        ));
        assert_eq!(plan.account_roles(), &TARGET_ROLES);
        assert_eq!(plan.accounts().len(), TARGET_ROLES.len());
        let total: u64 = plan.accounts().iter().map(|target| target.top_up).sum();
        assert_eq!(plan.total_rent_top_up(), total);
        assert_eq!(plan.required_creator_balance(), FEE + total);
        assert_eq!(plan.creator_balance_after(), before[0].0 - FEE - total);
        assert_eq!(plan.treasury_balance_after(), before[2].0 + FEE);
        let owners = [
            f.ids.coordinator,
            f.ids.coordinator,
            f.ids.engine,
            f.ids.engine,
            f.ids.engine,
            *f.accounts[11].key,
            f.ids.coordinator,
            f.ids.engine,
        ];
        for ((role, owner), target) in TARGET_ROLES.into_iter().zip(owners).zip(plan.accounts()) {
            assert_eq!(target.address, *f.accounts[role].key);
            assert_eq!(target.owner, owner);
            assert_eq!(target.balance_before, 0);
            assert_eq!(
                target.top_up,
                Rent::default().minimum_balance(target.data_len).max(1)
            );
            assert_eq!(target.balance_after, target.top_up);
        }
        assert_eq!(plan.transfer_instructions().len(), 9);
        assert_eq!(
            crate::dispatch::process_coordinator(
                &f.ids.coordinator,
                &f.ids,
                &f.accounts,
                &f.data(),
            ),
            Err(if cfg!(feature = "production-creation") {
                RuntimeError::Program(ProgramError::UnsupportedSysvar)
            } else {
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
            })
        );
        assert_eq!(snapshot(&f.accounts), before);
        budgets.push((total, plan.required_creator_balance()));
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = plan.required_creator_balance() - 1;
        assert!(matches!(
            prepare_production_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
                Ok(Rent::default())
            }),
            Err(RuntimeError::Program(ProgramError::InsufficientFunds))
        ));
    }
    assert_eq!(budgets[0], budgets[1]);
}

#[cfg(feature = "production-registry")]
#[test]
fn production_funding_rejects_denial_pause_wrong_ids_and_stale_accounts() {
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let mut f = production_funding_fixture(source);
        if source == CreationEligibilitySourceV1::Dumpster {
            let admin = production_funding_fixture(CreationEligibilitySourceV1::Admin);
            f.accounts[18] = copy(&admin.accounts[18]);
        }
        let quote = |ids: &ProgramIds| {
            prepare_production_with(&ids.coordinator, ids, &f.accounts, &f.data(), || {
                panic!("rejected eligibility must not read rent")
            })
        };
        let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
        let (_, alternate) = crate::creation_eligibility::tests::production_test_ids(verifier);
        let wrong = ProgramIds {
            engine: alternate,
            ..f.ids
        };
        assert!(matches!(quote(&wrong), Err(RuntimeError::WrongProgram)));
        f.change::<ProtocolState>(1, |p| p.globally_paused = true);
        assert!(matches!(
            quote(&f.ids),
            Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused))
        ));
        f.change::<ProtocolState>(1, |p| p.globally_paused = false);
        f.change::<AdminTokenDecisionV1>(18, |d| d.active = false);
        assert!(quote(&f.ids).is_err());

        let f = production_funding_fixture(source);
        assert!(matches!(
            prepare_production_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
                **f.accounts[0].try_borrow_mut_lamports().unwrap() -= 1;
                Ok(Rent::default())
            },),
            Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidAccountRelationship
            ))
        ));
    }
    let f = production_funding_fixture(CreationEligibilitySourceV1::Dumpster);
    f.change::<sovereign_protocol_abi::accounts::LauncherVerifier>(21, |record| {
        record.approval_metadata_hash =
            sovereign_protocol_abi::dumpster::policy_hash(&dumpster_graduation::policy_hash());
    });
    assert!(
        prepare_production_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
            panic!("wrong policy must be rejected before rent")
        })
        .is_err()
    );
    let f = production_funding_fixture(CreationEligibilitySourceV1::Dumpster);
    let state = solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
        slot: 1,
        upgrade_authority_address: Some(Pubkey::new_from_array([94; 32])),
    };
    f.accounts[25].try_borrow_mut_data().unwrap()[..45]
        .copy_from_slice(&bincode::serialize(&state).unwrap());
    assert!(
        prepare_production_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
            panic!("upgradeable verifier must be rejected before rent")
        })
        .is_err()
    );
}

#[test]
fn v3_snapshot_storage_reserves_the_exact_account_count() {
    for kind in [0, 3] {
        let f = fixture(kind);
        let expected = Expected::read(&f.accounts).unwrap();
        assert_eq!(expected.capacity(), f.accounts.len());
    }
}

#[test]
fn scoped_mint_and_verifier_locks_preserve_snapshot_identity_and_release() {
    for kind in [0, 3] {
        let mut f = fixture(kind);
        let expected = Expected::read(&f.accounts).unwrap();
        let mint = f.accounts[9].clone();
        let verifier = f.accounts.get(25).cloned();
        {
            let locks = EligibilityDataLocks::new(&mint, verifier.as_ref()).unwrap();
            locks.verify(&expected, &f.accounts).unwrap();
            assert!(f.accounts[9].try_borrow_mut_data().is_err());
            if let Some(verifier) = &verifier {
                assert!(verifier.try_borrow_mut_data().is_err());
            }
            f.accounts[9] = copy(&mint);
            assert!(locks.verify(&expected, &f.accounts).is_err());
            f.accounts[9] = mint.clone();
            f.accounts[9].is_writable = true;
            assert!(locks.verify(&expected, &f.accounts).is_err());
            f.accounts[9].is_writable = false;
            **mint.try_borrow_mut_lamports().unwrap() += 1;
            assert!(locks.verify(&expected, &f.accounts).is_err());
            **mint.try_borrow_mut_lamports().unwrap() -= 1;
            locks.verify(&expected, &f.accounts).unwrap();
        }
        let last = mint.data_len() - 1;
        mint.try_borrow_mut_data().unwrap()[last] ^= 1;
        assert!(Expected::verify(&expected, &f.accounts).is_err());
    }
}

pub(super) fn fixture(kind: usize) -> Fixture {
    let f = match kind {
        0 => Fixture::from_legacy(LEGACY_TOKEN_PROGRAM, None).0,
        1 => Fixture::from_legacy(TOKEN_2022_PROGRAM, None).0,
        2 => Fixture::from_legacy(TOKEN_2022_PROGRAM, Some(777)).0,
        3 => Fixture::recorded(CreationEligibilitySourceV1::Dumpster),
        _ => unreachable!(),
    };
    f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = FEE);
    **f.accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
    **f.accounts[2].try_borrow_mut_lamports().unwrap() = 10;
    for role in TARGET_ROLES {
        **f.accounts[role].try_borrow_mut_lamports().unwrap() = 0;
    }
    f
}

fn quote(f: &Fixture, rent: &Rent) -> Result<EligibilityCreationFundingPlan, RuntimeError> {
    Ok(
        prepare_with(&f.ids.coordinator, &f.ids, &f.accounts, &f.data(), || {
            Ok(rent.clone())
        })?
        .plan,
    )
}

pub(super) fn transfer(
    instruction: &Instruction,
    infos: &[AccountInfo<'_>],
) -> Result<(), ProgramError> {
    let solana_system_interface::instruction::SystemInstruction::Transfer { lamports } =
        bincode::deserialize(&instruction.data).unwrap()
    else {
        panic!("not a transfer")
    };
    assert_eq!(instruction.program_id, solana_system_interface::program::ID);
    assert_eq!(infos.len(), 3);
    assert_eq!(infos[2].key, &instruction.program_id);
    assert!(infos[2].executable);
    assert_eq!(instruction.accounts[0].pubkey, *infos[0].key);
    assert_eq!(instruction.accounts[1].pubkey, *infos[1].key);
    if infos[0].lamports() < lamports {
        return Err(ProgramError::InsufficientFunds);
    }
    if infos[0].key != infos[1].key {
        **infos[0].try_borrow_mut_lamports()? -= lamports;
        **infos[1].try_borrow_mut_lamports()? += lamports;
    }
    Ok(())
}

pub(super) fn corrupt_data(account: &AccountInfo<'_>) {
    try_corrupt_data(account).unwrap();
}

pub(super) fn try_corrupt_data(account: &AccountInfo<'_>) -> Result<(), ProgramError> {
    let mut data = account.try_borrow_mut_data()?;
    if data.is_empty() {
        *data = alloc::boxed::Box::leak(alloc::vec![1].into_boxed_slice());
    } else {
        let last = data.len() - 1;
        data[last] ^= 1;
    }
    Ok(())
}

#[test]
fn v3_funding_quotes_all_eight_exact_targets_and_prefunding_boundaries() {
    let rent = Rent::default();
    for kind in 0..4 {
        for prefund in 0..4 {
            let f = fixture(kind);
            let lengths = [
                1234,
                138,
                490,
                3184,
                123,
                match kind {
                    0 => 165,
                    2 => 182,
                    _ => 170,
                },
                205,
                147,
            ];
            let owners = [
                f.ids.coordinator,
                f.ids.coordinator,
                f.ids.engine,
                f.ids.engine,
                f.ids.engine,
                *f.accounts[11].key,
                f.ids.coordinator,
                f.ids.engine,
            ];
            for (role, length) in TARGET_ROLES.into_iter().zip(lengths) {
                let minimum = rent.minimum_balance(length).max(1);
                **f.accounts[role].try_borrow_mut_lamports().unwrap() = match prefund {
                    0 => 0,
                    1 => minimum - 1,
                    2 => minimum,
                    _ => u64::MAX,
                };
            }
            let before = snapshot(&f.accounts);
            let plan = quote(&f, &rent).unwrap();
            assert_eq!(snapshot(&f.accounts), before);
            assert_eq!(plan.account_roles(), &[3, 4, 5, 6, 7, 8, 16, 17]);
            assert_eq!(plan.accounts().len(), 8);
            let mut rent_debit = 0_u64;
            for (slot, target) in plan.accounts().iter().enumerate() {
                let role = TARGET_ROLES[slot];
                let minimum = rent.minimum_balance(lengths[slot]).max(1);
                let expected_top_up = match prefund {
                    0 => minimum,
                    1 => 1,
                    _ => 0,
                };
                assert_eq!(target.address, *f.accounts[role].key);
                assert_eq!(target.owner, owners[slot]);
                assert_eq!(target.data_len, lengths[slot]);
                assert_eq!(target.balance_before, before[role].0);
                assert_eq!(target.rent_minimum, minimum);
                assert_eq!(target.top_up, expected_top_up);
                assert_eq!(
                    target.balance_after as u128,
                    before[role].0 as u128 + expected_top_up as u128
                );
                rent_debit += expected_top_up;
            }
            assert_eq!(plan.total_rent_top_up(), rent_debit);
            assert_eq!(plan.required_creator_balance(), rent_debit + FEE);
            assert_eq!(plan.creator_balance_before(), before[0].0);
            assert_eq!(plan.treasury_balance_before(), before[2].0);
            assert_eq!(plan.creator_balance_after(), before[0].0 - rent_debit - FEE);
            assert_eq!(plan.treasury_balance_after(), before[2].0 + FEE);
            assert_eq!(
                plan.transfer_instructions().len(),
                if prefund < 2 { 9 } else { 1 }
            );
        }
    }
}

#[test]
fn v3_funding_executes_exact_transfers_without_allocating_or_changing_data() {
    for kind in 0..4 {
        let f = fixture(kind);
        let plan = quote(&f, &Rent::default()).unwrap();
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = plan.required_creator_balance();
        let plan = quote(&f, &Rent::default()).unwrap();
        let instructions = plan.transfer_instructions();
        let before = snapshot(&f.accounts);
        let mut calls = 0;
        let funded = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || Ok(Rent::default()),
            |instruction, infos| {
                assert_eq!(instruction, &instructions[calls]);
                calls += 1;
                transfer(instruction, infos)
            },
        )
        .unwrap();
        assert_eq!(calls, 9);
        assert_eq!(funded.plan(), &plan);
        assert_eq!(funded.rent(), &Rent::default());
        funded
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
        let after = snapshot(&f.accounts);
        assert_eq!(
            before.iter().map(|(n, _)| *n as u128).sum::<u128>(),
            after.iter().map(|(n, _)| *n as u128).sum::<u128>()
        );
        for role in 0..f.accounts.len() {
            assert_eq!(before[role].1, after[role].1);
        }
        assert_eq!(after[0].0, 0);
        assert_eq!(after[2].0, plan.treasury_balance_after());
        for (role, target) in TARGET_ROLES.into_iter().zip(plan.accounts()) {
            assert_eq!(
                f.accounts[role].owner,
                &solana_system_interface::program::ID
            );
            assert_eq!(after[role].0, target.balance_after);
        }
    }
}

pub(crate) fn maximum_metadata_fixture() -> Fixture {
    let f = fixture(2);
    set_maximum_metadata(&f);
    f
}

pub(super) fn set_maximum_metadata(f: &Fixture) {
    use solana_program_pack::Pack;
    use spl_token_2022::{
        extension::{metadata_pointer::MetadataPointer, ExtensionType, StateWithExtensionsMut},
        state::Mint,
    };
    use spl_token_metadata_interface::state::TokenMetadata;
    use spl_type_length_value::variable_len_pack::VariableLenPack;

    let mint = *f.accounts[9].key;
    let base = Mint::unpack(&f.accounts[9].try_borrow_data().unwrap()[..Mint::LEN]).unwrap();
    let mut metadata = TokenMetadata {
        mint,
        update_authority: Some(mint).try_into().unwrap(),
        ..Default::default()
    };
    metadata.name = "x".repeat(usize::from(u16::MAX) - metadata.get_packed_len().unwrap());
    let mut bytes = crate::mint::tests::metadata_bytes(
        mint,
        &metadata,
        MetadataPointer {
            authority: Some(mint).try_into().unwrap(),
            metadata_address: None.try_into().unwrap(),
        },
        true,
    );
    assert_eq!(bytes.len(), 65_885);
    let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut bytes).unwrap();
    state.base = base;
    state.pack_base();
    *f.accounts[9].try_borrow_mut_data().unwrap() =
        alloc::boxed::Box::leak(bytes.into_boxed_slice());
    f.change::<ProtocolState>(1, |p| {
        p.allowed_extension_count = 3;
        p.allowed_extension_ids[..3].copy_from_slice(&[
            ExtensionType::TransferFeeConfig as u16,
            ExtensionType::MetadataPointer as u16,
            ExtensionType::TokenMetadata as u16,
        ]);
    });
}

#[test]
fn v3_funding_handles_maximum_metadata_and_rejects_in_transaction_metadata_drift() {
    for drift in [false, true] {
        let f = maximum_metadata_fixture();
        let mut calls = 0;
        let result = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || Ok(Rent::default()),
            |instruction, infos| {
                transfer(instruction, infos)?;
                calls += 1;
                if drift {
                    try_corrupt_data(&f.accounts[9])?;
                }
                Ok(())
            },
        );
        if drift {
            assert!(result.is_err());
            assert_eq!(calls, 1);
        } else {
            let funded = result.unwrap();
            assert_eq!(calls, 9);
            assert_eq!(funded.plan().accounts()[5].data_len, 182);
            funded
                .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                .unwrap();
        }
    }
}

#[test]
fn v3_funding_stops_on_every_transfer_failure_or_success_shaped_corruption() {
    for kind in [0, 3] {
        for step in 0..9 {
            for fault in [
                "error",
                "error_after",
                "noop",
                "undercredit",
                "overcredit",
                "wrong_debit",
                "owner",
            ] {
                let f = fixture(kind);
                let mut calls = 0;
                let result = fund_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &f.accounts,
                    &f.data(),
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        let current = calls;
                        calls += 1;
                        if current == step && fault == "error" {
                            return Err(ProgramError::Custom(901));
                        }
                        if current == step && fault == "noop" {
                            return Ok(());
                        }
                        transfer(instruction, infos)?;
                        if current == step {
                            match fault {
                                "error_after" => return Err(ProgramError::Custom(901)),
                                "undercredit" => **infos[1].try_borrow_mut_lamports()? -= 1,
                                "overcredit" => **infos[1].try_borrow_mut_lamports()? += 1,
                                "wrong_debit" => **infos[0].try_borrow_mut_lamports()? += 1,
                                "owner" => infos[1].assign(&TOKEN_2022_PROGRAM),
                                _ => (),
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
                        Err(RuntimeError::Program(ProgramError::Custom(901)))
                    ));
                }
            }
        }
    }
}

#[test]
fn v3_funding_rechecks_every_dependency_across_each_cpi() {
    for step in 0..9 {
        let count = fixture(3).accounts.len();
        for role in 0..count {
            for data_fault in [false, true] {
                let f = fixture(3);
                let mut calls = 0;
                let result = fund_with(
                    &f.ids.coordinator,
                    &f.ids,
                    &f.accounts,
                    &f.data(),
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        transfer(instruction, infos)?;
                        let current = calls;
                        calls += 1;
                        if current == step {
                            if data_fault {
                                try_corrupt_data(&f.accounts[role])?;
                            } else {
                                **f.accounts[role].try_borrow_mut_lamports()? += 1;
                            }
                        }
                        Ok(())
                    },
                );
                assert!(result.is_err(), "{step} {role} data={data_fault}");
                assert_eq!(calls, step + 1);
            }
        }
    }
}

#[test]
fn v3_funding_rejects_sysvar_drift_borrows_denial_and_shortfall_before_cpi() {
    for role in 0..26 {
        let f = fixture(3);
        let mut calls = 0;
        let result = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || {
                corrupt_data(&f.accounts[role]);
                Ok(Rent::default())
            },
            |_, _| {
                calls += 1;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(calls, 0);
        for borrow_data in [false, true] {
            let f = fixture(3);
            let before = snapshot(&f.accounts);
            let borrowed = f.accounts[role].clone();
            let held_data = borrow_data.then(|| borrowed.try_borrow_mut_data().unwrap());
            let held_balance = (!borrow_data).then(|| borrowed.try_borrow_mut_lamports().unwrap());
            let result = fund_with(
                &f.ids.coordinator,
                &f.ids,
                &f.accounts,
                &f.data(),
                || Ok(Rent::default()),
                |_, _| panic!("borrow failure must precede CPI"),
            );
            assert!(matches!(
                result,
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            ));
            drop(held_data);
            drop(held_balance);
            assert_eq!(snapshot(&f.accounts), before);
        }
    }
    for fault in ["rent", "denial", "shortfall"] {
        let f = fixture(1);
        if fault == "denial" {
            f.change::<AdminTokenDecisionV1>(18, |d| {
                d.active = false;
                d.revision += 1;
            });
        }
        if fault == "shortfall" {
            let needed = quote(&f, &Rent::default())
                .unwrap()
                .required_creator_balance();
            **f.accounts[0].try_borrow_mut_lamports().unwrap() = needed - 1;
        }
        let before = snapshot(&f.accounts);
        let result = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || {
                if fault == "rent" {
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                } else {
                    Ok(Rent::default())
                }
            },
            |_, _| panic!("invalid funding must precede CPI"),
        );
        assert!(result.is_err());
        assert_eq!(snapshot(&f.accounts), before);
    }
}

#[test]
fn v3_funding_preserves_self_treasury_fee_headroom_and_zero_transfer_checks() {
    for fee in [0, 10, FEE, u64::MAX] {
        let mut f = fixture(1);
        f.change::<ProtocolState>(1, |p| {
            p.treasury = f.accounts[0].key.to_bytes();
            p.creation_fee_lamports = fee;
        });
        f.accounts[2] = f.accounts[0].clone();
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
        let plan = quote(&f, &Rent::default()).unwrap();
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = plan.required_creator_balance();
        let mut calls = 0;
        let funded = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || Ok(Rent::default()),
            |instruction, infos| {
                calls += 1;
                transfer(instruction, infos)
            },
        )
        .unwrap();
        assert_eq!(calls, 8 + usize::from(fee != 0));
        assert_eq!(
            f.accounts[0].lamports(),
            plan.required_creator_balance() - plan.total_rent_top_up()
        );
        funded
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
    }
    let f = fixture(3);
    f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = 0);
    for role in TARGET_ROLES {
        **f.accounts[role].try_borrow_mut_lamports().unwrap() = 1;
    }
    **f.accounts[0].try_borrow_mut_lamports().unwrap() = 0;
    let funded = fund_with(
        &f.ids.coordinator,
        &f.ids,
        &f.accounts,
        &f.data(),
        || Ok(Rent::free()),
        |_, _| panic!("fully prefunded zero-fee creation needs no transfers"),
    )
    .unwrap();
    assert_eq!(funded.plan().required_creator_balance(), 0);
    corrupt_data(&f.accounts[24]);
    assert!(funded
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
        .is_err());
}

#[test]
fn v3_funding_rejects_arithmetic_overflow_before_any_transfer() {
    for treasury_overflow in [false, true] {
        let f = fixture(1);
        **f.accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
        if treasury_overflow {
            **f.accounts[2].try_borrow_mut_lamports().unwrap() = u64::MAX;
        } else {
            f.change::<ProtocolState>(1, |p| p.creation_fee_lamports = u64::MAX);
        }
        let result = fund_with(
            &f.ids.coordinator,
            &f.ids,
            &f.accounts,
            &f.data(),
            || Ok(Rent::default()),
            |_, _| panic!("overflow must precede CPI"),
        );
        assert!(matches!(
            result,
            Err(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow
            ))
        ));
    }
}

#[test]
fn v3_funded_receipt_is_bound_to_context_flags_identities_and_all_account_bytes() {
    let mut f = fixture(3);
    let funded = fund_with(
        &f.ids.coordinator,
        &f.ids,
        &f.accounts,
        &f.data(),
        || Ok(Rent::default()),
        transfer,
    )
    .unwrap();
    assert_eq!(
        funded.verify_current_accounts(&f.ids.engine, &f.ids, &f.accounts),
        Err(RuntimeError::WrongProgram)
    );
    assert!(funded
        .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts[..25])
        .is_err());
    let mut changed_ids = f.ids;
    changed_ids.engine = TOKEN_2022_PROGRAM;
    assert_eq!(
        funded.verify_current_accounts(&f.ids.coordinator, &changed_ids, &f.accounts),
        Err(RuntimeError::WrongProgram)
    );
    for role in 0..26 {
        let original = f.accounts[role].clone();
        for fault in ["key", "owner", "signer", "writable", "executable", "data"] {
            f.accounts[role] = copy(&original);
            match fault {
                "key" => f.accounts[role].key = &LEGACY_TOKEN_PROGRAM,
                "owner" => f.accounts[role].owner = &LEGACY_TOKEN_PROGRAM,
                "signer" => f.accounts[role].is_signer = !f.accounts[role].is_signer,
                "writable" => f.accounts[role].is_writable = !f.accounts[role].is_writable,
                "executable" => f.accounts[role].executable = !f.accounts[role].executable,
                "data" => corrupt_data(&f.accounts[role]),
                _ => unreachable!(),
            }
            assert!(
                funded
                    .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
                    .is_err(),
                "{role} {fault}"
            );
        }
        f.accounts[role] = original;
        funded
            .verify_current_accounts(&f.ids.coordinator, &f.ids, &f.accounts)
            .unwrap();
    }
}
