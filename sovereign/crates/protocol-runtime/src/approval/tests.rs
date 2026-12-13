use super::*;
use alloc::{boxed::Box, collections::BTreeMap};
use sovereign_approval_fixture::{LAUNCHER, VERIFIER, VERSION};
use sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM;
use sovereign_protocol_abi::return_data::{
    decode_verifier_return, ExpectedVerifier, RuntimeReturn,
};

#[cfg(any(
    all(feature = "creation-eligibility", feature = "approval-sbf-fixture"),
    feature = "production-registry"
))]
pub(crate) mod dumpster;

#[cfg(feature = "production-registry")]
pub(crate) mod production_registry;

pub(crate) fn account(
    key: Pubkey,
    owner: Pubkey,
    lamports: u64,
    data: Vec<u8>,
    executable: bool,
) -> AccountInfo<'static> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        false,
        false,
        Box::leak(Box::new(lamports)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        executable,
        0,
    )
}

#[cfg(feature = "production-registry")]
#[test]
fn production_registry_requires_pinned_identity_policy_and_launcher() {
    use crate::creation_eligibility::tests::{production_test_ids, Fixture as EligibilityFixture};
    use sovereign_protocol_abi::dumpster;

    let verifier_id = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, alternate) = production_test_ids(verifier_id);
    let hash = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
    let f = EligibilityFixture::with_verifier(ids, verifier_id, hash);
    let mut launcher_accounts = vec![f.accounts[0].clone(); 8];
    launcher_accounts[3] = account(
        dumpster_graduation::LAUNCHER,
        solana_sdk_ids::bpf_loader_upgradeable::ID,
        1,
        vec![],
        true,
    );
    let launcher = CoordinatorInstruction::SetVettedLauncher {
        active: true,
        approval_metadata_hash: [0; 32],
    };
    assert!(validate_production_registry(&ids, &launcher_accounts, &launcher).is_ok());
    launcher_accounts[3] = account(alternate, ids.coordinator, 1, vec![], true);
    assert_eq!(
        validate_production_registry(&ids, &launcher_accounts, &launcher),
        Err(RuntimeError::Coordinator(
            CoordinatorError::ProofIdentityMismatch
        ))
    );

    let mut registration_accounts = vec![f.accounts[0].clone(); 11];
    registration_accounts[3] = f.accounts[5].clone();
    registration_accounts[4] = f.accounts[9].clone();
    let registration = |version, active, metadata| CoordinatorInstruction::SetLauncherVerifier {
        verifier_version: version,
        active,
        approval_metadata_hash: metadata,
    };
    assert!(validate_production_registry(
        &ids,
        &registration_accounts,
        &registration(dumpster::VERSION, true, hash)
    )
    .is_ok());
    for instruction in [
        registration(dumpster::VERSION + 1, true, hash),
        registration(
            dumpster::VERSION,
            true,
            dumpster::policy_hash(&dumpster_graduation::policy_hash()),
        ),
    ] {
        assert_eq!(
            validate_production_registry(&ids, &registration_accounts, &instruction),
            Err(RuntimeError::Coordinator(
                CoordinatorError::ProofIdentityMismatch
            ))
        );
    }
    registration_accounts[4] = account(alternate, ids.coordinator, 1, vec![], true);
    assert!(validate_production_registry(
        &ids,
        &registration_accounts,
        &registration(dumpster::VERSION, true, hash)
    )
    .is_err());

    let mut approval_accounts = vec![f.accounts[0].clone(); 11];
    approval_accounts[4] = f.accounts[5].clone();
    approval_accounts[5] = f.accounts[6].clone();
    approval_accounts[6] = f.accounts[9].clone();
    let approval = |activate| CoordinatorInstruction::SetApprovedToken {
        activate,
        expected_generation: 0,
    };
    assert!(validate_production_registry(&ids, &approval_accounts, &approval(true)).is_ok());
    f.change::<LauncherVerifier>(6, |record| {
        record.approval_metadata_hash = dumpster::policy_hash(&dumpster_graduation::policy_hash())
    });
    assert!(validate_production_registry(&ids, &approval_accounts, &approval(true)).is_err());
    assert!(validate_production_registry(&ids, &approval_accounts, &approval(false)).is_ok());
}

#[cfg(feature = "production-registry")]
#[test]
fn production_registry_dispatch_is_opt_in_and_creation_is_separately_gated() {
    let verifier_id = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, _) = crate::creation_eligibility::tests::production_test_ids(verifier_id);
    for instruction in [
        CoordinatorInstruction::SetVettedLauncher {
            active: true,
            approval_metadata_hash: [0; 32],
        },
        CoordinatorInstruction::SetLauncherVerifier {
            verifier_version: 1,
            active: true,
            approval_metadata_hash: [0; 32],
        },
        CoordinatorInstruction::SetApprovedToken {
            activate: true,
            expected_generation: 0,
        },
    ] {
        assert_eq!(
            crate::dispatch::process_coordinator(
                &ids.coordinator,
                &ids,
                &[],
                &instruction.encode().unwrap(),
            ),
            Err(RuntimeError::Metas(
                sovereign_protocol_abi::account_metas::MetaError::AccountCount
            ))
        );
    }
    assert_eq!(
        crate::dispatch::process_coordinator(
            &ids.coordinator,
            &ids,
            &[],
            &sovereign_protocol_abi::discriminator("global", "create_sovereign_eligibility_v1"),
        ),
        Err(if cfg!(feature = "production-creation") {
            RuntimeError::Metas(sovereign_protocol_abi::account_metas::MetaError::AccountCount)
        } else {
            RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
        })
    );
}

