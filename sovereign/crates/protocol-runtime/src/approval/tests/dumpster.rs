extern crate std;

use super::*;
#[cfg(feature = "approval-sbf-fixture")]
use crate::creation::eligibility::tests::copy;
use alloc::string::ToString;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
#[cfg(feature = "approval-sbf-fixture")]
use sovereign_dumpster_verifier::{policy_hash, FIXTURE_VERIFIER};
use std::{fs, path::Path};

#[cfg(feature = "approval-sbf-fixture")]
const SCOPE: &str = "dumpster-coordinator-registration-approval";

#[cfg(feature = "approval-sbf-fixture")]
pub(crate) fn ids() -> ProgramIds {
    ProgramIds {
        coordinator: Pubkey::new_from_array([6; 32]),
        engine: Pubkey::new_from_array([5; 32]),
    }
}

#[cfg(feature = "approval-sbf-fixture")]
pub(crate) fn inputs(creator: Pubkey, authority: Pubkey) -> Vec<AccountInfo<'static>> {
    assert_ne!(creator, authority);
    let f = crate::creation_eligibility::tests::Fixture::new();
    let system = solana_system_interface::program::ID;
    let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids().coordinator.to_bytes())
        .unwrap();
    let mut a = vec![
        account(creator, system, 1_000_000_000, vec![], false),
        account(
            authority,
            system,
            Rent::default().minimum_balance(0),
            vec![],
            false,
        ),
        copy(&f.accounts[0]),
        account(dumpster_graduation::LAUNCHER, loader, 1, vec![], true),
        copy(&f.accounts[5]),
        copy(&f.accounts[9]),
        copy(&f.accounts[10]),
        account(loader, solana_sdk_ids::native_loader::ID, 1, vec![], true),
        copy(&f.accounts[6]),
        copy(&f.accounts[1]),
        copy(&f.accounts[2]),
        copy(&f.accounts[4]),
        copy(&f.accounts[7]),
        copy(&f.accounts[8]),
        account(system, solana_sdk_ids::native_loader::ID, 1, vec![], true),
        account(
            Pubkey::new_from_array(event.address),
            system,
            0,
            vec![],
            false,
        ),
        account(ids().coordinator, loader, 1, vec![], true),
        account(ids().engine, loader, 1, vec![], true),
    ];
    let mut protocol: ProtocolState =
        crate::decode_runtime_account(&a[2], a[2].key, &ids().coordinator).unwrap();
    protocol.authority = authority.to_bytes();
    a[2].try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&encode_account(&protocol).unwrap());
    for role in [4, 8, 11] {
        a[role] = account(*a[role].key, system, 0, vec![], false);
    }
    for role in [2, 9, 12, 13] {
        **a[role].try_borrow_mut_lamports().unwrap() =
            Rent::default().minimum_balance(a[role].data_len());
    }
    a
}

