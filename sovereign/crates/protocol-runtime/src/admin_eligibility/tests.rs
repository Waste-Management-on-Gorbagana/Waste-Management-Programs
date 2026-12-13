use super::*;
use alloc::{vec, vec::Vec};
use sovereign_protocol_abi::encode_account;

#[cfg(feature = "creation-eligibility")]
pub(crate) fn execute_validator_fixture(
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'static>],
    data: &[u8],
    clock: Clock,
) -> Result<Vec<u8>, RuntimeError> {
    let mut event_data = None;
    execute_with(
        &ids.coordinator,
        ids,
        accounts,
        data,
        || Ok((Rent::default(), clock)),
        |ix, infos, seeds| {
            if ix.program_id == ids.coordinator {
                assert!(event_data.replace(ix.data.clone()).is_none());
                assert_eq!(seeds.len(), 1);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *infos[6].key
                );
                assert_eq!(
                    ix.accounts,
                    vec![solana_instruction::AccountMeta::new_readonly(
                        *infos[6].key,
                        true
                    )]
                );
                let mut authority = infos[6].clone();
                authority.is_signer = true;
                crate::program_boundary::process_coordinator(
                    &ids.coordinator,
                    ids,
                    &[authority],
                    &ix.data,
                )
            } else {
                crate::approval::tests::apply_system(ix, infos, seeds)
            }
        },
    )?;
    Ok(event_data.expect("admin executor must emit exactly one event"))
}

