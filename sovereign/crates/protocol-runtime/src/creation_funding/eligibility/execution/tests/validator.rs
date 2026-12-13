extern crate std;

use super::*;
use alloc::string::ToString;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use core::str::FromStr;
use serde_json::{json, Value};
use solana_program_pack::Pack;
use sovereign_protocol_abi::{
    admin_approval::SetAdminTokenDecisionV1, events::AdminTokenDecisionChangedV1,
};
use std::{fs, path::Path};

const SCOPE: &str = "eligibility-admin-full-flow-legacy-spl";
const ADMIN_ROLES: [usize; 8] = [0, 1, 9, 11, 18, 13, 14, 15];

fn bytes(value: &Value) -> Vec<u8> {
    STANDARD.decode(value.as_str().unwrap()).unwrap()
}

fn stored(a: &AccountInfo<'_>) -> Value {
    json!({
        "owner": a.owner.to_string(), "lamports": a.lamports(), "executable": a.executable,
        "data": STANDARD.encode(&*a.try_borrow_data().unwrap()),
    })
}

fn write_new(path: &Path, value: &Value) {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    serde_json::to_writer_pretty(file, value).unwrap();
}

pub(super) fn rebind_creator(f: &mut Fixture, creator: Pubkey) {
    f.accounts[0].key = Box::leak(Box::new(creator));
    let protocol = crate::decode_runtime_account::<ProtocolState>(
        &f.accounts[1],
        f.accounts[1].key,
        &f.ids.coordinator,
    )
    .unwrap();
    let terms = crate::creation_approval::prepare_creation_terms(&protocol, &f.args).unwrap();
    let name = sovereign_protocol_abi::pda::CoordinatorPda::SovereignName {
        creator: &creator.to_bytes(),
        normalized_name_hash: &terms.name().normalized_name_hash,
    }
    .derive(&f.ids.coordinator.to_bytes())
    .unwrap();
    f.accounts[4].key = Box::leak(Box::new(Pubkey::new_from_array(name.address)));
    {
        let mut data = f.accounts[10].try_borrow_mut_data().unwrap();
        let mut token = spl_token_2022::state::Account::unpack(&data[..Account::LEN]).unwrap();
        token.owner = creator;
        spl_token_2022::state::Account::pack(token, &mut data[..Account::LEN]).unwrap();
    }
}

fn exported(creator: Pubkey) -> Value {
    let mut f = fixture(0);
    f.change::<ProtocolState>(1, |p| p.authority = creator.to_bytes());
    rebind_creator(&mut f, creator);
    f.accounts[18] = crate::approval::tests::account(
        *f.accounts[18].key,
        solana_system_interface::program::ID,
        0,
        vec![],
        false,
    );
    let metas: Vec<_> = f
        .accounts
        .iter()
        .map(|a| {
            json!({
                "pubkey": a.key.to_string(), "isSigner": a.is_signer, "isWritable": a.is_writable,
            })
        })
        .collect();
    let genesis: Vec<_> = [0, 1, 2, 9, 10]
        .into_iter()
        .map(|role| {
            let a = &f.accounts[role];
            **a.try_borrow_mut_lamports().unwrap() = a
                .lamports()
                .max(Rent::default().minimum_balance(a.data_len()));
            json!({"pubkey": a.key.to_string(), "account": stored(a)})
        })
        .collect();
    let admin = |active, revision| {
        STANDARD.encode(
            SetAdminTokenDecisionV1 {
                active,
                expected_revision: revision,
                reason_hash: [9; 32],
            }
            .encode()
            .unwrap(),
        )
    };
    let creation = STANDARD.encode(f.data());
    json!({
        "scope": SCOPE, "creator": creator.to_string(), "metas": metas, "genesis": genesis,
        "adminRoles": ADMIN_ROLES,
        "cases": [
            {"name":"admin-activation-rollback", "kind":"admin", "data":admin(true, 0), "rollback":true},
            {"name":"admin-activation", "kind":"admin", "data":admin(true, 0)},
            {"name":"admin-denial", "kind":"admin", "data":admin(false, 1)},
            {"name":"creation-denied", "kind":"creation", "data":creation,
                "deniedCode": CoordinatorError::TokenApprovalInactive.code()},
            {"name":"admin-reactivation", "kind":"admin", "data":admin(true, 2)},
            {"name":"creation-rollback", "kind":"creation", "data":creation, "rollback":true},
            {"name":"creation-success", "kind":"creation", "data":creation},
            {"name":"admin-denial-after-creation", "kind":"admin", "data":admin(false, 3)}
        ]
    })
}