#[cfg(feature = "approval-sbf-fixture")]
pub(crate) fn cases(a: &[AccountInfo<'_>]) -> Value {
    let launcher = CoordinatorInstruction::SetVettedLauncher {
        active: true,
        approval_metadata_hash: dumpster_graduation::policy_hash(),
    };
    let verifier = CoordinatorInstruction::SetLauncherVerifier {
        verifier_version: 1,
        active: true,
        approval_metadata_hash: policy_hash(),
    };
    let approval = |activate, expected_generation| CoordinatorInstruction::SetApprovedToken {
        activate,
        expected_generation,
    };
    let cases = [
        ("launcher-rollback", launcher.clone(), true, None),
        ("launcher-commit", launcher, false, None),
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
    json!(cases.into_iter().map(|(name, instruction, rollback, error)| {
        let (kind, roles, verify) = match instruction {
            CoordinatorInstruction::SetVettedLauncher { .. } => ("launcher", vec![0,1,2,3,4,14,15,16], false),
            CoordinatorInstruction::SetLauncherVerifier { .. } => ("verifier", vec![0,1,2,4,5,6,7,8,14,15,16], false),
            CoordinatorInstruction::SetApprovedToken { activate, .. } => {
                let actor = if matches!(name, "approval-rollback" | "approval-commit") { 0 } else { 1 };
                let mut roles = vec![actor,2,9,10,4,8,5,11,14,15,16];
                if activate { roles.extend([12,13]); }
                ("approval", roles, activate && error.is_none())
            },
            _ => unreachable!(),
        };
        let schema = instruction.account_schema();
        let metas: Vec<_> = roles.iter().enumerate().map(|(i, role)| json!({
            "pubkey":a[*role].key.to_string(),
            "isSigner":schema.declared.get(i).is_some_and(|s| s.privileges.signer),
            "isWritable":schema.declared.get(i).is_some_and(|s| s.privileges.writable),
        })).collect();
        json!({"name":name,"kind":kind,"roles":roles,"metas":metas,"data":STANDARD.encode(instruction.encode().unwrap()),
            "rollback":rollback,"errorCode":error.map(CoordinatorError::code),"verify":verify})
    }).collect::<Vec<_>>())
}

pub(crate) fn stored(a: &AccountInfo<'_>) -> Value {
    json!({"owner":a.owner.to_string(),"lamports":a.lamports(),"executable":a.executable,
        "data":STANDARD.encode(&*a.try_borrow_data().unwrap())})
}

#[cfg(feature = "approval-sbf-fixture")]
fn exported(creator: Pubkey, authority: Pubkey) -> Value {
    let a = inputs(creator, authority);
    let genesis = [0, 1, 2, 9, 12, 13]
        .map(|role| json!({"pubkey":a[role].key.to_string(),"account":stored(&a[role])}));
    json!({"scope":SCOPE,"creator":creator.to_string(),"authority":authority.to_string(),
        "keys":a.iter().map(|a| a.key.to_string()).collect::<Vec<_>>(),
        "metas":a.iter().map(|a| json!({"pubkey":a.key.to_string()})).collect::<Vec<_>>(),
        "genesis":genesis,
        "cases":cases(&a)})
}

#[cfg(feature = "approval-sbf-fixture")]
struct Backend {
    slot: u64,
    returned: Option<(Pubkey, Vec<u8>)>,
    proof: Option<Vec<u8>>,
}

#[cfg(feature = "approval-sbf-fixture")]
impl crate::cpi::CpiBackend for Backend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(self.slot)
    }
    fn set_return_data(&mut self, data: &[u8]) {
        self.returned = Some((ids().coordinator, data.to_vec()));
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
        assert_eq!(ix.program_id, FIXTURE_VERIFIER);
        assert!(
            self.proof.is_none(),
            "exactly one actual verifier invocation"
        );
        let children: Vec<_> = ix
            .accounts
            .iter()
            .map(|meta| {
                assert!(!meta.is_signer && !meta.is_writable);
                let mut info = infos
                    .iter()
                    .find(|a| a.key == &meta.pubkey)
                    .unwrap()
                    .clone();
                info.is_signer = false;
                info.is_writable = false;
                info
            })
            .collect();
        let proof =
            sovereign_dumpster_verifier::verify(&ix.program_id, &children, &ix.data, self.slot)?;
        self.proof = Some(proof.clone());
        self.returned = Some((FIXTURE_VERIFIER, proof));
        Ok(())
    }
}

pub(crate) fn bytes(value: &Value) -> Vec<u8> {
    STANDARD.decode(value.as_str().unwrap()).unwrap()
}