#[cfg(feature = "production-registry")]
#[test]
fn production_registry_commits_authorized_immutable_verifier_and_proof() {
    use crate::creation_eligibility::tests::{production_test_ids, Fixture as EligibilityFixture};
    use core::cell::Cell;
    use sovereign_protocol_abi::{dumpster, return_data::VerifierProof};

    fn execute(
        ids: &ProgramIds,
        instruction: &CoordinatorInstruction,
        mut accounts: Vec<AccountInfo<'static>>,
        proof: &VerifierProof,
        proof_calls: &Cell<usize>,
    ) -> Result<Vec<AccountInfo<'static>>, RuntimeError> {
        let schema = instruction.account_schema();
        for (index, account) in accounts.iter_mut().enumerate() {
            account.is_signer = schema
                .declared
                .get(index)
                .is_some_and(|entry| entry.privileges.signer);
            account.is_writable = schema
                .declared
                .get(index)
                .is_some_and(|entry| entry.privileges.writable);
        }
        validate_production_registry(ids, &accounts, instruction)?;
        process_with(
            &ids.coordinator,
            ids,
            &mut accounts,
            &instruction.encode().unwrap(),
            || {
                Ok((
                    Rent::default(),
                    Clock {
                        slot: 777,
                        ..Clock::default()
                    },
                ))
            },
            |ix, infos, seeds| {
                if ix.program_id == ids.coordinator {
                    let mut signer = infos
                        .iter()
                        .find(|account| account.key == &ix.accounts[0].pubkey)
                        .unwrap()
                        .clone();
                    signer.is_signer = true;
                    return crate::dispatch::process_coordinator(
                        &ids.coordinator,
                        ids,
                        &[signer],
                        &ix.data,
                    )
                    .map_err(|_| ProgramError::InvalidInstructionData);
                }
                apply_system_for(ix, infos, seeds, &ids.coordinator)
            },
            |ix, _, identity| {
                proof_calls.set(proof_calls.get() + 1);
                assert_eq!(ix.program_id.to_bytes(), proof.verifier_program);
                assert_eq!(identity.verifier_program, proof.verifier_program);
                assert_eq!(
                    VerifierInstruction::decode(&ix.data).unwrap(),
                    VerifierInstruction::VerifyToken {
                        launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
                        verifier_version: dumpster::VERSION,
                        approval_metadata_hash: dumpster::production_policy_hash(
                            &dumpster_graduation::policy_hash()
                        ),
                    }
                );
                Ok(proof.clone())
            },
        )?;
        Ok(accounts)
    }

    let verifier_id = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, _) = production_test_ids(verifier_id);
    let hash = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
    let f = EligibilityFixture::with_verifier(ids, verifier_id, hash);
    let system = solana_system_interface::program::ID;
    let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
    let payer = account(
        Pubkey::new_from_array([3; 32]),
        system,
        10_000_000_000,
        vec![],
        false,
    );
    let authority = account(Pubkey::new_from_array([1; 32]), system, 1, vec![], false);
    let system_program = account(system, solana_sdk_ids::native_loader::ID, 1, vec![], true);
    let loader_program = account(loader, solana_sdk_ids::native_loader::ID, 1, vec![], true);
    let coordinator = account(ids.coordinator, loader, 1, vec![], true);
    let event = account(
        Pubkey::new_from_array(
            CoordinatorPda::EventAuthority
                .derive(&ids.coordinator.to_bytes())
                .unwrap()
                .address,
        ),
        system,
        0,
        vec![],
        false,
    );
    let launcher_program = account(dumpster_graduation::LAUNCHER, loader, 1, vec![], true);
    let absent = |role: usize| account(*f.accounts[role].key, system, 0, vec![], false);
    let proof = VerifierProof {
        verified: true,
        mint: f.accounts[1].key.to_bytes(),
        launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
        verifier_program: verifier_id.to_bytes(),
        verifier_version: dumpster::VERSION,
        proof_type: dumpster::PROOF_TYPE,
        canonical_origin_account: f.accounts[7].key.to_bytes(),
        proof_hash: [10; 32],
        verification_slot: 777,
    };
    let calls = Cell::new(0);
    let launcher_instruction = CoordinatorInstruction::SetVettedLauncher {
        active: true,
        approval_metadata_hash: dumpster_graduation::policy_hash(),
    };
    let launcher_accounts = vec![
        payer.clone(),
        authority.clone(),
        f.accounts[0].clone(),
        launcher_program,
        absent(5),
        system_program.clone(),
        event.clone(),
        coordinator.clone(),
    ];
    let mut unauthorized = launcher_accounts.clone();
    unauthorized[1] = account(Pubkey::new_from_array([4; 32]), system, 1, vec![], false);
    assert_eq!(
        execute(&ids, &launcher_instruction, unauthorized, &proof, &calls).unwrap_err(),
        RuntimeError::Coordinator(CoordinatorError::UnauthorizedAuthority)
    );
    let launcher = execute(
        &ids,
        &launcher_instruction,
        launcher_accounts,
        &proof,
        &calls,
    )
    .unwrap();
    let verifier_instruction = CoordinatorInstruction::SetLauncherVerifier {
        verifier_version: dumpster::VERSION,
        active: true,
        approval_metadata_hash: hash,
    };
    let verifier_accounts = vec![
        launcher[0].clone(),
        authority,
        launcher[2].clone(),
        launcher[4].clone(),
        f.accounts[9].clone(),
        f.accounts[10].clone(),
        loader_program,
        absent(6),
        system_program.clone(),
        event.clone(),
        coordinator.clone(),
    ];
    let mut upgradeable = verifier_accounts.clone();
    let mut program_data = f.accounts[10].try_borrow_data().unwrap().to_vec();
    let state = bincode::serialize(
        &solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
            slot: 1,
            upgrade_authority_address: Some(Pubkey::new_from_array([4; 32])),
        },
    )
    .unwrap();
    program_data[..state.len()].copy_from_slice(&state);
    upgradeable[5] = account(*f.accounts[10].key, loader, 1, program_data, false);
    assert_eq!(
        execute(&ids, &verifier_instruction, upgradeable, &proof, &calls).unwrap_err(),
        RuntimeError::Coordinator(CoordinatorError::VerifierNotImmutable)
    );
    let registered = execute(
        &ids,
        &verifier_instruction,
        verifier_accounts,
        &proof,
        &calls,
    )
    .unwrap();
    let approval_instruction = CoordinatorInstruction::SetApprovedToken {
        activate: true,
        expected_generation: 0,
    };
    let approval_accounts = vec![
        registered[0].clone(),
        registered[2].clone(),
        f.accounts[1].clone(),
        f.accounts[2].clone(),
        registered[3].clone(),
        registered[7].clone(),
        f.accounts[9].clone(),
        absent(4),
        system_program,
        event,
        coordinator,
        f.accounts[7].clone(),
        f.accounts[8].clone(),
    ];
    let approved = execute(
        &ids,
        &approval_instruction,
        approval_accounts,
        &proof,
        &calls,
    )
    .unwrap();
    assert_eq!(calls.get(), 1);
    let record: ApprovedToken =
        crate::decode_runtime_account(&approved[7], approved[7].key, &ids.coordinator).unwrap();
    assert_eq!(record.verifier_program, verifier_id.to_bytes());
    assert_eq!(record.proof_hash, proof.proof_hash);
    assert_eq!(record.approval_generation, 1);
}

#[cfg(feature = "production-registry")]
pub(crate) fn production_registry_accounts(
    creator: Pubkey,
    authority: Pubkey,
) -> Vec<AccountInfo<'static>> {
    extern crate std;

    use crate::creation_eligibility::tests::{production_test_ids, Fixture as EligibilityFixture};
    use sovereign_protocol_abi::dumpster;

    assert_ne!(creator, authority);
    let verifier_id = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, _) = production_test_ids(verifier_id);
    let policy = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
    let f = EligibilityFixture::with_verifier(ids, verifier_id, policy);
    f.change::<ProtocolState>(0, |state| state.authority = authority.to_bytes());
    let system = solana_system_interface::program::ID;
    let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let mut accounts = vec![
        account(creator, system, 1_000_000_000, vec![], false),
        account(
            authority,
            system,
            Rent::default().minimum_balance(0),
            vec![],
            false,
        ),
        f.accounts[0].clone(),
        account(dumpster_graduation::LAUNCHER, loader, 1, vec![], true),
        f.accounts[5].clone(),
        f.accounts[9].clone(),
        f.accounts[10].clone(),
        account(loader, solana_sdk_ids::native_loader::ID, 1, vec![], true),
        f.accounts[6].clone(),
        f.accounts[1].clone(),
        f.accounts[2].clone(),
        f.accounts[4].clone(),
        f.accounts[7].clone(),
        f.accounts[8].clone(),
        account(system, solana_sdk_ids::native_loader::ID, 1, vec![], true),
        account(
            Pubkey::new_from_array(event.address),
            system,
            0,
            vec![],
            false,
        ),
        account(ids.coordinator, loader, 1, vec![], true),
        account(ids.engine, loader, 1, vec![], true),
    ];
    for role in [4, 8, 11] {
        accounts[role] = account(*accounts[role].key, system, 0, vec![], false);
    }
    for role in [2, 9, 12, 13] {
        **accounts[role].try_borrow_mut_lamports().unwrap() =
            Rent::default().minimum_balance(accounts[role].data_len());
    }
    accounts
}

