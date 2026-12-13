use super::*;
use crate::approval::tests::account;
use alloc::{vec, vec::Vec};
use base64::{engine::general_purpose::STANDARD, Engine};
use solana_loader_v3_interface::state::UpgradeableLoaderState;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    accounts::{ApprovedToken, VettedLauncher},
    admin_approval::{address, AdminTokenDecisionV1},
    encode_account,
    pda::CoordinatorPda,
    AccountLayout,
};

pub(crate) struct Fixture {
    pub(crate) ids: ProgramIds,
    pub(crate) accounts: Vec<AccountInfo<'static>>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let ids = ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        Self::with_verifier(
            ids,
            dumpster_adapter::FIXTURE_VERIFIER,
            dumpster_adapter::policy_hash(&dumpster_graduation::policy_hash()),
        )
    }

    pub(crate) fn with_verifier(ids: ProgramIds, verifier: Pubkey, policy_hash: [u8; 32]) -> Self {
        let sample: serde_json::Value = serde_json::from_str(include_str!(
            "../../../dumpster-graduation/tests/fixtures/graduated.json"
        ))
        .unwrap();
        let mint: Pubkey = sample["mint"].as_str().unwrap().parse().unwrap();
        let curve: Pubkey = sample["curve"].as_str().unwrap().parse().unwrap();
        let pool: Pubkey = sample["pool"].as_str().unwrap().parse().unwrap();
        let coordinator = ids.coordinator.to_bytes();
        let protocol = CoordinatorPda::ProtocolState.derive(&coordinator).unwrap();
        let launcher = dumpster_graduation::LAUNCHER.to_bytes();
        let version = dumpster_adapter::VERSION;
        let vetted = CoordinatorPda::VettedLauncher {
            launcher_program: &launcher,
        }
        .derive(&coordinator)
        .unwrap();
        let registered = CoordinatorPda::LauncherVerifier {
            launcher_program: &launcher,
            verifier_program: &verifier.to_bytes(),
            verifier_version: version,
        }
        .derive(&coordinator)
        .unwrap();
        let approved = CoordinatorPda::ApprovedToken {
            mint: &mint.to_bytes(),
        }
        .derive(&coordinator)
        .unwrap();
        let decision = address(&coordinator, &mint.to_bytes()).unwrap();
        let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
        let program_data = solana_loader_v3_interface::get_program_data_address(&verifier);
        let protocol = ProtocolState {
            account_version: 1,
            bump: protocol.bump,
            globally_paused: false,
            allowed_token_programs: 3,
            allowed_extension_count: 2,
            authority: [1; 32],
            pending_authority: [0; 32],
            treasury: [2; 32],
            authorized_trader: [3; 32],
            authority_transfer_nonce: 0,
            authority_proposed_at: 0,
            authority_expires_at: 0,
            sovereign_counter: 0,
            creation_fee_lamports: 0,
            min_base_price: 1,
            max_base_price: u64::MAX,
            max_swap_fee_bps: 2000,
            token_policy_version: 7,
            allowed_extension_ids: {
                let mut extensions = [0; 32];
                extensions[..2].copy_from_slice(&[18, 19]);
                extensions
            },
            protocol_event_sequence: 1,
        };
        let protocol_key = CoordinatorPda::ProtocolState.derive(&coordinator).unwrap();
        let mut accounts = vec![
            account(
                Pubkey::new_from_array(protocol_key.address),
                ids.coordinator,
                1,
                encode_account(&protocol).unwrap(),
                false,
            ),
            account(
                mint,
                spl_token_2022::ID,
                1,
                STANDARD
                    .decode(sample["mintData"].as_str().unwrap())
                    .unwrap(),
                false,
            ),
            account(spl_token_2022::ID, loader, 1, vec![], true),
            account(
                Pubkey::new_from_array(decision.address),
                solana_system_interface::program::ID,
                500,
                vec![],
                false,
            ),
        ];
        accounts[0].is_writable = true;
        let mut bytes = vec![0; ApprovedToken::LEN];
        bytes[..8].copy_from_slice(&sovereign_protocol_abi::discriminator(
            "account",
            ApprovedToken::NAME,
        ));
        bytes[8] = 1;
        let approval_account = account(
            Pubkey::new_from_array(approved.address),
            ids.coordinator,
            1,
            bytes,
            false,
        );
        let mut approval: ApprovedToken =
            decode_runtime_account(&approval_account, approval_account.key, &ids.coordinator)
                .unwrap();
        approval.bump = approved.bump;
        approval.active = true;
        approval.token_decimals = 6;
        approval.mint = mint.to_bytes();
        approval.token_program = spl_token_2022::ID.to_bytes();
        approval.vetted_launcher = vetted.address;
        approval.launcher_program = launcher;
        approval.launcher_verifier = registered.address;
        approval.verifier_program = verifier.to_bytes();
        approval.canonical_origin_account = curve.to_bytes();
        approval.rent_refund_recipient = [1; 32];
        approval.verifier_version = version;
        approval.approval_generation = 1;
        approval.proof_type = dumpster_adapter::PROOF_TYPE;
        approval.proof_hash = [10; 32];
        approval.verification_slot = 20;
        approval.token_policy_version = 1;
        approval_account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&approval).unwrap());
        accounts.push(approval_account);
        accounts.push(account(
            Pubkey::new_from_array(vetted.address),
            ids.coordinator,
            1,
            encode_account(&VettedLauncher {
                account_version: 1,
                bump: vetted.bump,
                active: true,
                launcher_program: launcher,
                approval_slot: 1,
                approval_timestamp: 1,
                approval_metadata_hash: [0; 32],
                rent_refund_recipient: [1; 32],
            })
            .unwrap(),
            false,
        ));
        accounts.push(account(
            Pubkey::new_from_array(registered.address),
            ids.coordinator,
            1,
            encode_account(&LauncherVerifier {
                account_version: 1,
                bump: registered.bump,
                active: true,
                supported_loader: 0,
                launcher_program: launcher,
                verifier_program: verifier.to_bytes(),
                program_data_address: program_data.to_bytes(),
                verifier_version: version,
                registration_slot: 1,
                approval_metadata_hash: policy_hash,
                rent_refund_recipient: [1; 32],
            })
            .unwrap(),
            false,
        ));
        accounts.push(account(
            curve,
            dumpster_graduation::LAUNCHER,
            1,
            STANDARD
                .decode(sample["curveData"].as_str().unwrap())
                .unwrap(),
            false,
        ));
        accounts.push(account(
            pool,
            dumpster_graduation::AMM,
            1,
            STANDARD
                .decode(sample["poolData"].as_str().unwrap())
                .unwrap(),
            false,
        ));
        accounts.push(account(
            verifier,
            loader,
            1,
            bincode::serialize(&UpgradeableLoaderState::Program {
                programdata_address: program_data,
            })
            .unwrap(),
            true,
        ));
        let mut bytes = bincode::serialize(&UpgradeableLoaderState::ProgramData {
            slot: 1,
            upgrade_authority_address: None,
        })
        .unwrap();
        bytes.resize(
            UpgradeableLoaderState::size_of_programdata_metadata() + 1,
            0,
        );
        accounts.push(account(program_data, loader, 1, bytes, false));
        Self { ids, accounts }
    }

    fn select(
        &self,
        source: CreationEligibilitySourceV1,
    ) -> Result<EligibleCreationTokenV1, RuntimeError> {
        let before: Vec<_> = self
            .accounts
            .iter()
            .map(|a| (a.lamports(), a.try_borrow_data().unwrap().to_vec()))
            .collect();
        let result = load_creation_eligibility_v1(
            &self.ids,
            &self.accounts[..source.account_count()],
            source,
        );
        let after: Vec<_> = self
            .accounts
            .iter()
            .map(|a| (a.lamports(), a.try_borrow_data().unwrap().to_vec()))
            .collect();
        assert_eq!(before, after);
        result
    }

    pub(crate) fn change<T: AccountLayout>(&self, role: usize, mutate: impl FnOnce(&mut T)) {
        let a = &self.accounts[role];
        let mut record = decode_runtime_account(a, a.key, a.owner).unwrap();
        mutate(&mut record);
        a.try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&record).unwrap());
    }

    pub(crate) fn decision(&mut self, active: bool, revision: u64, generation: u64) {
        let pda = address(
            &self.ids.coordinator.to_bytes(),
            &self.accounts[1].key.to_bytes(),
        )
        .unwrap();
        let approved = generation != 0;
        let record = AdminTokenDecisionV1 {
            account_version: 1,
            bump: pda.bump,
            active,
            token_decimals: if approved { 6 } else { 0 },
            mint: self.accounts[1].key.to_bytes(),
            token_program: self.accounts[2].key.to_bytes(),
            authority: [1; 32],
            rent_refund_recipient: [1; 32],
            revision,
            approval_generation: generation,
            approval_slot: if approved { 1 } else { 0 },
            approval_timestamp: 0,
            decision_slot: 1,
            decision_timestamp: 0,
            token_policy_version: if approved { 1 } else { 0 },
            mint_snapshot_hash: if approved { [11; 32] } else { [0; 32] },
            reason_hash: [0; 32],
        };
        self.accounts[3] = account(
            Pubkey::new_from_array(pda.address),
            self.ids.coordinator,
            500,
            encode_account(&record).unwrap(),
            false,
        );
    }
}