fn restore(metas: &Value, states: &Value) -> Vec<AccountInfo<'static>> {
    assert_eq!(metas.as_array().unwrap().len(), 19);
    assert_eq!(states.as_array().unwrap().len(), 19);
    metas
        .as_array()
        .unwrap()
        .iter()
        .zip(states.as_array().unwrap())
        .map(|(meta, state)| {
            let mut a = crate::approval::tests::account(
                Pubkey::from_str(meta["pubkey"].as_str().unwrap()).unwrap(),
                Pubkey::from_str(state["owner"].as_str().unwrap()).unwrap(),
                state["lamports"].as_u64().unwrap(),
                bytes(&state["data"]),
                state["executable"].as_bool().unwrap(),
            );
            a.is_signer = meta["isSigner"].as_bool().unwrap();
            a.is_writable = meta["isWritable"].as_bool().unwrap();
            a
        })
        .collect()
}

fn replay(f: &mut Fixture, data: &[u8], clock: &Clock) -> Vec<u8> {
    assert_eq!(
        f.accounts[11].key.to_bytes(),
        LEGACY_TOKEN_PROGRAM.to_bytes()
    );
    let mut event = None;
    execute_with(
        &f.ids.coordinator,
        &f.ids,
        &mut f.accounts,
        data,
        (
            || Ok(Rent::default()),
            || Ok(clock.epoch),
            || Ok(clock.clone()),
        ),
        (
            transfer,
            |i, a, s| allocate(&f.ids.coordinator, i, a, s),
            |i, a, s, e| native_engine(&f.ids, i, a, s, e),
            |i, a, s| native_ownership(&f.ids, i, a, s, None),
            |i, a, s| {
                event = Some(i.data.clone());
                emit(&f.ids, i, a, s)
            },
        ),
    )
    .unwrap();
    event.unwrap()
}

#[test]
fn validator_admin_fixture_supports_real_activation_and_complete_creation() {
    let spec = exported(Pubkey::new_from_array([81; 32]));
    let mut f = fixture(0);
    for meta in spec["metas"].as_array().unwrap().iter().enumerate() {
        f.accounts[meta.0].key = Box::leak(Box::new(
            Pubkey::from_str(meta.1["pubkey"].as_str().unwrap()).unwrap(),
        ));
    }
    for entry in spec["genesis"].as_array().unwrap() {
        let role = f
            .accounts
            .iter()
            .position(|a| a.key.to_string() == entry["pubkey"])
            .unwrap();
        let state = &entry["account"];
        f.accounts[role].owner = Box::leak(Box::new(
            Pubkey::from_str(state["owner"].as_str().unwrap()).unwrap(),
        ));
        **f.accounts[role].try_borrow_mut_lamports().unwrap() = state["lamports"].as_u64().unwrap();
        *f.accounts[role].try_borrow_mut_data().unwrap() =
            Box::leak(bytes(&state["data"]).into_boxed_slice());
    }
    f.accounts[18] = crate::approval::tests::account(
        *f.accounts[18].key,
        solana_system_interface::program::ID,
        0,
        vec![],
        false,
    );
    let mut admin: Vec<_> = ADMIN_ROLES
        .iter()
        .map(|role| f.accounts[*role].clone())
        .collect();
    admin[4].is_writable = true;
    let event = crate::admin_eligibility::tests::execute_validator_fixture(
        &f.ids,
        &mut admin,
        &bytes(&spec["cases"][1]["data"]),
        clock(),
    )
    .unwrap();
    assert!(
        AdminTokenDecisionChangedV1::decode_cpi(&event)
            .unwrap()
            .record
            .active
    );
    for (role, mut a) in ADMIN_ROLES.into_iter().zip(admin) {
        a.is_writable = f.accounts[role].is_writable;
        f.accounts[role] = a;
    }
    let event = replay(&mut f, &bytes(&spec["cases"][6]["data"]), &clock());
    assert_eq!(event.len(), 1297);
    assert_eq!(f.accounts[3].data_len(), 1234);
}