pub(crate) fn case_accounts(
    world: &[AccountInfo<'static>],
    case: &Value,
) -> (Vec<usize>, Vec<AccountInfo<'static>>) {
    let roles: Vec<_> = case["roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| usize::try_from(r.as_u64().unwrap()).unwrap())
        .collect();
    let infos: Vec<_> = roles
        .iter()
        .zip(case["metas"].as_array().unwrap())
        .map(|(role, meta)| {
            let mut a = world[*role].clone();
            a.is_signer = meta["isSigner"].as_bool().unwrap();
            a.is_writable = meta["isWritable"].as_bool().unwrap();
            a
        })
        .collect();
    (roles, infos)
}

pub(crate) type ExecutionResult = Result<(Vec<u8>, Option<Vec<u8>>), RuntimeError>;

#[cfg(feature = "approval-sbf-fixture")]
pub(crate) fn execute(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> ExecutionResult {
    let (roles, mut infos) = case_accounts(world, case);
    let mut event = None;
    let mut backend = Backend {
        slot: clock.slot,
        returned: None,
        proof: None,
    };
    process_with(
        &ids().coordinator,
        &ids(),
        &mut infos,
        &bytes(&case["data"]),
        || Ok((Rent::default(), clock)),
        |ix, a, seeds| {
            if ix.program_id == ids().coordinator {
                assert!(event.replace(ix.data.clone()).is_none());
                assert_eq!(ix.accounts.len(), 1);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids().coordinator).unwrap(),
                    *world[15].key
                );
                assert_eq!(
                    ix.accounts,
                    vec![AccountMeta::new_readonly(*world[15].key, true)]
                );
                let mut authority = a.iter().find(|a| a.key == world[15].key).unwrap().clone();
                authority.is_signer = true;
                crate::program_boundary::process_coordinator(
                    &ids().coordinator,
                    &ids(),
                    &[authority],
                    &ix.data,
                )
            } else {
                apply_system(ix, a, seeds)
            }
        },
        |ix, infos, identity| crate::cpi::invoke_verifier_with(&mut backend, ix, infos, identity),
    )?;
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok((event.expect("registry event"), backend.proof))
}

#[test]
#[cfg(feature = "approval-sbf-fixture")]
fn actual_dumpster_registration_approval_and_reapproval_use_real_native_verifier() {
    let mut world = inputs(
        Pubkey::new_from_array([81; 32]),
        Pubkey::new_from_array([82; 32]),
    );
    for (index, case) in cases(&world).as_array().unwrap().iter().enumerate() {
        let before: Vec<_> = world.iter().map(copy).collect();
        let result = execute(
            &mut world,
            case,
            Clock {
                slot: 100 + index as u64,
                unix_timestamp: 1900000000,
                ..Clock::default()
            },
        );
        if case["errorCode"].is_null() {
            let (_, proof) = result.unwrap();
            assert_eq!(proof.is_some(), case["verify"].as_bool().unwrap());
        } else {
            let expected = if case["errorCode"] == 6505 {
                CoordinatorError::ApprovalGenerationMismatch
            } else {
                CoordinatorError::FreshProofRequired
            };
            assert_eq!(result, Err(error(expected)));
        }
        if case["rollback"] == true || !case["errorCode"].is_null() {
            world = before;
        }
    }
    let approval: ApprovedToken =
        crate::decode_runtime_account(&world[11], world[11].key, &ids().coordinator).unwrap();
    assert!(approval.active);
    assert_eq!(approval.approval_generation, 2);
    assert_eq!(approval.verifier_program, FIXTURE_VERIFIER.to_bytes());
    assert_eq!(approval.canonical_origin_account, world[12].key.to_bytes());
}

pub(crate) fn write_new(path: &Path, value: &Value) {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    serde_json::to_writer_pretty(file, value).unwrap();
}

#[test]
#[cfg(feature = "approval-sbf-fixture")]
#[ignore = "exports public prerequisites for real Dumpster Coordinator approval"]
fn export_validator_dumpster_approval_fixture() {
    let dir = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let creator = std::env::var("SOVEREIGN_TEST_CREATOR")
        .unwrap()
        .parse()
        .unwrap();
    let authority = std::env::var("SOVEREIGN_TEST_AUTHORITY")
        .unwrap()
        .parse()
        .unwrap();
    write_new(
        &Path::new(&dir).join("creation-fixture.json"),
        &exported(creator, authority),
    );
}

#[test]
#[cfg(feature = "approval-sbf-fixture")]
#[ignore = "replays real Coordinator approval receipts with exact native events, proof and state"]
fn verify_validator_dumpster_approval_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let spec: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(
        spec,
        exported(
            spec["creator"].as_str().unwrap().parse().unwrap(),
            spec["authority"].as_str().unwrap().parse().unwrap()
        )
    );
    let verified = replay_receipts(directory, &spec, execute);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("dumpster-approval-oracle.json"),
        &json!({"scope":SCOPE,"verified":verified}),
    );
}