#[test]
fn graduated_and_admin_sources_have_distinct_evidence_and_no_placeholder_roles() {
    let mut f = Fixture::new();
    let graduated = f.select(CreationEligibilitySourceV1::Dumpster).unwrap();
    assert_eq!(graduated.snapshot.admin_decision_revision, 0);
    assert_eq!(graduated.protocol.token_policy_version, 7);
    assert_eq!(graduated.mint.base.decimals, 6);
    let CreationEvidenceV1::Dumpster(e) = &graduated.snapshot.evidence else {
        panic!("wrong source")
    };
    assert_eq!(e.migration_pool, f.accounts[8].key.to_bytes());
    assert_eq!(e.proof_hash, [10; 32]);
    assert_eq!(e.token_policy_version, 1);
    assert!(f.select(CreationEligibilitySourceV1::Admin).is_err());
    f.decision(true, 1, 1);
    assert_eq!(
        f.select(CreationEligibilitySourceV1::Dumpster)
            .unwrap()
            .snapshot
            .admin_decision_revision,
        1
    );
    f.accounts.truncate(4);
    let selected = f.select(CreationEligibilitySourceV1::Admin).unwrap();
    assert!(matches!(
        selected.snapshot.evidence,
        CreationEvidenceV1::Admin(_)
    ));
    for snapshot in [selected.snapshot, graduated.snapshot] {
        assert_eq!(
            CreationEligibilitySnapshotV1::decode(&snapshot.encode().unwrap()).unwrap(),
            snapshot
        );
    }
    assert!(load_creation_eligibility_v1(
        &f.ids,
        &f.accounts,
        CreationEligibilitySourceV1::Dumpster
    )
    .is_err());
}