#[cfg(feature = "production-registry")]
pub(crate) fn production_registry_fixture(creator: Pubkey, authority: Pubkey) -> serde_json::Value {
    extern crate std;

    use alloc::string::ToString;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use sovereign_protocol_abi::dumpster;

    let accounts = production_registry_accounts(creator, authority);
    let policy = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
    let launcher = CoordinatorInstruction::SetVettedLauncher {
        active: true,
        approval_metadata_hash: dumpster_graduation::policy_hash(),
    };
    let verifier = CoordinatorInstruction::SetLauncherVerifier {
        verifier_version: dumpster::VERSION,
        active: true,
        approval_metadata_hash: policy,
    };
    let approval = |activate, expected_generation| CoordinatorInstruction::SetApprovedToken {
        activate,
        expected_generation,
    };
    let cases = [
        (
            "launcher-unauthorized",
            launcher.clone(),
            false,
            Some(CoordinatorError::UnauthorizedAuthority),
        ),
        (
            "launcher-wrong-program",
            launcher.clone(),
            false,
            Some(CoordinatorError::ProofIdentityMismatch),
        ),
        ("launcher-rollback", launcher.clone(), true, None),
        ("launcher-commit", launcher, false, None),
        (
            "verifier-wrong-policy",
            CoordinatorInstruction::SetLauncherVerifier {
                verifier_version: dumpster::VERSION,
                active: true,
                approval_metadata_hash: dumpster::policy_hash(&dumpster_graduation::policy_hash()),
            },
            false,
            Some(CoordinatorError::ProofIdentityMismatch),
        ),
        (
            "verifier-wrong-program",
            verifier.clone(),
            false,
            Some(CoordinatorError::ProofIdentityMismatch),
        ),
        ("verifier-rollback", verifier.clone(), true, None),
        ("verifier-commit", verifier, false, None),
        ("approval-rollback", approval(true, 0), true, None),
        ("approval-commit", approval(true, 0), false, None),
        ("approval-deactivate", approval(false, 1), false, None),
        (
            "approval-stale-generation",
            approval(true, 0),
            false,
            Some(CoordinatorError::ApprovalGenerationMismatch),
        ),
        ("approval-reactivate", approval(true, 1), false, None),
        (
            "approval-replay",
            approval(true, 2),
            false,
            Some(CoordinatorError::FreshProofRequired),
        ),
    ];
    let cases: Vec<_> = cases
        .into_iter()
        .map(|(name, instruction, rollback, error)| {
            let (kind, roles, verify) = match instruction {
                CoordinatorInstruction::SetVettedLauncher { .. } => {
                    let authority = if name == "launcher-unauthorized" {
                        0
                    } else {
                        1
                    };
                    let launcher = if name == "launcher-wrong-program" {
                        17
                    } else {
                        3
                    };
                    (
                        "launcher",
                        vec![0, authority, 2, launcher, 4, 14, 15, 16],
                        false,
                    )
                }
                CoordinatorInstruction::SetLauncherVerifier { .. } => {
                    let verifier = if name == "verifier-wrong-program" {
                        17
                    } else {
                        5
                    };
                    (
                        "verifier",
                        vec![0, 1, 2, 4, verifier, 6, 7, 8, 14, 15, 16],
                        false,
                    )
                }
                CoordinatorInstruction::SetApprovedToken { activate, .. } => {
                    let actor = if matches!(name, "approval-rollback" | "approval-commit") {
                        0
                    } else {
                        1
                    };
                    let mut roles = vec![actor, 2, 9, 10, 4, 8, 5, 11, 14, 15, 16];
                    if activate {
                        roles.extend([12, 13]);
                    }
                    ("approval", roles, activate && error.is_none())
                }
                _ => unreachable!(),
            };
            let schema = instruction.account_schema();
            let metas: Vec<_> = roles.iter().enumerate().map(|(index, role)| json!({
            "pubkey": accounts[*role].key.to_string(),
            "isSigner": schema.declared.get(index).is_some_and(|entry| entry.privileges.signer),
            "isWritable": schema.declared.get(index).is_some_and(|entry| entry.privileges.writable),
        })).collect();
            json!({"name":name, "kind":kind, "roles":roles, "metas":metas,
            "data":STANDARD.encode(instruction.encode().unwrap()), "rollback":rollback,
            "errorCode":error.map(CoordinatorError::code), "verify":verify})
        })
        .collect();
    let genesis = [0, 1, 2, 9, 12, 13].map(|role| {
        let a = &accounts[role];
        json!({"pubkey":a.key.to_string(), "account":{"owner":a.owner.to_string(),
            "lamports":a.lamports(), "executable":a.executable,
            "data":STANDARD.encode(&*a.try_borrow_data().unwrap())}})
    });
    json!({"scope":"dumpster-coordinator-registration-approval",
        "creator":creator.to_string(), "authority":authority.to_string(),
        "keys":accounts.iter().map(|a| a.key.to_string()).collect::<Vec<_>>(),
        "metas":accounts.iter().map(|a| json!({"pubkey":a.key.to_string()})).collect::<Vec<_>>(),
        "genesis":genesis, "cases":cases})
}

#[cfg(feature = "production-registry")]
#[test]
#[ignore = "exports disposable production-registry validator fixtures"]
fn export_validator_production_registry_fixture() {
    extern crate std;

    let creator: Pubkey = std::env::var("SOVEREIGN_TEST_CREATOR")
        .unwrap()
        .parse()
        .unwrap();
    let authority: Pubkey = std::env::var("SOVEREIGN_TEST_AUTHORITY")
        .unwrap()
        .parse()
        .unwrap();
    let fixture = production_registry_fixture(creator, authority);
    let dir = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let path = std::path::Path::new(&dir).join("creation-fixture.json");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    serde_json::to_writer_pretty(file, &fixture).unwrap();
}