pub(crate) fn replay_receipts(
    directory: &Path,
    spec: &Value,
    mut execute: impl FnMut(&mut [AccountInfo<'static>], &Value, Clock) -> ExecutionResult,
) -> Vec<alloc::string::String> {
    let mut verified = vec![];
    for case in spec["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let r: Value = serde_json::from_slice(
            &fs::read(
                directory
                    .join("runtime-smoke")
                    .join(alloc::format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(r["case"], *case);
        let keys = spec["keys"].as_array().unwrap();
        assert_eq!(r["before"].as_array().unwrap().len(), keys.len());
        let mut world: Vec<_> = keys
            .iter()
            .zip(r["before"].as_array().unwrap())
            .map(|(key, state)| {
                account(
                    key.as_str().unwrap().parse().unwrap(),
                    state["owner"].as_str().unwrap().parse().unwrap(),
                    state["lamports"].as_u64().unwrap(),
                    bytes(&state["data"]),
                    state["executable"].as_bool().unwrap(),
                )
            })
            .collect();
        let fee_payer = usize::try_from(case["feePayerRole"].as_u64().unwrap_or(0)).unwrap();
        **world[fee_payer].try_borrow_mut_lamports().unwrap() -= r["fee"].as_u64().unwrap();
        let fee_only: Vec<_> = world.iter().map(stored).collect();
        let before: Clock = bincode::deserialize(&bytes(&r["clockBefore"])).unwrap();
        let after: Clock = bincode::deserialize(&bytes(&r["clockAfter"])).unwrap();
        if let Some(epoch) = case["epoch"].as_u64() {
            assert_eq!(before.epoch, epoch);
            assert_eq!(after.epoch, epoch);
        }
        let slot = r["slot"].as_u64().unwrap();
        assert!(before.slot <= slot && slot <= after.slot);
        let rejected = !case["errorCode"].is_null() || case["errorKind"] == "stale-policy";
        let timestamp = if !rejected {
            let data = bytes(&r["eventData"]);
            let (event_slot, timestamp) = if case["kind"] == "creation" {
                let header =
                    sovereign_protocol_abi::events::SovereignEligibilityCreatedV1::decode_cpi(
                        &data,
                    )
                    .unwrap()
                    .header;
                (header.slot, header.unix_timestamp)
            } else if case["kind"] == "policy-update" {
                let header =
                    sovereign_protocol_abi::events::InventoryFeePolicyUpdatedV1::decode_cpi(&data)
                        .unwrap()
                        .header;
                (header.slot, header.unix_timestamp)
            } else if case["kind"] == "owner-claim" {
                let header = sovereign_protocol_abi::events::OwnerFeesClaimedV1::decode_cpi(&data)
                    .unwrap()
                    .header;
                (header.slot, header.unix_timestamp)
            } else if matches!(case["kind"].as_str(), Some("buy" | "sell")) {
                let header = if case["kind"] == "buy" {
                    sovereign_protocol_abi::events::BuyInventoryFeePolicyExecutedV1::decode_cpi(
                        &data,
                    )
                    .unwrap()
                    .header
                } else {
                    sovereign_protocol_abi::events::SellInventoryFeePolicyExecutedV1::decode_cpi(
                        &data,
                    )
                    .unwrap()
                    .header
                };
                (header.slot, header.unix_timestamp)
            } else {
                let header = match case["kind"].as_str().unwrap() {
                    "launcher" => VettedLauncherChanged::decode_cpi(&data).unwrap().header,
                    "verifier" => LauncherVerifierChanged::decode_cpi(&data).unwrap().header,
                    "approval" => ApprovedTokenChanged::decode_cpi(&data).unwrap().header,
                    "admin" => {
                        sovereign_protocol_abi::events::AdminTokenDecisionChangedV1::decode_cpi(
                            &data,
                        )
                        .unwrap()
                        .header
                    }
                    _ => unreachable!(),
                };
                (header.slot, header.unix_timestamp)
            };
            assert_eq!(event_slot, slot);
            assert!(before.unix_timestamp <= timestamp && timestamp <= after.unix_timestamp);
            timestamp
        } else {
            before.unix_timestamp
        };
        let result = execute(
            &mut world,
            case,
            Clock {
                slot,
                unix_timestamp: timestamp,
                ..before
            },
        );
        let expected_error = if case["errorKind"] == "stale-policy" {
            assert!(r["eventData"].is_null() && r["engineReturn"].is_null());
            assert_eq!(result, Err(RuntimeError::FeePolicyRevisionMismatch));
            json!({"InstructionError":[2,"InvalidAccountData"]})
        } else if !case["errorCode"].is_null() {
            assert!(r["eventData"].is_null() && r["verifierReturn"].is_null());
            let expected = match case["errorCode"].as_u64().unwrap() {
                6501 => error(CoordinatorError::TokenApprovalInactive),
                6504 => error(CoordinatorError::ProofIdentityMismatch),
                6505 => error(CoordinatorError::ApprovalGenerationMismatch),
                6506 => error(CoordinatorError::FreshProofRequired),
                6605 => {
                    assert!(r["engineReturn"].is_null());
                    RuntimeError::TransferFeeQuoteStale
                }
                code if code == u64::from(CoordinatorError::UnauthorizedAuthority.code()) => {
                    assert!(r["engineReturn"].is_null());
                    error(CoordinatorError::UnauthorizedAuthority)
                }
                _ => panic!("unhandled fixture error"),
            };
            assert_eq!(result, Err(expected));
            json!({"InstructionError":[2,{"Custom":case["errorCode"]}]})
        } else {
            let (event, proof) = result.unwrap();
            assert_eq!(bytes(&r["eventData"]), event, "{name}: full event");
            let return_field = if matches!(
                case["kind"].as_str(),
                Some("buy" | "sell" | "policy-update" | "owner-claim")
            ) {
                "engineReturn"
            } else {
                "verifierReturn"
            };
            assert_eq!(
                r[return_field],
                json!(proof.map(|p| STANDARD.encode(p))),
                "{name}: full verifier return"
            );
            if case["rollback"] == true {
                json!({"InstructionError":[3,"InvalidInstructionData"]})
            } else {
                Value::Null
            }
        };
        assert_eq!(r["error"], expected_error, "{name}");
        let expected = if expected_error.is_null() {
            world.iter().map(stored).collect()
        } else {
            fee_only
        };
        assert_eq!(r["after"], json!(expected), "{name}: full account states");
        verified.push(name.to_string());
    }
    verified
}

pub(crate) fn assert_receipt_continuity(
    directory: &Path,
    spec: &Value,
    initial_accounts: Option<&Value>,
) {
    let keys = spec["keys"].as_array().unwrap();
    let mut previous: Option<Value> = None;
    for case in spec["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let receipt: Value = serde_json::from_slice(
            &fs::read(
                directory
                    .join("runtime-smoke")
                    .join(alloc::format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["case"], *case);
        assert_eq!(receipt["before"].as_array().unwrap().len(), keys.len());
        if let Some(after) = previous {
            assert_eq!(receipt["before"], after, "{name}: account continuity");
        } else if let Some(initial_accounts) = initial_accounts {
            assert_eq!(
                receipt["before"], *initial_accounts,
                "{name}: initial account snapshot"
            );
        } else {
            for entry in spec["genesis"].as_array().unwrap() {
                let role = keys.iter().position(|key| key == &entry["pubkey"]).unwrap();
                assert_eq!(receipt["before"][role], entry["account"]);
            }
        }
        assert_eq!(
            receipt["programDataBefore"], receipt["programDataAfter"],
            "{name}: program deployment unchanged"
        );
        previous = Some(receipt["after"].clone());
    }
}