#[cfg(feature = "production-eligibility")]
pub(crate) fn production_test_ids(verifier: Pubkey) -> (ProgramIds, Pubkey) {
    let mut keys = (90..=94)
        .map(|byte| Pubkey::new_from_array([byte; 32]))
        .filter(|key| *key != verifier);
    #[cfg(feature = "production-registry")]
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    #[cfg(not(feature = "production-registry"))]
    let ids = ProgramIds {
        coordinator: keys.next().unwrap(),
        engine: keys.next().unwrap(),
    };
    let other = keys
        .find(|key| *key != ids.coordinator && *key != ids.engine)
        .unwrap();
    (ids, other)
}

#[cfg(feature = "production-eligibility")]
#[test]
fn production_eligibility_binds_verifier_and_policy_without_fixture_fallback() {
    let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, other) = production_test_ids(verifier);
    let production_hash =
        dumpster_adapter::production_policy_hash(&dumpster_graduation::policy_hash());
    let fixture_hash = dumpster_adapter::policy_hash(&dumpster_graduation::policy_hash());
    let mut f = Fixture::with_verifier(ids, verifier, production_hash);
    let select = |f: &Fixture| {
        load_production_creation_eligibility_v1(
            &f.ids,
            &f.accounts,
            CreationEligibilitySourceV1::Dumpster,
        )
    };
    assert!(select(&f).is_ok());
    f.change::<LauncherVerifier>(6, |record| {
        record.approval_metadata_hash = fixture_hash;
    });
    assert_eq!(
        select(&f).unwrap_err(),
        RuntimeError::Coordinator(CoordinatorError::ProofIdentityMismatch)
    );
    let alternate = Fixture::with_verifier(ids, other, production_hash);
    assert_eq!(
        select(&alternate).unwrap_err(),
        RuntimeError::Coordinator(CoordinatorError::ProofIdentityMismatch)
    );
    f.change::<LauncherVerifier>(6, |record| {
        record.approval_metadata_hash = production_hash;
    });
    f.decision(false, 1, 0);
    assert!(select(&f).is_err());
    f.decision(true, 2, 1);
    assert!(select(&f).is_ok());
    f.accounts[10].try_borrow_mut_data().unwrap()[..45].copy_from_slice(
        &bincode::serialize(&UpgradeableLoaderState::ProgramData {
            slot: 1,
            upgrade_authority_address: Some(Pubkey::new_from_array([94; 32])),
        })
        .unwrap(),
    );
    assert!(select(&f).is_err());
}