#[cfg(feature = "production-registry")]
#[test]
#[ignore = "independently checks production verifier returns and recorded approval snapshots"]
fn verify_validator_production_registry_proofs() {
    extern crate std;

    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::Value;
    use sovereign_protocol_abi::{
        dumpster,
        return_data::{
            encode_verifier_return, VerifierProof, RETURN_ABI_VERSION, VERIFIER_RETURN_MAGIC,
        },
    };

    let dir = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let dir = std::path::Path::new(&dir);
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(dir.join("creation-fixture.json")).unwrap()).unwrap();
    let keys: Vec<Pubkey> = fixture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap().parse().unwrap())
        .collect();
    let verifier_id = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    assert_eq!(keys[5], verifier_id);
    assert_eq!(keys[16], ids.coordinator);
    assert_eq!(keys[17], ids.engine);
    for (name, generation) in [
        ("approval-rollback", None),
        ("approval-commit", Some(1)),
        ("approval-reactivate", Some(2)),
    ] {
        let receipt: Value = serde_json::from_slice(
            &std::fs::read(
                dir.join("runtime-smoke")
                    .join(alloc::format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        let before = receipt["before"].as_array().unwrap();
        let info = |role: usize| {
            let state = &before[role];
            account(
                keys[role],
                state["owner"].as_str().unwrap().parse().unwrap(),
                state["lamports"].as_u64().unwrap(),
                STANDARD.decode(state["data"].as_str().unwrap()).unwrap(),
                state["executable"].as_bool().unwrap(),
            )
        };
        let graduation = dumpster_graduation::verify(&info(9), &info(12), &info(13)).unwrap();
        let policy = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
        let proof_hash = solana_sha256_hasher::hashv(&[
            &VERIFIER_RETURN_MAGIC,
            &[RETURN_ABI_VERSION],
            verifier_id.as_ref(),
            &dumpster::VERSION.to_le_bytes(),
            &dumpster::PROOF_TYPE.to_le_bytes(),
            &policy,
            &graduation.evidence_hash(),
        ])
        .to_bytes();
        let proof = VerifierProof {
            verified: true,
            mint: keys[9].to_bytes(),
            launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
            verifier_program: verifier_id.to_bytes(),
            verifier_version: dumpster::VERSION,
            proof_type: dumpster::PROOF_TYPE,
            canonical_origin_account: keys[12].to_bytes(),
            proof_hash,
            verification_slot: receipt["slot"].as_u64().unwrap(),
        };
        assert_eq!(
            STANDARD
                .decode(receipt["verifierReturn"].as_str().unwrap())
                .unwrap(),
            encode_verifier_return(&proof).unwrap(),
            "{name}"
        );
        if let Some(generation) = generation {
            let state = &receipt["after"][11];
            let approved = account(
                keys[11],
                state["owner"].as_str().unwrap().parse().unwrap(),
                state["lamports"].as_u64().unwrap(),
                STANDARD.decode(state["data"].as_str().unwrap()).unwrap(),
                state["executable"].as_bool().unwrap(),
            );
            let record: ApprovedToken =
                crate::decode_runtime_account(&approved, &keys[11], &ids.coordinator).unwrap();
            assert!(record.active);
            assert_eq!(record.approval_generation, generation);
            assert_eq!(record.verifier_program, proof.verifier_program);
            assert_eq!(
                record.canonical_origin_account,
                proof.canonical_origin_account
            );
            assert_eq!(record.proof_hash, proof.proof_hash);
            assert_eq!(record.verification_slot, proof.verification_slot);
        }
    }
}

struct Fixture {
    ids: ProgramIds,
    accounts: BTreeMap<Pubkey, AccountInfo<'static>>,
    actor: Pubkey,
    authority: Pubkey,
    protocol: Pubkey,
    launcher: Pubkey,
    verifier: Pubkey,
    token: Pubkey,
    mint: Pubkey,
    origin: Pubkey,
    slot: u64,
}

impl Fixture {
    fn new() -> Self {
        let ids = ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        let actor = Pubkey::new_from_array([2; 32]);
        let authority = Pubkey::new_from_array([1; 32]);
        let mint = Pubkey::new_from_array([7; 32]);
        let coordinator = ids.coordinator.to_bytes();
        let protocol = CoordinatorPda::ProtocolState.derive(&coordinator).unwrap();
        let launcher = CoordinatorPda::VettedLauncher {
            launcher_program: &LAUNCHER.to_bytes(),
        }
        .derive(&coordinator)
        .unwrap();
        let verifier = CoordinatorPda::LauncherVerifier {
            launcher_program: &LAUNCHER.to_bytes(),
            verifier_program: &VERIFIER.to_bytes(),
            verifier_version: VERSION,
        }
        .derive(&coordinator)
        .unwrap();
        let token = CoordinatorPda::ApprovedToken {
            mint: &mint.to_bytes(),
        }
        .derive(&coordinator)
        .unwrap();
        let system = solana_system_interface::program::ID;
        let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
        let mut accounts = BTreeMap::new();
        for key in [actor, authority] {
            accounts.insert(key, account(key, system, 10_000_000_000, vec![], false));
        }
        for key in [
            system,
            loader,
            ids.coordinator,
            LAUNCHER,
            LEGACY_TOKEN_PROGRAM,
        ] {
            accounts.insert(key, account(key, loader, 1, vec![], true));
        }
        let program_data = solana_loader_v3_interface::get_program_data_address(&VERIFIER);
        accounts.insert(
            VERIFIER,
            account(
                VERIFIER,
                loader,
                1,
                bincode::serialize(
                    &solana_loader_v3_interface::state::UpgradeableLoaderState::Program {
                        programdata_address: program_data,
                    },
                )
                .unwrap(),
                true,
            ),
        );
        let mut bytes = bincode::serialize(
            &solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
                slot: 0,
                upgrade_authority_address: None,
            },
        )
        .unwrap();
        bytes.resize(46, 0);
        accounts.insert(program_data, account(program_data, loader, 1, bytes, false));
        let state = ProtocolState {
            account_version: 1,
            bump: protocol.bump,
            globally_paused: false,
            allowed_token_programs: 3,
            allowed_extension_count: 0,
            authority: authority.to_bytes(),
            pending_authority: [0; 32],
            treasury: [3; 32],
            authorized_trader: [4; 32],
            authority_transfer_nonce: 0,
            authority_proposed_at: 0,
            authority_expires_at: 0,
            sovereign_counter: 0,
            creation_fee_lamports: 0,
            min_base_price: 1,
            max_base_price: u64::MAX,
            max_swap_fee_bps: 2000,
            token_policy_version: 1,
            allowed_extension_ids: [0; 32],
            protocol_event_sequence: 1,
        };
        let protocol = Pubkey::new_from_array(protocol.address);
        accounts.insert(
            protocol,
            account(
                protocol,
                ids.coordinator,
                10_000_000,
                encode_account(&state).unwrap(),
                false,
            ),
        );
        let launcher = Pubkey::new_from_array(launcher.address);
        let verifier = Pubkey::new_from_array(verifier.address);
        let token = Pubkey::new_from_array(token.address);
        let event = Pubkey::new_from_array(
            CoordinatorPda::EventAuthority
                .derive(&coordinator)
                .unwrap()
                .address,
        );
        for key in [launcher, verifier, token, event] {
            accounts.insert(key, account(key, system, 0, vec![], false));
        }
        accounts.insert(
            mint,
            account(
                mint,
                LEGACY_TOKEN_PROGRAM,
                1,
                crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), None),
                false,
            ),
        );
        let origin = Pubkey::find_program_address(&[b"origin", mint.as_ref()], &LAUNCHER).0;
        let mut origin_data = sovereign_approval_fixture::ORIGIN_TAG.to_vec();
        origin_data.extend_from_slice(mint.as_ref());
        origin_data.push(1);
        accounts.insert(origin, account(origin, LAUNCHER, 1, origin_data, false));
        Self {
            ids,
            accounts,
            actor,
            authority,
            protocol,
            launcher,
            verifier,
            token,
            mint,
            origin,
            slot: 777,
        }
    }

    fn read<T: AccountLayout>(&self, key: Pubkey) -> T {
        crate::decode_runtime_account(&self.accounts[&key], &key, &self.ids.coordinator).unwrap()
    }

    fn write<T: AccountLayout>(&mut self, key: Pubkey, value: &T) {
        let old = &self.accounts[&key];
        self.accounts.insert(
            key,
            account(
                key,
                *old.owner,
                old.lamports(),
                encode_account(value).unwrap(),
                false,
            ),
        );
    }

    fn instruction_accounts(
        &self,
        instruction: &CoordinatorInstruction,
    ) -> Vec<AccountInfo<'static>> {
        let system = solana_system_interface::program::ID;
        let event = Pubkey::new_from_array(
            CoordinatorPda::EventAuthority
                .derive(&self.ids.coordinator.to_bytes())
                .unwrap()
                .address,
        );
        let keys = match instruction {
            CoordinatorInstruction::SetVettedLauncher { .. } => vec![
                self.actor,
                self.authority,
                self.protocol,
                LAUNCHER,
                self.launcher,
                system,
                event,
                self.ids.coordinator,
            ],
            CoordinatorInstruction::SetLauncherVerifier { .. } => vec![
                self.actor,
                self.authority,
                self.protocol,
                self.launcher,
                VERIFIER,
                solana_loader_v3_interface::get_program_data_address(&VERIFIER),
                solana_sdk_ids::bpf_loader_upgradeable::ID,
                self.verifier,
                system,
                event,
                self.ids.coordinator,
            ],
            CoordinatorInstruction::SetApprovedToken { activate, .. } => {
                let mut keys = vec![
                    self.actor,
                    self.protocol,
                    self.mint,
                    LEGACY_TOKEN_PROGRAM,
                    self.launcher,
                    self.verifier,
                    VERIFIER,
                    self.token,
                    system,
                    event,
                    self.ids.coordinator,
                ];
                if *activate {
                    keys.push(self.origin);
                }
                keys
            }
            _ => panic!("not a registry instruction"),
        };
        let schema = instruction.account_schema();
        keys.iter()
            .enumerate()
            .map(|(i, key)| {
                let mut info = self.accounts[key].clone();
                info.is_signer = schema
                    .declared
                    .get(i)
                    .is_some_and(|spec| spec.privileges.signer);
                info.is_writable = schema
                    .declared
                    .get(i)
                    .is_some_and(|spec| spec.privileges.writable);
                for (other, other_key) in keys.iter().enumerate() {
                    if key == other_key {
                        info.is_signer |= schema
                            .declared
                            .get(other)
                            .is_some_and(|spec| spec.privileges.signer);
                        info.is_writable |= schema
                            .declared
                            .get(other)
                            .is_some_and(|spec| spec.privileges.writable);
                    }
                }
                info
            })
            .collect()
    }

    fn call(&mut self, instruction: CoordinatorInstruction) -> Result<Vec<Vec<u8>>, RuntimeError> {
        self.call_with(instruction, |_| {}, None)
    }

    fn call_with(
        &mut self,
        instruction: CoordinatorInstruction,
        mutate: impl FnOnce(&mut Vec<AccountInfo<'static>>),
        fail: Option<usize>,
    ) -> Result<Vec<Vec<u8>>, RuntimeError> {
        let mut infos = self.instruction_accounts(&instruction);
        mutate(&mut infos);
        let mut events = vec![];
        let mut calls = 0;
        let mut backend = VerifierBackend {
            slot: self.slot,
            returned: None,
            behavior: None,
        };
        let result = process_with(
            &self.ids.coordinator,
            &self.ids,
            &mut infos,
            &instruction.encode().unwrap(),
            || {
                Ok((
                    Rent::default(),
                    Clock {
                        slot: self.slot,
                        unix_timestamp: -12,
                        ..Default::default()
                    },
                ))
            },
            |ix, infos, seeds| {
                calls += 1;
                if fail == Some(calls) {
                    return Err(ProgramError::Custom(9999));
                }
                if ix.program_id == self.ids.coordinator {
                    let event_pda = CoordinatorPda::EventAuthority
                        .derive(&self.ids.coordinator.to_bytes())
                        .unwrap();
                    assert_eq!(
                        seeds,
                        &[&[b"__event_authority".as_slice(), &[event_pda.bump]][..]]
                    );
                    assert_eq!(ix.accounts.len(), 1);
                    let mut event = infos
                        .iter()
                        .find(|a| a.key == &ix.accounts[0].pubkey)
                        .unwrap()
                        .clone();
                    event.is_signer = true;
                    process_event(&self.ids.coordinator, &self.ids, &[event], &ix.data).unwrap();
                    events.push(ix.data.clone());
                    return Ok(());
                }
                apply_system(ix, infos, seeds)
            },
            |ix, infos, identity| {
                crate::cpi::invoke_verifier_with(&mut backend, ix, infos, identity)
            },
        );
        if result.is_ok() {
            for info in infos {
                self.accounts.insert(*info.key, info);
            }
        }
        result.map(|()| events)
    }

    fn registries(&mut self) {
        self.call(launcher_instruction(true)).unwrap();
        self.call(verifier_instruction(true)).unwrap();
    }

    fn approval(&self) -> Result<ApprovedToken, RuntimeError> {
        crate::creation_approval::load_creation_approval(
            &self.ids.coordinator,
            &self.mint,
            &LEGACY_TOKEN_PROGRAM,
            crate::creation_approval::CreationApprovalAccounts {
                approved_token: &self.accounts[&self.token],
                vetted_launcher: &self.accounts[&self.launcher],
                launcher_verifier: &self.accounts[&self.verifier],
            },
        )
    }
}