#[cfg(feature = "production-admin-eligibility")]
pub(crate) fn execute_validator_production(
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'static>],
    data: &[u8],
    clock: Clock,
) -> Result<Vec<u8>, RuntimeError> {
    let mut event_data = None;
    execute_with_checked(
        &ids.coordinator,
        ids,
        accounts,
        data,
        || Ok((Rent::default(), clock)),
        |ix, infos, seeds| {
            if ix.program_id == ids.coordinator {
                assert!(event_data.replace(ix.data.clone()).is_none());
                assert_eq!(seeds.len(), 1);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *infos[6].key
                );
                assert_eq!(
                    ix.accounts,
                    vec![solana_instruction::AccountMeta::new_readonly(
                        *infos[6].key,
                        true
                    )]
                );
                let mut authority = infos[6].clone();
                authority.is_signer = true;
                crate::program_boundary::process_coordinator(
                    &ids.coordinator,
                    ids,
                    &[authority],
                    &ix.data,
                )
            } else {
                crate::approval::tests::apply_system_for(ix, infos, seeds, &ids.coordinator)
            }
        },
    )?;
    Ok(event_data.expect("admin executor must emit exactly one event"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stored {
    key: Pubkey,
    owner: Pubkey,
    data: Vec<u8>,
    lamports: u64,
    signer: bool,
    writable: bool,
    executable: bool,
}

struct Fixture {
    coordinator: Pubkey,
    accounts: Vec<Stored>,
}

impl Fixture {
    fn add_commit_accounts(&mut self) {
        if self.accounts.len() != 5 {
            return;
        }
        let event = CoordinatorPda::EventAuthority
            .derive(&self.coordinator.to_bytes())
            .unwrap();
        for (key, executable) in [
            (solana_system_interface::program::ID, true),
            (Pubkey::new_from_array(event.address), false),
            (self.coordinator, true),
        ] {
            self.accounts.push(Stored {
                key,
                owner: if executable {
                    solana_sdk_ids::bpf_loader_upgradeable::ID
                } else {
                    solana_system_interface::program::ID
                },
                data: vec![],
                lamports: 1,
                signer: false,
                writable: false,
                executable,
            });
        }
    }

    fn commit(
        &mut self,
        active: bool,
        revision: u64,
        mut after_cpi: impl FnMut(usize, &Instruction, &mut [AccountInfo<'static>]) -> ProgramResult,
    ) -> (Result<(), RuntimeError>, usize) {
        self.add_commit_accounts();
        let mut infos: Vec<_> = self
            .accounts
            .iter()
            .map(|a| {
                let mut info = crate::approval::tests::account(
                    a.key,
                    a.owner,
                    a.lamports,
                    a.data.clone(),
                    a.executable,
                );
                info.is_signer = a.signer;
                info.is_writable = a.writable;
                info
            })
            .collect();
        let ids = ProgramIds {
            coordinator: self.coordinator,
            engine: Pubkey::new_from_array([5; 32]),
        };
        let bytes = SetAdminTokenDecisionV1 {
            active,
            expected_revision: revision,
            reason_hash: [9; 32],
        }
        .encode()
        .unwrap();
        let mut calls = 0;
        let result = execute_with(
            &ids.coordinator,
            &ids,
            &mut infos,
            &bytes,
            || {
                Ok((
                    Rent::default(),
                    Clock {
                        slot: 100,
                        unix_timestamp: -12,
                        ..Default::default()
                    },
                ))
            },
            |ix, a, seeds| {
                calls += 1;
                if ix.program_id == ids.coordinator {
                    let event = AdminTokenDecisionChangedV1::decode_cpi(&ix.data).unwrap();
                    let record: AdminTokenDecisionV1 =
                        decode_runtime_account(&a[4], a[4].key, &ids.coordinator).unwrap();
                    let protocol = protocol_state(&ids.coordinator, &a[1]).unwrap();
                    assert_eq!(event.record, record);
                    assert_eq!(event.header.sequence, protocol.protocol_event_sequence);
                    let pda = CoordinatorPda::EventAuthority
                        .derive(&ids.coordinator.to_bytes())
                        .unwrap();
                    assert_eq!(
                        seeds,
                        &[&[b"__event_authority".as_slice(), &[pda.bump]][..]]
                    );
                    assert_eq!(
                        ix.accounts,
                        vec![solana_instruction::AccountMeta::new_readonly(
                            *a[6].key, true
                        )]
                    );
                    let mut signer = a[6].clone();
                    signer.is_signer = true;
                    crate::program_boundary::process_coordinator(
                        &ids.coordinator,
                        &ids,
                        &[signer],
                        &ix.data,
                    )?;
                } else {
                    crate::approval::tests::apply_system(ix, a, seeds)?;
                }
                after_cpi(calls, ix, a)
            },
        );
        // Model transaction rollback: rejected native execution never becomes persisted fixture state.
        if result.is_ok() {
            self.accounts = infos
                .iter()
                .map(|a| Stored {
                    key: *a.key,
                    owner: *a.owner,
                    data: a.try_borrow_data().unwrap().to_vec(),
                    lamports: a.lamports(),
                    signer: a.is_signer,
                    writable: a.is_writable,
                    executable: a.executable,
                })
                .collect();
        }
        (result, calls)
    }

    fn new() -> Self {
        let mut result = None;
        crate::creation_approval::tests::with_token_accounts(
            LEGACY_TOKEN_PROGRAM,
            |_, _| {},
            |a, coordinator| {
                let protocol = protocol_state(coordinator, &a[3]).unwrap();
                let decision = address(&coordinator.to_bytes(), &a[4].key.to_bytes()).unwrap();
                let wallet = Stored {
                    key: Pubkey::new_from_array(protocol.authority),
                    owner: solana_system_interface::program::ID,
                    data: vec![],
                    lamports: 10_000_000,
                    signer: true,
                    writable: true,
                    executable: false,
                };
                let mut stored = vec![wallet.clone()];
                for info in &a[3..6] {
                    stored.push(Stored {
                        key: *info.key,
                        owner: *info.owner,
                        data: info.try_borrow_data().unwrap().to_vec(),
                        lamports: info.lamports(),
                        signer: info.is_signer,
                        writable: info.is_writable,
                        executable: info.executable,
                    });
                }
                stored.push(Stored {
                    key: Pubkey::new_from_array(decision.address),
                    signer: false,
                    lamports: 123,
                    ..wallet
                });
                result = Some(Self {
                    coordinator: *coordinator,
                    accounts: stored,
                });
            },
        );
        result.unwrap()
    }
}

#[test]
fn commit_allocates_once_preserves_prefunding_and_persists_lifecycle() {
    let rent = Rent::default()
        .minimum_balance(AdminTokenDecisionV1::LEN)
        .max(1);
    for prefunded in [0, 123, rent, rent + 123] {
        let mut f = Fixture::new();
        f.accounts[4].lamports = prefunded;
        let payer = f.accounts[0].lamports;
        let (result, calls) = f.commit(true, 0, |_, _, _| Ok(()));
        result.unwrap();
        assert_eq!(calls, if prefunded < rent { 4 } else { 3 });
        assert_eq!(f.accounts[4].lamports, prefunded.max(rent));
        assert_eq!(
            f.accounts[0].lamports,
            payer - rent.saturating_sub(prefunded)
        );
        assert_eq!(f.accounts[4].owner, f.coordinator);
        assert_eq!(f.accounts[4].data.len(), AdminTokenDecisionV1::LEN);
        assert_eq!(f.eligible().unwrap().0.revision, 1);
        let snapshot = f.gate().unwrap().unwrap().mint_snapshot_hash;
        let funds = (f.accounts[0].lamports, f.accounts[4].lamports);
        let (result, calls) = f.commit(false, 1, |_, _, _| Ok(()));
        result.unwrap();
        assert_eq!(calls, 1);
        assert!(f.gate().is_err());
        let (result, calls) = f.commit(true, 2, |_, _, _| Ok(()));
        result.unwrap();
        assert_eq!(calls, 1);
        let record = f.eligible().unwrap().0;
        assert_eq!((record.revision, record.approval_generation), (3, 2));
        assert_eq!(record.mint_snapshot_hash, snapshot);
        assert_eq!((f.accounts[0].lamports, f.accounts[4].lamports), funds);
    }
}

#[test]
fn commit_initial_denial_and_unsafe_revocation_do_not_require_live_mint_policy() {
    let mut f = Fixture::new();
    f.accounts[2].owner = solana_system_interface::program::ID;
    f.accounts[2].data.clear();
    f.commit(false, 0, |_, _, _| Ok(())).0.unwrap();
    assert!(f.gate().is_err());
    assert!(f.commit(true, 1, |_, _, _| Ok(())).0.is_err());
    let mut f = Fixture::new();
    f.commit(true, 0, |_, _, _| Ok(())).0.unwrap();
    f.accounts[2].data.clear();
    f.change_protocol(|p| {
        p.globally_paused = true;
        p.allowed_token_programs = 0;
    });
    f.commit(false, 1, |_, _, _| Ok(())).0.unwrap();
    assert!(f.gate().is_err());
}

#[test]
fn every_commit_cpi_failure_and_success_shaped_corruption_rejects() {
    for stage in 1..=4 {
        for fault in 0..5 {
            let mut f = Fixture::new();
            f.add_commit_accounts();
            let before = f.accounts.clone();
            let (result, calls) = f.commit(true, 0, |call, _, a| {
                if call == stage {
                    match fault {
                        0 => return Err(solana_program_error::ProgramError::Custom(9999)),
                        1 => **a[0].try_borrow_mut_lamports()? += 1,
                        2 => a[2].try_borrow_mut_data()?[36] ^= 1,
                        3 => a[0].is_signer = false,
                        _ => {
                            let role = if stage == 1 { 1 } else { 4 };
                            a[role].try_borrow_mut_data()?[0] ^= 1;
                        }
                    }
                }
                Ok(())
            });
            assert!(result.is_err(), "stage {stage}, fault {fault}");
            assert_eq!(calls, stage);
            assert_eq!(f.accounts, before);
        }
    }
}

#[test]
fn commit_schema_and_insufficient_funds_fail_before_cpi() {
    for role in 5..8 {
        for field in 0..4 {
            let mut f = Fixture::new();
            f.add_commit_accounts();
            match field {
                0 => f.accounts[role].signer = true,
                1 => f.accounts[role].writable = true,
                2 => f.accounts[role].executable = !f.accounts[role].executable,
                _ => f.accounts[role].key = Pubkey::new_from_array([99; 32]),
            }
            let (result, calls) = f.commit(true, 0, |_, _, _| Ok(()));
            assert!(result.is_err());
            assert_eq!(calls, 0);
        }
    }
    let mut f = Fixture::new();
    f.add_commit_accounts();
    f.accounts.push(f.accounts[6].clone());
    assert_eq!(f.commit(true, 0, |_, _, _| Ok(())).1, 0);
    let mut f = Fixture::new();
    f.accounts[0].lamports = 0;
    let before = f.accounts[4].clone();
    let (result, calls) = f.commit(true, 0, |_, _, _| Ok(()));
    assert_eq!(
        result,
        Err(RuntimeError::Program(
            solana_program_error::ProgramError::InsufficientFunds
        ))
    );
    assert_eq!(calls, 0);
    assert_eq!(f.accounts[4], before);
}

#[test]
fn failed_existing_decision_event_preserves_the_prior_transaction_state() {
    for active in [false, true] {
        let mut f = Fixture::new();
        f.commit(true, 0, |_, _, _| Ok(())).0.unwrap();
        let revision = if active {
            f.commit(false, 1, |_, _, _| Ok(())).0.unwrap();
            2
        } else {
            1
        };
        let before = f.accounts.clone();
        let (result, calls) = f.commit(active, revision, |_, _, _| {
            Err(solana_program_error::ProgramError::Custom(9999))
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(f.accounts, before);
        assert_eq!(f.gate().is_ok(), !active);
    }
}

#[test]
fn commit_resnapshots_maximum_metadata_only_on_fresh_activation() {
    use spl_token_2022::extension::{metadata_pointer::MetadataPointer, ExtensionType};
    use spl_token_metadata_interface::state::TokenMetadata;
    use spl_type_length_value::variable_len_pack::VariableLenPack;

    let mut f = Fixture::new();
    let mint = f.accounts[2].key;
    let mut metadata = TokenMetadata {
        mint,
        update_authority: Some(f.accounts[0].key).try_into().unwrap(),
        ..Default::default()
    };
    metadata.name = "x".repeat(usize::from(u16::MAX) - metadata.get_packed_len().unwrap());
    f.accounts[2].data = crate::mint::tests::metadata_bytes(
        mint,
        &metadata,
        MetadataPointer {
            authority: Some(f.accounts[0].key).try_into().unwrap(),
            metadata_address: Some(Pubkey::new_from_array([15; 32])).try_into().unwrap(),
        },
        true,
    );
    assert_eq!(f.accounts[2].data.len(), 65_885);
    f.accounts[2].owner = TOKEN_2022_PROGRAM;
    f.accounts[3].key = TOKEN_2022_PROGRAM;
    f.change_protocol(|p| {
        p.allowed_extension_count = 3;
        p.allowed_extension_ids[..3].copy_from_slice(&[
            ExtensionType::TransferFeeConfig as u16,
            ExtensionType::MetadataPointer as u16,
            ExtensionType::TokenMetadata as u16,
        ]);
    });
    f.commit(true, 0, |_, _, _| Ok(())).0.unwrap();
    let hash = f.eligible().unwrap().0.mint_snapshot_hash;
    let name_offset = f.accounts[2].data.len() - usize::from(u16::MAX) + 68;
    f.accounts[2].data[name_offset] = b'y';
    assert_eq!(f.eligible().unwrap().0.mint_snapshot_hash, hash);
    f.commit(false, 1, |_, _, _| Ok(())).0.unwrap();
    f.commit(true, 2, |_, _, _| Ok(())).0.unwrap();
    let updated = f.eligible().unwrap().0;
    assert_ne!(updated.mint_snapshot_hash, hash);
    assert_eq!(updated.approval_generation, 2);
}

#[test]
fn executor_context_failure_and_wrong_ids_never_invoke_cpi() {
    let mut f = Fixture::new();
    f.add_commit_accounts();
    let data = SetAdminTokenDecisionV1 {
        active: true,
        expected_revision: 0,
        reason_hash: [0; 32],
    }
    .encode()
    .unwrap();
    f.with(|coordinator, a| {
        let ids = ProgramIds {
            coordinator: *coordinator,
            engine: Pubkey::new_from_array([5; 32]),
        };
        let result = execute_with(
            coordinator,
            &ids,
            &mut a.to_vec(),
            &data,
            || {
                Err(RuntimeError::Program(
                    solana_program_error::ProgramError::UnsupportedSysvar,
                ))
            },
            |_, _, _| panic!("no CPI on failed context"),
        );
        assert_eq!(
            result,
            Err(RuntimeError::Program(
                solana_program_error::ProgramError::UnsupportedSysvar
            ))
        );
        let wrong = ProgramIds {
            coordinator: *coordinator,
            engine: Pubkey::new_from_array([99; 32]),
        };
        assert_eq!(
            execute_with(
                coordinator,
                &wrong,
                &mut a.to_vec(),
                &data,
                || panic!("no context read on wrong identities"),
                |_, _, _| panic!("no CPI")
            ),
            Err(RuntimeError::WrongProgram)
        );
        assert_eq!(
            execute_with(
                &ids.engine,
                &ids,
                &mut a.to_vec(),
                &data,
                || panic!("no context read on wrong caller"),
                |_, _, _| panic!("no CPI")
            ),
            Err(RuntimeError::WrongProgram)
        );
    });
}

#[test]
fn authenticated_event_rejects_forged_signers_and_inconsistent_frames() {
    let mut f = Fixture::new();
    f.add_commit_accounts();
    let plan = f.plan(true, 0).unwrap();
    let original = plan.event().encode_cpi().unwrap();
    f.with(|coordinator, a| {
        let ids = ProgramIds {
            coordinator: *coordinator,
            engine: Pubkey::new_from_array([5; 32]),
        };
        assert!(process_event(coordinator, &ids, &[a[6].clone()], &original).is_err());
        let mut signer = a[6].clone();
        signer.is_signer = true;
        assert!(process_event(coordinator, &ids, &[signer.clone()], &original).is_ok());
        for case in 0..3 {
            let mut invalid = signer.clone();
            match case {
                0 => invalid.is_writable = true,
                1 => invalid.executable = true,
                _ => {
                    invalid.key = alloc::boxed::Box::leak(alloc::boxed::Box::new(Pubkey::default()))
                }
            }
            assert!(process_event(coordinator, &ids, &[invalid], &original).is_err());
        }
        for case in 0..9 {
            let mut event = plan.event().clone();
            match case {
                0 => event.header.sequence = 0,
                1 => event.header.protocol_state = [99; 32],
                2 => event.record.bump ^= 1,
                3 => event.actor = [99; 32],
                4 => event.header.slot += 1,
                5 => event.record.active = false,
                6 => event.previous_active = true,
                7 => event.record.token_program = [0; 32],
                _ => event.decision = [99; 32],
            }
            assert!(
                process_event(
                    coordinator,
                    &ids,
                    &[signer.clone()],
                    &event.encode_cpi().unwrap()
                )
                .is_err(),
                "case {case}"
            );
        }
        assert!(process_event(coordinator, &ids, &[], &original).is_err());
        let wrong = ProgramIds {
            coordinator: *coordinator,
            engine: Pubkey::new_from_array([99; 32]),
        };
        assert!(process_event(coordinator, &wrong, &[signer], &original).is_err());
    });
}

impl Fixture {
    fn with<T>(&mut self, test: impl FnOnce(&Pubkey, &[AccountInfo<'_>]) -> T) -> T {
        let before = self.accounts.clone();
        let infos: Vec<_> = self
            .accounts
            .iter_mut()
            .map(|a| {
                AccountInfo::new(
                    &a.key,
                    a.signer,
                    a.writable,
                    &mut a.lamports,
                    &mut a.data,
                    &a.owner,
                    a.executable,
                    0,
                )
            })
            .collect();
        let result = test(&self.coordinator, &infos);
        drop(infos);
        assert_eq!(self.accounts, before, "preflight must not mutate accounts");
        result
    }

    fn plan(&mut self, active: bool, revision: u64) -> Result<AdminDecisionPlan, RuntimeError> {
        let bytes = SetAdminTokenDecisionV1 {
            active,
            expected_revision: revision,
            reason_hash: [9; 32],
        }
        .encode()
        .unwrap();
        self.with(|coordinator, a| {
            prepare_with(
                coordinator,
                AdminDecisionAccounts {
                    authority: &a[0],
                    protocol: &a[1],
                    mint: &a[2],
                    token_program: &a[3],
                    decision: &a[4],
                },
                &bytes,
                || {
                    Ok(Clock {
                        slot: 100,
                        unix_timestamp: -12,
                        ..Default::default()
                    })
                },
            )
        })
    }

    fn install_plan_for_test(&mut self, plan: &AdminDecisionPlan) {
        self.accounts[4].owner = self.coordinator;
        self.accounts[4].data = encode_account(plan.record()).unwrap();
        self.accounts[1].data = encode_account(plan.protocol()).unwrap();
    }

    fn change_protocol(&mut self, change: impl FnOnce(&mut ProtocolState)) {
        let mut protocol = self.with(|coordinator, a| protocol_state(coordinator, &a[1]).unwrap());
        change(&mut protocol);
        self.accounts[1].data = encode_account(&protocol).unwrap();
    }

    fn gate(&mut self) -> Result<Option<AdminTokenDecisionV1>, RuntimeError> {
        self.with(|coordinator, a| check_creation_gate(coordinator, a[2].key, a[3].key, &a[4]))
    }

    fn eligible(&mut self) -> Result<(AdminTokenDecisionV1, ValidatedMint), RuntimeError> {
        self.with(|coordinator, a| {
            load_admin_selected_token(coordinator, &a[1], &a[2], &a[3], &a[4])
        })
    }
}

#[test]
fn decision_lifecycle_preserves_generations_revisions_and_audit_data() {
    let mut f = Fixture::new();
    assert_eq!(f.gate().unwrap(), None);
    assert!(f.eligible().is_err());
    let activate = f.plan(true, 0).unwrap();
    assert!(activate.requires_creation());
    assert_eq!(activate.record().revision, 1);
    assert_eq!(activate.record().approval_generation, 1);
    assert_ne!(activate.record().mint_snapshot_hash, [0; 32]);
    let event = activate.event().encode_cpi().unwrap();
    assert_eq!(event.len(), 386);
    assert_eq!(
        AdminTokenDecisionChangedV1::decode_cpi(&event).unwrap(),
        *activate.event()
    );
    f.install_plan_for_test(&activate);
    assert!(f.eligible().is_ok());
    assert!(f.plan(true, 1).is_err());
    assert!(f.plan(false, 0).is_err());
    let revoke = f.plan(false, 1).unwrap();
    assert!(!revoke.requires_creation());
    assert_eq!(revoke.record().revision, 2);
    assert_eq!(revoke.record().approval_generation, 1);
    assert_eq!(
        revoke.record().mint_snapshot_hash,
        activate.record().mint_snapshot_hash
    );
    f.install_plan_for_test(&revoke);
    assert_eq!(
        f.gate(),
        Err(RuntimeError::Coordinator(
            CoordinatorError::TokenApprovalInactive
        ))
    );
    assert!(f.eligible().is_err());
    assert!(f.plan(false, 2).is_err());
    assert!(f.plan(true, 1).is_err());
    f.accounts[2].data[36..44].copy_from_slice(&1000u64.to_le_bytes());
    f.change_protocol(|p| p.token_policy_version += 1);
    let reactivate = f.plan(true, 2).unwrap();
    assert_eq!(reactivate.record().revision, 3);
    assert_eq!(reactivate.record().approval_generation, 2);
    assert_ne!(
        reactivate.record().mint_snapshot_hash,
        activate.record().mint_snapshot_hash
    );
    assert_eq!(
        reactivate.record().token_policy_version,
        activate.record().token_policy_version + 1
    );
    f.install_plan_for_test(&reactivate);
    assert!(f.eligible().is_ok());
}

#[test]
fn initial_denial_blocks_fallback_without_fabricating_an_approval() {
    let mut f = Fixture::new();
    f.accounts[2].owner = solana_system_interface::program::ID;
    f.accounts[2].data.clear();
    let deny = f.plan(false, 0).unwrap();
    assert_eq!(deny.record().revision, 1);
    assert_eq!(deny.record().approval_generation, 0);
    assert_eq!(deny.record().mint_snapshot_hash, [0; 32]);
    f.install_plan_for_test(&deny);
    assert_eq!(
        f.gate(),
        Err(RuntimeError::Coordinator(
            CoordinatorError::TokenApprovalInactive
        ))
    );
    assert!(f.plan(true, 0).is_err());
    assert!(
        f.plan(true, 1).is_err(),
        "reactivation requires a fresh safe mint"
    );
}

#[test]
fn only_current_authority_can_decide_and_handover_preserves_existing_selection() {
    let mut f = Fixture::new();
    let approval = f.plan(true, 0).unwrap();
    f.install_plan_for_test(&approval);
    f.change_protocol(|p| p.pending_authority = [8; 32]);
    f.accounts[0].key = Pubkey::new_from_array([8; 32]);
    assert!(matches!(
        f.plan(false, 1),
        Err(RuntimeError::Coordinator(
            CoordinatorError::UnauthorizedAuthority
        ))
    ));
    f.change_protocol(|p| {
        p.authority = [8; 32];
        p.pending_authority = [0; 32];
    });
    assert!(f.eligible().is_ok());
    let revoke = f.plan(false, 1).unwrap();
    assert_eq!(revoke.record().authority, [8; 32]);
    assert_eq!(revoke.record().rent_refund_recipient, [1; 32]);
    f.accounts[0].key = Pubkey::new_from_array([1; 32]);
    assert!(matches!(
        f.plan(false, 1),
        Err(RuntimeError::Coordinator(
            CoordinatorError::UnauthorizedAuthority
        ))
    ));
}

#[test]
fn revocation_is_available_when_paused_or_mint_becomes_unsafe() {
    let mut f = Fixture::new();
    let approval = f.plan(true, 0).unwrap();
    f.install_plan_for_test(&approval);
    f.change_protocol(|p| {
        p.globally_paused = true;
        p.allowed_token_programs = 0;
    });
    f.accounts[2].owner = solana_system_interface::program::ID;
    f.accounts[2].data.clear();
    assert!(f.eligible().is_err());
    let revoke = f.plan(false, 1).unwrap();
    f.install_plan_for_test(&revoke);
    assert!(f.plan(true, 2).is_err());
    assert!(f.gate().is_err());
}

#[test]
fn exact_roles_canonical_accounts_and_borrow_failures_reject() {
    for role in 0..5 {
        for field in 0..5 {
            let mut f = Fixture::new();
            let a = &mut f.accounts[role];
            match field {
                0 => a.signer = !a.signer,
                1 => a.writable = !a.writable,
                2 => a.executable = !a.executable,
                3 => a.owner = Pubkey::new_from_array([99; 32]),
                _ => a.key = Pubkey::new_from_array([99; 32]),
            }
            // The loader owning the executable token program is not part of its mint-policy contract.
            if role == 3 && field == 3 {
                continue;
            }
            assert!(f.plan(true, 0).is_err(), "role {role}, field {field}");
        }
    }
    for left in 0..5 {
        for right in left + 1..5 {
            let mut f = Fixture::new();
            f.accounts[left].key = f.accounts[right].key;
            assert!(f.plan(true, 0).is_err());
        }
    }
    let mut f = Fixture::new();
    f.accounts[4].data.push(0);
    assert!(f.gate().is_err(), "nonempty system account is not absence");
    let mut f = Fixture::new();
    f.with(|coordinator, a| {
        let _borrow = a[4].try_borrow_mut_data().unwrap();
        assert!(matches!(
            check_creation_gate(coordinator, a[2].key, a[3].key, &a[4]),
            Err(RuntimeError::Program(
                solana_program_error::ProgramError::AccountBorrowFailed
            ))
        ));
    });
}

#[test]
fn overflow_and_stale_requests_never_produce_a_transition() {
    for revision in [1, 2, u64::MAX - 1, u64::MAX] {
        let mut f = Fixture::new();
        let mut record = f.plan(true, 0).unwrap().record().clone();
        record.revision = revision;
        f.accounts[4].owner = f.coordinator;
        f.accounts[4].data = encode_account(&record).unwrap();
        assert!(f.plan(false, revision - 1).is_err());
        assert_eq!(f.plan(false, revision).is_ok(), revision != u64::MAX);
    }
    let mut f = Fixture::new();
    f.change_protocol(|p| p.protocol_event_sequence = u64::MAX);
    assert!(matches!(
        f.plan(true, 0),
        Err(RuntimeError::Coordinator(
            CoordinatorError::EventSequenceOverflow
        ))
    ));
}

#[test]
fn corrupted_decisions_are_errors_never_absent_or_graduation_fallback() {
    for case in 0..8 {
        let mut f = Fixture::new();
        let plan = f.plan(true, 0).unwrap();
        f.install_plan_for_test(&plan);
        match case {
            0 => f.accounts[4].owner = Pubkey::new_from_array([99; 32]),
            1 => f.accounts[4].data[8] = 2,
            2 => f.accounts[4].data[9] ^= 0xff,
            3 => f.accounts[4].data[12..44].fill(99),
            4 => f.accounts[4].data[44..76].copy_from_slice(&TOKEN_2022_PROGRAM.to_bytes()),
            5 => f.accounts[4].data[148..156].fill(0),
            6 => f.accounts[4].data[10] = 0,
            _ => f.accounts[4].data.push(0),
        }
        assert!(f.gate().is_err(), "case {case}");
    }
}

#[test]
fn admin_decision_route_requires_fixture_or_pinned_production_ids() {
    let ids = crate::dispatch::ProgramIds {
        coordinator: Pubkey::new_from_array([6; 32]),
        engine: Pubkey::new_from_array([5; 32]),
    };
    let data = SetAdminTokenDecisionV1 {
        active: true,
        expected_revision: 0,
        reason_hash: [0; 32],
    }
    .encode()
    .unwrap();
    assert_eq!(
        crate::dispatch::process_coordinator(&ids.coordinator, &ids, &[], &data),
        Err(if cfg!(feature = "eligibility-sbf-fixture") {
            RuntimeError::Metas(sovereign_protocol_abi::account_metas::MetaError::AccountCount)
        } else if cfg!(feature = "production-admin-eligibility") {
            RuntimeError::WrongProgram
        } else {
            RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
        }),
    );
}