#[cfg(feature = "production-eligibility")]
#[test]
fn production_eligibility_rejects_unconfigured_or_disposable_core_ids() {
    let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (valid, alternate) = production_test_ids(verifier);
    for ids in [
        ProgramIds {
            coordinator: Pubkey::default(),
            ..valid
        },
        ProgramIds {
            engine: Pubkey::default(),
            ..valid
        },
        ProgramIds {
            engine: valid.coordinator,
            ..valid
        },
        ProgramIds {
            coordinator: Pubkey::new_from_array([5; 32]),
            ..valid
        },
        ProgramIds {
            engine: Pubkey::new_from_array([6; 32]),
            ..valid
        },
        ProgramIds {
            coordinator: dumpster_adapter::FIXTURE_VERIFIER,
            ..valid
        },
        ProgramIds {
            engine: verifier,
            ..valid
        },
        ProgramIds {
            coordinator: verifier,
            ..valid
        },
    ] {
        assert_eq!(
            load_production_creation_eligibility_v1(&ids, &[], CreationEligibilitySourceV1::Admin,),
            Err(RuntimeError::WrongProgram)
        );
    }
    #[cfg(feature = "production-registry")]
    for ids in [
        ProgramIds {
            coordinator: alternate,
            ..valid
        },
        ProgramIds {
            engine: alternate,
            ..valid
        },
    ] {
        assert_eq!(
            load_production_creation_eligibility_v1(&ids, &[], CreationEligibilitySourceV1::Admin,),
            Err(RuntimeError::WrongProgram)
        );
    }
    #[cfg(not(feature = "production-registry"))]
    let _ = alternate;
}

#[test]
fn denial_blocks_both_sources_until_reactivation_without_graduation_fallback() {
    let mut f = Fixture::new();
    for (active, revision, generation) in [(false, 1, 0), (true, 2, 1), (false, 3, 1), (true, 4, 2)]
    {
        f.decision(active, revision, generation);
        for source in [
            CreationEligibilitySourceV1::Admin,
            CreationEligibilitySourceV1::Dumpster,
        ] {
            let result = f.select(source);
            assert_eq!(result.is_ok(), active);
            if active {
                assert_eq!(result.unwrap().snapshot.admin_decision_revision, revision);
            }
        }
    }
    f.decision(false, 5, 2);
    let denial = f.select(CreationEligibilitySourceV1::Dumpster).unwrap_err();
    f.accounts[8].try_borrow_mut_data().unwrap()[0] ^= 1;
    assert_eq!(
        f.select(CreationEligibilitySourceV1::Dumpster).unwrap_err(),
        denial
    );
}

#[test]
fn source_role_counts_privileges_aliases_and_absence_are_exact() {
    let mut f = Fixture::new();
    f.decision(true, 1, 1);
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let count = source.account_count();
        for len in 0..count {
            assert!(load_creation_eligibility_v1(&f.ids, &f.accounts[..len], source).is_err());
        }
        let mut extra = f.accounts[..count].to_vec();
        extra.push(f.accounts[0].clone());
        assert!(load_creation_eligibility_v1(&f.ids, &extra, source).is_err());
        for role in 0..count {
            for flag in 0..3 {
                let mut accounts = f.accounts[..count].to_vec();
                match flag {
                    0 => accounts[role].is_signer = !accounts[role].is_signer,
                    1 => accounts[role].is_writable = !accounts[role].is_writable,
                    _ => accounts[role].executable = !accounts[role].executable,
                }
                assert!(
                    load_creation_eligibility_v1(&f.ids, &accounts, source).is_err(),
                    "{source:?} {role} {flag}"
                );
            }
            for other in 0..count {
                if role == other {
                    continue;
                }
                let mut accounts = f.accounts[..count].to_vec();
                accounts[role].key = accounts[other].key;
                assert!(load_creation_eligibility_v1(&f.ids, &accounts, source).is_err());
            }
        }
    }
    for (owner, bytes) in [
        (f.ids.coordinator, vec![]),
        (solana_system_interface::program::ID, vec![0]),
        (Pubkey::new_from_array([99; 32]), vec![]),
    ] {
        f.accounts[3] = account(*f.accounts[3].key, owner, 1, bytes, false);
        for source in [
            CreationEligibilitySourceV1::Admin,
            CreationEligibilitySourceV1::Dumpster,
        ] {
            assert!(f.select(source).is_err());
        }
    }
}