pub(crate) fn apply_system(
    ix: &Instruction,
    infos: &mut [AccountInfo<'static>],
    seeds: &[&[&[u8]]],
) -> ProgramResult {
    apply_system_for(ix, infos, seeds, &Pubkey::new_from_array([6; 32]))
}

pub(crate) fn apply_system_for(
    ix: &Instruction,
    infos: &mut [AccountInfo<'static>],
    seeds: &[&[&[u8]]],
    coordinator: &Pubkey,
) -> ProgramResult {
    use solana_system_interface::instruction::SystemInstruction;
    assert_eq!(ix.program_id, solana_system_interface::program::ID);
    let index = |key: &Pubkey| infos.iter().position(|account| account.key == key).unwrap();
    match bincode::deserialize(&ix.data).unwrap() {
        SystemInstruction::Transfer { lamports } => {
            assert!(seeds.is_empty());
            let from = index(&ix.accounts[0].pubkey);
            let to = index(&ix.accounts[1].pubkey);
            **infos[from].try_borrow_mut_lamports()? -= lamports;
            **infos[to].try_borrow_mut_lamports()? += lamports;
        }
        SystemInstruction::Allocate { space } => {
            let role = index(&ix.accounts[0].pubkey);
            assert_eq!(
                Pubkey::create_program_address(seeds[0], coordinator).unwrap(),
                *infos[role].key
            );
            let mut replacement = account(
                *infos[role].key,
                *infos[role].owner,
                infos[role].lamports(),
                vec![0; space as usize],
                false,
            );
            replacement.is_writable = true;
            infos[role] = replacement;
        }
        SystemInstruction::Assign { owner } => {
            let role = index(&ix.accounts[0].pubkey);
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &owner).unwrap(),
                *infos[role].key
            );
            let mut replacement = account(
                *infos[role].key,
                owner,
                infos[role].lamports(),
                infos[role].try_borrow_data()?.to_vec(),
                false,
            );
            replacement.is_writable = true;
            infos[role] = replacement;
        }
        other => panic!("unexpected system CPI {other:?}"),
    }
    Ok(())
}

struct VerifierBackend {
    slot: u64,
    returned: Option<(Pubkey, Vec<u8>)>,
    behavior: Option<&'static str>,
}

impl crate::cpi::CpiBackend for VerifierBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(self.slot)
    }
    fn set_return_data(&mut self, data: &[u8]) {
        self.returned = Some((Pubkey::new_from_array([6; 32]), data.to_vec()));
    }
    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
    fn invoke_signed(
        &mut self,
        ix: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> ProgramResult {
        assert!(seeds.is_empty());
        assert_eq!(ix.program_id, VERIFIER);
        let children: Vec<_> = ix
            .accounts
            .iter()
            .map(|meta| {
                assert!(!meta.is_signer && !meta.is_writable);
                let mut info = infos
                    .iter()
                    .find(|info| *info.key == meta.pubkey)
                    .unwrap()
                    .clone();
                info.is_signer = meta.is_signer;
                info.is_writable = meta.is_writable;
                info
            })
            .collect();
        let mut data =
            sovereign_approval_fixture::verify(&ix.program_id, &children, &ix.data, self.slot)?;
        let mut program = VERIFIER;
        match self.behavior {
            Some("missing") => {
                self.returned = None;
                return Ok(());
            }
            Some("sentinel") => return Ok(()),
            Some("program") => program = LAUNCHER,
            Some("negative") => data[9] = 0,
            Some("mint") => data[10] ^= 1,
            Some("version") => data[106] ^= 1,
            Some("stale") => data[176..184].copy_from_slice(&(self.slot - 1).to_le_bytes()),
            Some("trailing") => data.push(0),
            Some("fail") => return Err(ProgramError::Custom(9901)),
            None => {}
            other => panic!("{other:?}"),
        }
        self.returned = Some((program, data));
        Ok(())
    }
}

fn launcher_instruction(active: bool) -> CoordinatorInstruction {
    CoordinatorInstruction::SetVettedLauncher {
        active,
        approval_metadata_hash: [33; 32],
    }
}
fn verifier_instruction(active: bool) -> CoordinatorInstruction {
    CoordinatorInstruction::SetLauncherVerifier {
        verifier_version: VERSION,
        active,
        approval_metadata_hash: sovereign_approval_fixture::policy_hash(),
    }
}
fn token_instruction(activate: bool, expected_generation: u64) -> CoordinatorInstruction {
    CoordinatorInstruction::SetApprovedToken {
        activate,
        expected_generation,
    }
}