#[test]
#[ignore = "exports public inputs for a fresh isolated eligibility validator"]
fn export_validator_eligibility_fixture() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let creator = Pubkey::from_str(&std::env::var("SOVEREIGN_TEST_CREATOR").unwrap()).unwrap();
    write_new(
        &Path::new(&directory).join("creation-fixture.json"),
        &exported(creator),
    );
}

#[test]
#[ignore = "replays public SBF receipts through native executors and checks every account byte"]
fn verify_validator_eligibility_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let spec: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(spec["scope"], SCOPE);
    assert_eq!(
        spec,
        exported(Pubkey::from_str(spec["creator"].as_str().unwrap()).unwrap())
    );
    let mut verified = vec![];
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
        let mut f = fixture(0);
        f.accounts = restore(&spec["metas"], &receipt["before"]);
        **f.accounts[0].try_borrow_mut_lamports().unwrap() -= receipt["fee"].as_u64().unwrap();
        let fee_only: Vec<_> = f.accounts.iter().map(stored).collect();
        let expected_error = if case["rollback"] == true {
            json!({"InstructionError":[3, "InvalidInstructionData"]})
        } else if !case["deniedCode"].is_null() {
            json!({"InstructionError":[2, {"Custom":case["deniedCode"]}]})
        } else {
            Value::Null
        };
        assert_eq!(receipt["error"], expected_error, "{name}");
        if !case["deniedCode"].is_null() {
            assert!(receipt["eventData"].is_null());
            assert!(matches!(
                crate::creation::eligibility::prepare_eligibility_creation(
                    &f.ids.coordinator,
                    &f.ids,
                    &f.accounts,
                    &bytes(&case["data"]),
                ),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::TokenApprovalInactive
                ))
            ));
        } else {
            let observed = bytes(&receipt["eventData"]);
            let (slot, timestamp) = if case["kind"] == "admin" {
                let header = AdminTokenDecisionChangedV1::decode_cpi(&observed)
                    .unwrap()
                    .header;
                (header.slot, header.unix_timestamp)
            } else {
                let header = SovereignEligibilityCreatedV1::decode_cpi(&observed)
                    .unwrap()
                    .header;
                (header.slot, header.unix_timestamp)
            };
            let before: Clock = bincode::deserialize(&bytes(&receipt["clockBefore"])).unwrap();
            let after: Clock = bincode::deserialize(&bytes(&receipt["clockAfter"])).unwrap();
            assert_eq!(slot, receipt["slot"].as_u64().unwrap());
            assert!(before.slot <= slot && slot <= after.slot);
            assert!(before.unix_timestamp <= timestamp && timestamp <= after.unix_timestamp);
            assert_eq!(before.epoch, after.epoch);
            let clock = Clock {
                slot,
                unix_timestamp: timestamp,
                ..before
            };
            let expected = if case["kind"] == "admin" {
                let mut admin: Vec<_> = ADMIN_ROLES
                    .iter()
                    .map(|role| f.accounts[*role].clone())
                    .collect();
                admin[4].is_writable = true;
                let event = crate::admin_eligibility::tests::execute_validator_fixture(
                    &f.ids,
                    &mut admin,
                    &bytes(&case["data"]),
                    clock,
                )
                .unwrap();
                for (role, mut a) in ADMIN_ROLES.into_iter().zip(admin) {
                    a.is_writable = f.accounts[role].is_writable;
                    f.accounts[role] = a;
                }
                event
            } else {
                replay(&mut f, &bytes(&case["data"]), &clock)
            };
            assert_eq!(
                observed, expected,
                "{name}: entire event must match native replay"
            );
        }
        let expected = if expected_error.is_null() {
            f.accounts.iter().map(stored).collect()
        } else {
            fee_only
        };
        assert_eq!(
            receipt["after"],
            json!(expected),
            "{name}: complete account state"
        );
        verified.push(name);
    }
    write_new(
        &directory
            .join("runtime-smoke")
            .join("eligibility-oracle-summary.json"),
        &json!({"scope":SCOPE, "verified":verified, "checks":"exact native events, all 19 account bytes/owners/balances, transaction rollback"}),
    );
}