#[test]
fn graduated_selection_rechecks_registry_policy_immutability_and_live_pool() {
    for case in 0..14 {
        let f = Fixture::new();
        match case {
            0 => f.change::<ApprovedToken>(4, |r| r.active = false),
            1 => f.change::<VettedLauncher>(5, |r| r.active = false),
            2 => f.change::<LauncherVerifier>(6, |r| r.active = false),
            3 => f.change::<LauncherVerifier>(6, |r| r.approval_metadata_hash[0] ^= 1),
            4 => f.change::<LauncherVerifier>(6, |r| r.supported_loader = 1),
            5 => f.change::<LauncherVerifier>(6, |r| r.program_data_address[0] ^= 1),
            6 => f.change::<ApprovedToken>(4, |r| r.proof_type += 1),
            7 => f.change::<ApprovedToken>(4, |r| r.canonical_origin_account[0] ^= 1),
            8 => f.change::<ApprovedToken>(4, |r| r.token_decimals += 1),
            9 => f.accounts[7].try_borrow_mut_data().unwrap()[48] = 0,
            10 => f.accounts[7].try_borrow_mut_data().unwrap()[8] = 1,
            11 => f.accounts[8].try_borrow_mut_data().unwrap()[0] ^= 1,
            12 => f.accounts[9].try_borrow_mut_data().unwrap()[4] ^= 1,
            _ => {
                let bytes = bincode::serialize(&UpgradeableLoaderState::ProgramData {
                    slot: 1,
                    upgrade_authority_address: Some(Pubkey::default()),
                })
                .unwrap();
                f.accounts[10].try_borrow_mut_data().unwrap()[..bytes.len()]
                    .copy_from_slice(&bytes);
            }
        }
        assert!(
            f.select(CreationEligibilitySourceV1::Dumpster).is_err(),
            "case {case}"
        );
    }
}

#[test]
fn both_sources_recheck_live_financial_policy_but_not_historical_metadata_hashes() {
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        for case in 0..4 {
            let mut f = Fixture::new();
            f.decision(true, 1, 1);
            match case {
                0 => f.change::<ProtocolState>(0, |p| p.globally_paused = true),
                1 => f.change::<ProtocolState>(0, |p| p.allowed_token_programs = 1),
                2 => f.change::<ProtocolState>(0, |p| {
                    p.allowed_extension_count = 0;
                    p.allowed_extension_ids.fill(0);
                }),
                _ => f.accounts[1].try_borrow_mut_data().unwrap()[44] = 20,
            }
            assert!(f.select(source).is_err());
        }
        let mut f = Fixture::new();
        f.decision(true, 1, 1);
        let before = f.select(source).unwrap();
        let mut bytes = f.accounts[1].try_borrow_mut_data().unwrap();
        let end = bytes.len() - 1;
        bytes[end] ^= 1;
        drop(bytes);
        let after = f.select(source).unwrap();
        match (before.snapshot.evidence, after.snapshot.evidence) {
            (CreationEvidenceV1::Admin(a), CreationEvidenceV1::Admin(b)) => assert_eq!(a, b),
            (CreationEvidenceV1::Dumpster(a), CreationEvidenceV1::Dumpster(b)) => {
                assert_eq!(a.proof_hash, b.proof_hash)
            }
            _ => panic!("source changed"),
        }
    }
}