#[test]
fn mutable_metadata_approval_and_later_creation_use_current_policy() {
    use spl_token_2022::extension::{metadata_pointer::MetadataPointer, ExtensionType};
    use spl_token_metadata_interface::state::TokenMetadata;
    use spl_type_length_value::variable_len_pack::VariableLenPack;

    let mut fixture = Fixture::new();
    fixture.registries();
    let mut protocol: ProtocolState = fixture.read(fixture.protocol);
    protocol.allowed_extension_count = 2;
    protocol.allowed_extension_ids[..2].copy_from_slice(&[
        ExtensionType::MetadataPointer as u16,
        ExtensionType::TokenMetadata as u16,
    ]);
    fixture.write(fixture.protocol, &protocol);
    let pointer = MetadataPointer {
        authority: if cfg!(feature = "metadata-independent") {
            Some(fixture.authority)
        } else {
            None
        }
        .try_into()
        .unwrap(),
        metadata_address: Some(fixture.mint).try_into().unwrap(),
    };
    let metadata = TokenMetadata {
        mint: fixture.mint,
        update_authority: Some(fixture.authority).try_into().unwrap(),
        name: "Initial display name".into(),
        symbol: "TEST".into(),
        uri: "https://example.invalid/token".into(),
        ..Default::default()
    };
    let mint_data = crate::mint::tests::metadata_bytes(fixture.mint, &metadata, pointer, false);
    fixture.accounts.insert(
        fixture.mint,
        account(
            fixture.mint,
            TOKEN_2022_PROGRAM,
            10_000_000,
            mint_data,
            false,
        ),
    );
    let token_program = account(
        TOKEN_2022_PROGRAM,
        solana_sdk_ids::bpf_loader_upgradeable::ID,
        1,
        vec![],
        true,
    );
    let result = fixture.call_with(
        token_instruction(true, 0),
        |infos| infos[3] = token_program.clone(),
        None,
    );
    if !cfg!(feature = "mutable-display-metadata") {
        assert_eq!(result, Err(RuntimeError::MintPolicy));
        return;
    }
    result.unwrap();
    let approved: ApprovedToken = fixture.read(fixture.token);
    assert_eq!(approved.approval_generation, 1);
    let initial_hash = approved.extension_snapshot_hash;
    let mut changed = TokenMetadata {
        name: "Updated display name".into(),
        symbol: "NEW".into(),
        uri: "https://example.invalid/updated".into(),
        ..metadata
    };
    let mut changed_pointer = pointer;
    if cfg!(feature = "metadata-independent") {
        let extra = usize::from(u16::MAX) - changed.get_packed_len().unwrap();
        changed.name.push_str(&"x".repeat(extra));
        changed_pointer.metadata_address =
            Some(Pubkey::new_from_array([15; 32])).try_into().unwrap();
    }
    let changed_data =
        crate::mint::tests::metadata_bytes(fixture.mint, &changed, changed_pointer, false);
    assert_ne!(
        solana_sha256_hasher::hash(&changed_data[166..]).to_bytes(),
        initial_hash
    );
    let changed_mint = account(
        fixture.mint,
        TOKEN_2022_PROGRAM,
        10_000_000,
        changed_data,
        false,
    );
    let current = crate::creation_approval::load_creation_token(
        &fixture.ids.coordinator,
        crate::creation_approval::CreationTokenAccounts {
            protocol_state: &fixture.accounts[&fixture.protocol],
            mint: &changed_mint,
            token_program: &token_program,
            approval: crate::creation_approval::CreationApprovalAccounts {
                approved_token: &fixture.accounts[&fixture.token],
                vetted_launcher: &fixture.accounts[&fixture.launcher],
                launcher_verifier: &fixture.accounts[&fixture.verifier],
            },
        },
    )
    .unwrap();
    assert_eq!(current.approval().extension_snapshot_hash, initial_hash);
    assert_eq!(current.approval().approval_generation, 1);
}

#[test]
fn registries_fund_canonical_accounts_and_emit_exact_events() {
    let mut f = Fixture::new();
    let payer = f.accounts[&f.actor].lamports();
    let launcher_event = f.call(launcher_instruction(true)).unwrap();
    let event = VettedLauncherChanged::decode_cpi(&launcher_event[0]).unwrap();
    assert_eq!(launcher_event[0].len(), 203);
    assert_eq!(
        (
            event.previous_active,
            event.new_active,
            event.header.sequence
        ),
        (false, true, 2)
    );
    assert_eq!(
        f.accounts[&f.launcher].lamports(),
        Rent::default().minimum_balance(VettedLauncher::LEN)
    );
    let verifier_event = f.call(verifier_instruction(true)).unwrap();
    assert_eq!(verifier_event[0].len(), 312);
    let event = LauncherVerifierChanged::decode_cpi(&verifier_event[0]).unwrap();
    assert_eq!(
        (
            event.previous_active,
            event.new_active,
            event.header.sequence
        ),
        (false, true, 3)
    );
    assert_eq!(
        event.approval_metadata_hash,
        sovereign_approval_fixture::policy_hash()
    );
    assert_eq!(
        payer - f.accounts[&f.actor].lamports(),
        Rent::default().minimum_balance(VettedLauncher::LEN)
            + Rent::default().minimum_balance(LauncherVerifier::LEN)
    );
}

#[test]
fn permissionless_approval_revocation_and_fresh_authority_reactivation() {
    let mut f = Fixture::new();
    f.registries();
    let events = f.call(token_instruction(true, 0)).unwrap();
    assert_eq!(events[0].len(), 598);
    let event = ApprovedTokenChanged::decode_cpi(&events[0]).unwrap();
    let original = f.approval().unwrap();
    assert_eq!(
        (original.approval_generation, original.verification_slot),
        (1, f.slot)
    );
    assert_eq!(event.actor, f.actor.to_bytes());
    assert_ne!(event.actor, f.authority.to_bytes());
    assert_eq!(event.rent_refund_recipient, f.actor.to_bytes());
    assert_eq!(
        event.extension_snapshot_hash,
        solana_sha256_hasher::hash(&[]).to_bytes()
    );
    assert_eq!(
        f.call(token_instruction(false, 1)),
        Err(error(CoordinatorError::UnauthorizedAuthority))
    );
    f.actor = f.authority;
    f.call(token_instruction(false, 1)).unwrap();
    assert_eq!(
        f.approval(),
        Err(error(CoordinatorError::TokenApprovalInactive))
    );
    let mut expected = original.clone();
    expected.active = false;
    assert_eq!(f.read::<ApprovedToken>(f.token), expected);
    assert_eq!(
        f.call(token_instruction(false, 1)),
        Err(error(CoordinatorError::TokenApprovalInactive))
    );
    f.slot += 1;
    f.call(token_instruction(true, 1)).unwrap();
    let restored = f.approval().unwrap();
    assert_eq!(
        (restored.approval_generation, restored.verification_slot),
        (2, f.slot)
    );
    assert_eq!(
        restored.rent_refund_recipient,
        original.rent_refund_recipient
    );
    assert_eq!(restored.proof_hash, original.proof_hash);
}

#[test]
fn registry_admin_stays_available_while_paused_and_wallet_aliases_work() {
    let mut f = Fixture::new();
    let mut protocol: ProtocolState = f.read(f.protocol);
    protocol.globally_paused = true;
    f.write(f.protocol, &protocol);
    f.actor = f.authority;
    f.registries();
    f.call(token_instruction(true, 0)).unwrap();
    f.call(token_instruction(false, 1)).unwrap();
    let state: ProtocolState = f.read(f.protocol);
    assert!(state.globally_paused);
    assert_eq!(state.protocol_event_sequence, 5);
}

#[test]
fn verifier_cannot_be_reconfigured_or_reactivated_and_revocation_ignores_dead_dependencies() {
    let mut f = Fixture::new();
    f.registries();
    f.call(token_instruction(true, 0)).unwrap();
    assert_eq!(
        f.call(verifier_instruction(true)),
        Err(error(CoordinatorError::VerifierVersionExists))
    );
    let before: LauncherVerifier = f.read(f.verifier);
    let mut deactivate = verifier_instruction(false);
    if let CoordinatorInstruction::SetLauncherVerifier {
        approval_metadata_hash,
        ..
    } = &mut deactivate
    {
        *approval_metadata_hash = [0; 32];
    }
    f.call(deactivate).unwrap();
    let mut expected = before;
    expected.active = false;
    assert_eq!(f.read::<LauncherVerifier>(f.verifier), expected);
    assert_eq!(
        f.call(verifier_instruction(true)),
        Err(error(CoordinatorError::VerifierReactivationForbidden))
    );
    assert_eq!(f.approval(), Err(error(CoordinatorError::VerifierInactive)));
    f.call(launcher_instruction(false)).unwrap();
    for key in [LAUNCHER, VERIFIER, LEGACY_TOKEN_PROGRAM] {
        f.accounts.get_mut(&key).unwrap().executable = false;
    }
    f.actor = f.authority;
    f.call(token_instruction(false, 1)).unwrap();
    assert!(f.call(token_instruction(true, 1)).is_err());
}

#[test]
fn immutable_registration_checks_actual_loader_and_programdata() {
    for case in ["authority", "loader", "programdata", "address", "header"] {
        let mut f = Fixture::new();
        f.call(launcher_instruction(true)).unwrap();
        let program_data = solana_loader_v3_interface::get_program_data_address(&VERIFIER);
        match case {
            "authority" => {
                let mut data = bincode::serialize(
                    &solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
                        slot: 1,
                        upgrade_authority_address: Some(f.authority),
                    },
                )
                .unwrap();
                data.resize(46, 0);
                f.accounts.insert(
                    program_data,
                    account(
                        program_data,
                        solana_sdk_ids::bpf_loader_upgradeable::ID,
                        1,
                        data,
                        false,
                    ),
                );
            }
            "loader" => {
                f.accounts.get_mut(&VERIFIER).unwrap().owner =
                    Box::leak(Box::new(Pubkey::default()))
            }
            "programdata" => {
                f.accounts.get_mut(&program_data).unwrap().owner =
                    Box::leak(Box::new(Pubkey::default()))
            }
            "header" => {
                f.accounts
                    .get_mut(&program_data)
                    .unwrap()
                    .try_borrow_mut_data()
                    .unwrap()[0] = 0
            }
            "address" => {
                f.accounts
                    .get_mut(&VERIFIER)
                    .unwrap()
                    .try_borrow_mut_data()
                    .unwrap()[4] ^= 1
            }
            _ => unreachable!(),
        }
        assert!(f.call(verifier_instruction(true)).is_err(), "{case}");
        assert!(absent(&f.accounts[&f.verifier]).unwrap());
    }
}

#[test]
fn registry_exact_privileges_and_no_duplicate_or_extra_accounts() {
    for stage in 0..3 {
        let instruction = [
            launcher_instruction(true),
            verifier_instruction(true),
            token_instruction(true, 0),
        ][stage]
            .clone();
        let count = if stage == 0 {
            8
        } else if stage == 1 {
            11
        } else {
            12
        };
        for role in 0..count {
            for field in ["signer", "writable", "executable", "key"] {
                let mut f = Fixture::new();
                if stage >= 1 {
                    f.call(launcher_instruction(true)).unwrap();
                }
                if stage == 2 {
                    f.call(verifier_instruction(true)).unwrap();
                }
                let result = f.call_with(
                    instruction.clone(),
                    |accounts| match field {
                        "signer" => accounts[role].is_signer = !accounts[role].is_signer,
                        "writable" => accounts[role].is_writable = !accounts[role].is_writable,
                        "executable" => accounts[role].executable = !accounts[role].executable,
                        "key" => {
                            accounts[role].key =
                                Box::leak(Box::new(Pubkey::new_from_array([88; 32])))
                        }
                        _ => unreachable!(),
                    },
                    None,
                );
                // Payer is permissionless; an authority-signed launcher registration may use another payer.
                if field == "key" && role == 0 {
                    continue;
                }
                assert!(result.is_err(), "stage={stage} role={role} field={field}");
            }
        }
    }
}

#[test]
fn proof_schema_and_policy_rejections_do_not_create_approval() {
    for case in [
        "duplicate",
        "declared",
        "missing",
        "extra",
        "owner",
        "pda",
        "tag",
        "mint",
        "terminal",
        "length",
        "policy",
    ] {
        let mut f = Fixture::new();
        f.registries();
        if case == "owner" {
            f.accounts.get_mut(&f.origin).unwrap().owner = Box::leak(Box::new(Pubkey::default()));
        }
        if case == "policy" {
            let mut verifier: LauncherVerifier = f.read(f.verifier);
            verifier.approval_metadata_hash[0] ^= 1;
            f.write(f.verifier, &verifier);
        }
        let result = f.call_with(
            token_instruction(true, 0),
            |infos| match case {
                "duplicate" => infos.push(infos[11].clone()),
                "declared" => infos[11] = infos[2].clone(),
                "missing" => {
                    infos.pop();
                }
                "extra" => infos.push(account(
                    Pubkey::new_from_array([77; 32]),
                    LAUNCHER,
                    1,
                    vec![],
                    false,
                )),
                "pda" => infos[11].key = Box::leak(Box::new(Pubkey::new_from_array([88; 32]))),
                "tag" => infos[11].try_borrow_mut_data().unwrap()[0] ^= 1,
                "mint" => infos[11].try_borrow_mut_data().unwrap()[8] ^= 1,
                "terminal" => infos[11].try_borrow_mut_data().unwrap()[40] = 0,
                "length" => infos[11] = account(*infos[11].key, LAUNCHER, 1, vec![0; 40], false),
                _ => {}
            },
            None,
        );
        assert!(result.is_err(), "{case}");
        assert!(absent(&f.accounts[&f.token]).unwrap());
    }
}

#[test]
fn approval_generation_authority_and_overflow_guards() {
    let mut f = Fixture::new();
    f.registries();
    assert_eq!(
        f.call(token_instruction(true, 1)),
        Err(error(CoordinatorError::ApprovalGenerationMismatch))
    );
    f.call(token_instruction(true, 0)).unwrap();
    f.actor = f.authority;
    assert_eq!(
        f.call(token_instruction(true, 1)),
        Err(error(CoordinatorError::FreshProofRequired))
    );
    assert_eq!(
        f.call(token_instruction(false, 0)),
        Err(error(CoordinatorError::ApprovalGenerationMismatch))
    );
    f.call(token_instruction(false, 1)).unwrap();
    let mut token: ApprovedToken = f.read(f.token);
    token.approval_generation = u64::MAX;
    f.write(f.token, &token);
    assert_eq!(
        f.call(token_instruction(true, u64::MAX)),
        Err(error(CoordinatorError::ArithmeticOverflow))
    );
    let mut protocol: ProtocolState = f.read(f.protocol);
    protocol.protocol_event_sequence = u64::MAX;
    f.write(f.protocol, &protocol);
    assert_eq!(
        f.call(launcher_instruction(false)),
        Err(error(CoordinatorError::EventSequenceOverflow))
    );
}

#[test]
fn verifier_return_errors_remain_fail_closed() {
    for behavior in [
        "missing", "sentinel", "program", "negative", "mint", "version", "stale", "trailing",
        "fail",
    ] {
        let mut f = Fixture::new();
        f.registries();
        let wire = token_instruction(true, 0);
        let mut accounts = f.instruction_accounts(&wire);
        let mut backend = VerifierBackend {
            slot: f.slot,
            returned: None,
            behavior: Some(behavior),
        };
        let result = process_with(
            &f.ids.coordinator,
            &f.ids,
            &mut accounts,
            &wire.encode().unwrap(),
            || {
                Ok((
                    Rent::default(),
                    Clock {
                        slot: f.slot,
                        ..Default::default()
                    },
                ))
            },
            |_, _, _| panic!("failed proof must not fund or emit"),
            |ix, infos, identity| {
                crate::cpi::invoke_verifier_with(&mut backend, ix, infos, identity)
            },
        );
        assert!(result.is_err(), "{behavior}");
        assert!(absent(&accounts[7]).unwrap());
    }
}