#[test]
fn otherwise_valid_alternate_launcher_verifier_or_version_cannot_substitute_for_dumpster() {
    for (launcher, verifier, version) in [
        (
            Pubkey::new_from_array([80; 32]),
            dumpster_adapter::FIXTURE_VERIFIER,
            1,
        ),
        (
            dumpster_graduation::LAUNCHER,
            Pubkey::new_from_array([81; 32]),
            1,
        ),
        (
            dumpster_graduation::LAUNCHER,
            dumpster_adapter::FIXTURE_VERIFIER,
            2,
        ),
    ] {
        let mut f = Fixture::new();
        let coordinator = f.ids.coordinator.to_bytes();
        let vetted = CoordinatorPda::VettedLauncher {
            launcher_program: &launcher.to_bytes(),
        }
        .derive(&coordinator)
        .unwrap();
        let registered = CoordinatorPda::LauncherVerifier {
            launcher_program: &launcher.to_bytes(),
            verifier_program: &verifier.to_bytes(),
            verifier_version: version,
        }
        .derive(&coordinator)
        .unwrap();
        let program_data = solana_loader_v3_interface::get_program_data_address(&verifier);
        f.change::<ApprovedToken>(4, |a| {
            a.launcher_program = launcher.to_bytes();
            a.vetted_launcher = vetted.address;
            a.launcher_verifier = registered.address;
            a.verifier_program = verifier.to_bytes();
            a.verifier_version = version;
        });
        f.change::<VettedLauncher>(5, |a| {
            a.bump = vetted.bump;
            a.launcher_program = launcher.to_bytes();
        });
        f.change::<LauncherVerifier>(6, |a| {
            a.bump = registered.bump;
            a.launcher_program = launcher.to_bytes();
            a.verifier_program = verifier.to_bytes();
            a.verifier_version = version;
            a.program_data_address = program_data.to_bytes();
        });
        for (role, key) in [
            (5, Pubkey::new_from_array(vetted.address)),
            (6, Pubkey::new_from_array(registered.address)),
            (9, verifier),
            (10, program_data),
        ] {
            let old = &f.accounts[role];
            let replacement = account(
                key,
                *old.owner,
                old.lamports(),
                old.try_borrow_data().unwrap().to_vec(),
                old.executable,
            );
            f.accounts[role] = replacement;
        }
        f.accounts[9]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(
                &bincode::serialize(&UpgradeableLoaderState::Program {
                    programdata_address: program_data,
                })
                .unwrap(),
            );
        assert!(load_creation_approval(
            &f.ids.coordinator,
            f.accounts[1].key,
            f.accounts[2].key,
            CreationApprovalAccounts {
                approved_token: &f.accounts[4],
                vetted_launcher: &f.accounts[5],
                launcher_verifier: &f.accounts[6],
            }
        )
        .is_ok());
        assert_eq!(
            f.select(CreationEligibilitySourceV1::Dumpster).unwrap_err(),
            RuntimeError::Coordinator(CoordinatorError::ProofIdentityMismatch)
        );
    }
}

#[test]
fn held_data_borrows_and_wrong_fixture_ids_propagate_errors() {
    let f = Fixture::new();
    for role in [0, 1, 3, 4, 5, 6, 7, 8, 9, 10] {
        let held = f.accounts[role].try_borrow_mut_data().unwrap();
        assert_eq!(
            load_creation_eligibility_v1(
                &f.ids,
                &f.accounts,
                CreationEligibilitySourceV1::Dumpster
            ),
            Err(RuntimeError::Program(
                solana_program_error::ProgramError::AccountBorrowFailed
            )),
            "role {role}"
        );
        drop(held);
    }
    for ids in [
        ProgramIds {
            coordinator: Pubkey::new_from_array([90; 32]),
            engine: f.ids.engine,
        },
        ProgramIds {
            coordinator: f.ids.coordinator,
            engine: Pubkey::new_from_array([91; 32]),
        },
    ] {
        assert_eq!(
            load_creation_eligibility_v1(&ids, &f.accounts, CreationEligibilitySourceV1::Dumpster),
            Err(RuntimeError::WrongProgram)
        );
    }
}

#[test]
fn admin_source_supports_legacy_tokens_without_graduation_accounts() {
    let mut f = Fixture::new();
    let legacy = sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM;
    f.accounts[1] = account(
        *f.accounts[1].key,
        legacy,
        1,
        crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), None),
        false,
    );
    f.accounts[2] = account(
        legacy,
        solana_sdk_ids::bpf_loader_upgradeable::ID,
        1,
        vec![],
        true,
    );
    f.decision(true, 1, 1);
    f.change::<AdminTokenDecisionV1>(3, |r| r.token_decimals = 9);
    f.accounts.truncate(4);
    let selected = f.select(CreationEligibilitySourceV1::Admin).unwrap();
    assert_eq!(selected.snapshot.token_program, legacy.to_bytes());
    assert_eq!(selected.mint.base.decimals, 9);
}