#[test]
fn prefunding_is_preserved_and_system_or_event_failures_propagate() {
    for prefund in [0, 333, 20_000_000] {
        let mut f = Fixture::new();
        **f.accounts[&f.launcher].try_borrow_mut_lamports().unwrap() = prefund;
        f.call(launcher_instruction(true)).unwrap();
        assert_eq!(
            f.accounts[&f.launcher].lamports(),
            prefund.max(Rent::default().minimum_balance(VettedLauncher::LEN))
        );
    }
    for stage in 1..=4 {
        let mut f = Fixture::new();
        assert_eq!(
            f.call_with(launcher_instruction(true), |_| {}, Some(stage)),
            Err(RuntimeError::Program(ProgramError::Custom(9999)))
        );
    }
}

#[test]
fn synthetic_verifier_return_is_bound_to_schema_origin_and_current_slot() {
    let f = Fixture::new();
    let wire = VerifierInstruction::VerifyToken {
        launcher_program: LAUNCHER.to_bytes(),
        verifier_version: VERSION,
        approval_metadata_hash: sovereign_approval_fixture::policy_hash(),
    }
    .encode()
    .unwrap();
    let data = sovereign_approval_fixture::verify(
        &VERIFIER,
        &[f.accounts[&f.mint].clone(), f.accounts[&f.origin].clone()],
        &wire,
        f.slot,
    )
    .unwrap();
    let proof = decode_verifier_return(
        Some(RuntimeReturn {
            program: &VERIFIER.to_bytes(),
            data: &data,
        }),
        &ExpectedVerifier {
            verifier_program: VERIFIER.to_bytes(),
            mint: f.mint.to_bytes(),
            launcher_program: LAUNCHER.to_bytes(),
            verifier_version: VERSION,
            current_slot: f.slot,
        },
    )
    .unwrap();
    assert_eq!(proof.canonical_origin_account, f.origin.to_bytes());
    assert_eq!(proof.proof_type, 1);
    assert_eq!(data.len(), 184);
}

#[test]
#[ignore = "exports public bootstrap inputs for isolated approval-to-creation validation"]
fn export_validator_approval_fixture() {
    extern crate std;
    use alloc::string::ToString;
    use core::str::FromStr;
    let directory = std::path::PathBuf::from(std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap());
    let creator = Pubkey::from_str(&std::env::var("SOVEREIGN_TEST_CREATOR").unwrap()).unwrap();
    let authority = Pubkey::from_str(&std::env::var("SOVEREIGN_TEST_AUTHORITY").unwrap()).unwrap();
    assert_ne!(creator, authority);
    let profile =
        std::env::var("SOVEREIGN_FIXTURE_INPUT_PROFILE").unwrap_or_else(|_| "baseline".into());
    let (token_program, withheld) = match profile.as_str() {
        "baseline" => (LEGACY_TOKEN_PROGRAM, None),
        "maximum-mint-fields" => (TOKEN_2022_PROGRAM, Some(777)),
        other => panic!("unsupported approval profile {other}"),
    };
    let mut creation = crate::creation::tests::validator_creation_fixture_with_profile(
        creator,
        token_program,
        withheld,
        &profile,
    );
    let coordinator = Pubkey::new_from_array([6; 32]);
    let bytes = |value: &serde_json::Value| {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as u8)
            .collect::<Vec<_>>()
    };
    let fixture_key = |role: usize| {
        Pubkey::from_str(creation["metas"][role]["pubkey"].as_str().unwrap()).unwrap()
    };
    let mint = fixture_key(12);
    let protocol = fixture_key(1);
    let old_registry_keys: Vec<_> = [3, 4, 5]
        .map(fixture_key)
        .into_iter()
        .map(|key| key.to_string())
        .collect();
    let mint_account = creation["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["pubkey"] == mint.to_string())
        .unwrap();
    let mint_data = bytes(&mint_account["data"]);
    let launcher = CoordinatorPda::VettedLauncher {
        launcher_program: &LAUNCHER.to_bytes(),
    }
    .derive(&coordinator.to_bytes())
    .unwrap();
    let verifier = CoordinatorPda::LauncherVerifier {
        launcher_program: &LAUNCHER.to_bytes(),
        verifier_program: &VERIFIER.to_bytes(),
        verifier_version: VERSION,
    }
    .derive(&coordinator.to_bytes())
    .unwrap();
    creation["metas"][4]["pubkey"] =
        serde_json::json!(Pubkey::new_from_array(launcher.address).to_string());
    creation["metas"][5]["pubkey"] =
        serde_json::json!(Pubkey::new_from_array(verifier.address).to_string());
    let accounts = creation["accounts"].as_array_mut().unwrap();
    accounts.retain(|a| !old_registry_keys.iter().any(|key| a["pubkey"] == *key));
    let entry = accounts
        .iter_mut()
        .find(|a| a["pubkey"] == protocol.to_string())
        .unwrap();
    let info = account(
        protocol,
        coordinator,
        entry["lamports"].as_u64().unwrap(),
        bytes(&entry["data"]),
        false,
    );
    let mut state: ProtocolState =
        crate::decode_runtime_account(&info, &protocol, &coordinator).unwrap();
    state.authority = authority.to_bytes();
    entry["data"] = serde_json::json!(encode_account(&state).unwrap());
    let origin = Pubkey::find_program_address(&[b"origin", mint.as_ref()], &LAUNCHER).0;
    let mut origin_data = sovereign_approval_fixture::ORIGIN_TAG.to_vec();
    origin_data.extend_from_slice(mint.as_ref());
    origin_data.push(1);
    let bootstrap = serde_json::json!({
        "authority": authority.to_string(), "launcher": LAUNCHER.to_string(), "verifier": VERIFIER.to_string(),
        "verifierVersion": VERSION,
        "verifierProgramData": solana_loader_v3_interface::get_program_data_address(&VERIFIER).to_string(),
        "policyBytes": sovereign_approval_fixture::SCHEMA_POLICY,
        "policyHash": sovereign_approval_fixture::policy_hash(),
        "registryLengths": [VettedLauncher::LEN, LauncherVerifier::LEN, ApprovedToken::LEN],
        "origin": { "pubkey": origin.to_string(), "owner": LAUNCHER.to_string(), "lamports": Rent::default().minimum_balance(41), "data": origin_data },
        "instructions": {
            "launcherActivate": launcher_instruction(true).encode().unwrap(),
            "launcherDeactivate": launcher_instruction(false).encode().unwrap(),
            "verifierRegister": verifier_instruction(true).encode().unwrap(),
            "verifierDeactivate": verifier_instruction(false).encode().unwrap(),
            "tokenActivate": token_instruction(true, 0).encode().unwrap(),
            "tokenRevoke": token_instruction(false, 1).encode().unwrap(),
            "tokenReactivate": token_instruction(true, 1).encode().unwrap(),
            "tokenRevokeGeneration2": token_instruction(false, 2).encode().unwrap(),
        },
        "mintSha256": solana_sha256_hasher::hash(&mint_data).to_bytes(),
        "limitations": "TEST ONLY: protocol, mint and synthetic canonical origin are preloaded; all three approval registries start absent and must be created through on-chain instructions. No real launcher eligibility or normal route activation."
    });
    creation["limitations"] = bootstrap["limitations"].clone();
    for (name, value) in [
        ("creation-fixture.json", creation),
        ("approval-fixture.json", bootstrap),
    ] {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(name))
            .unwrap();
        serde_json::to_writer_pretty(file, &value).unwrap();
    }
}
