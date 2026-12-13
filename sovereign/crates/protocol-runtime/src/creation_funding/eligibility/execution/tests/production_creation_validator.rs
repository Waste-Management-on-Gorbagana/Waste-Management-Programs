extern crate std;

use super::*;
use alloc::{boxed::Box, string::ToString};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sovereign_protocol_abi::{
    admin_approval::SetAdminTokenDecisionV1, creation_eligibility::CreationEligibilitySourceV1,
    pda::CoordinatorPda,
};
use std::{fs, path::Path};

fn stored(a: &AccountInfo<'_>) -> Value {
    json!({
        "owner": a.owner.to_string(), "lamports": a.lamports(), "executable": a.executable,
        "data": STANDARD.encode(&*a.try_borrow_data().unwrap()),
    })
}

fn production_creation_fixture(creator: Pubkey, authority: Pubkey) -> Value {
    let registry = crate::approval::tests::production_registry_fixture(creator, authority);
    let mut world = crate::approval::tests::production_registry_accounts(creator, authority);
    let mut f = crate::creation::eligibility::tests::production_fixture(
        CreationEligibilitySourceV1::Dumpster,
    );
    f.accounts[0].key = Box::leak(Box::new(creator));
    f.change::<ProtocolState>(1, |protocol| protocol.authority = authority.to_bytes());

    let protocol = crate::decode_runtime_account::<ProtocolState>(
        &f.accounts[1],
        f.accounts[1].key,
        &f.ids.coordinator,
    )
    .unwrap();
    let terms = crate::creation_approval::prepare_creation_terms(&protocol, &f.args).unwrap();
    let name = CoordinatorPda::SovereignName {
        creator: &creator.to_bytes(),
        normalized_name_hash: &terms.name().normalized_name_hash,
    }
    .derive(&f.ids.coordinator.to_bytes())
    .unwrap();
    f.accounts[4].key = Box::leak(Box::new(Pubkey::new_from_array(name.address)));
    {
        use solana_program_pack::Pack;
        let mut data = f.accounts[10].try_borrow_mut_data().unwrap();
        let mut token =
            spl_token_2022::state::Account::unpack(&data[..spl_token_2022::state::Account::LEN])
                .unwrap();
        token.owner = creator;
        spl_token_2022::state::Account::pack(
            token,
            &mut data[..spl_token_2022::state::Account::LEN],
        )
        .unwrap();
    }

    let roles: Vec<_> = f
        .accounts
        .iter()
        .map(|account| {
            world
                .iter()
                .position(|existing| existing.key == account.key)
                .unwrap_or_else(|| {
                    let role = world.len();
                    world.push(copy(account));
                    role
                })
        })
        .collect();
    assert_eq!(world.len(), 29);

    let creation_metas: Vec<_> = f
        .accounts
        .iter()
        .map(|account| {
            json!({
                "pubkey": account.key.to_string(),
                "isSigner": account.is_signer,
                "isWritable": account.is_writable,
            })
        })
        .collect();
    let creation_data = STANDARD.encode(f.data());
    let mut cases = registry["cases"].as_array().unwrap().clone();
    for (name, rollback) in [
        ("dumpster-creation-rollback", true),
        ("dumpster-creation-success", false),
    ] {
        cases.push(json!({
            "name": name,
            "kind": "creation",
            "roles": roles.clone(),
            "metas": creation_metas.clone(),
            "data": creation_data.clone(),
            "rollback": rollback,
            "errorCode": null,
            "verify": false,
            "versioned": true,
        }));
    }

    let mut genesis = registry["genesis"].as_array().unwrap().clone();
    for role in [2, 10] {
        let account = &world[roles[role]];
        if !genesis
            .iter()
            .any(|entry| entry["pubkey"] == account.key.to_string())
        {
            genesis.push(json!({
                "pubkey": account.key.to_string(),
                "account": stored(account),
            }));
        }
    }

    json!({
        "scope": "dumpster-complete-v3-creation",
        "productionRoute": true,
        "creator": creator.to_string(),
        "authority": authority.to_string(),
        "keys": world.iter().map(|account| account.key.to_string()).collect::<Vec<_>>(),
        "metas": world.iter().map(|account| json!({"pubkey": account.key.to_string()})).collect::<Vec<_>>(),
        "genesis": genesis,
        "cases": cases,
        "creationRoles": roles,
        "lookupAddresses": f.accounts[19..].iter().map(|account| account.key.to_string()).collect::<Vec<_>>(),
    })
}

fn production_admin_fixture(
    creator: Pubkey,
    authority: Pubkey,
    real_mint: Option<(Pubkey, Pubkey, u64)>,
) -> Value {
    let mut world = crate::approval::tests::production_registry_accounts(creator, authority);
    let mut f =
        crate::creation::eligibility::tests::production_fixture(CreationEligibilitySourceV1::Admin);
    f.accounts[0].key = Box::leak(Box::new(creator));
    f.change::<ProtocolState>(1, |protocol| protocol.authority = authority.to_bytes());
    **world[1].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
    if let Some((mint, source, base_price)) = real_mint {
        f.change::<ProtocolState>(1, |protocol| {
            protocol.authorized_trader = creator.to_bytes();
            protocol.allowed_extension_count = 1;
            protocol.allowed_extension_ids = [0; 32];
            protocol.allowed_extension_ids[0] = 1;
        });
        world[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&f.accounts[1].try_borrow_data().unwrap());
        world[9].key = Box::leak(Box::new(mint));
        f.accounts[9].key = Box::leak(Box::new(mint));
        f.accounts[10].key = Box::leak(Box::new(source));
        let decision = sovereign_protocol_abi::admin_approval::address(
            &f.ids.coordinator.to_bytes(),
            &mint.to_bytes(),
        )
        .unwrap();
        f.accounts[18].key = Box::leak(Box::new(Pubkey::new_from_array(decision.address)));
        f.args.requested_inventory = 100_000_000;
        f.args.min_initial_inventory_received = 99_999_223;
        f.args.base_price = base_price;
    }
    f.accounts[18] = crate::approval::tests::account(
        *f.accounts[18].key,
        solana_system_interface::program::ID,
        0,
        alloc::vec![],
        false,
    );

    let protocol = crate::decode_runtime_account::<ProtocolState>(
        &f.accounts[1],
        f.accounts[1].key,
        &f.ids.coordinator,
    )
    .unwrap();
    let terms = crate::creation_approval::prepare_creation_terms(&protocol, &f.args).unwrap();
    let name = CoordinatorPda::SovereignName {
        creator: &creator.to_bytes(),
        normalized_name_hash: &terms.name().normalized_name_hash,
    }
    .derive(&f.ids.coordinator.to_bytes())
    .unwrap();
    f.accounts[4].key = Box::leak(Box::new(Pubkey::new_from_array(name.address)));
    {
        use solana_program_pack::Pack;
        let mut data = f.accounts[10].try_borrow_mut_data().unwrap();
        let mut token =
            spl_token_2022::state::Account::unpack(&data[..spl_token_2022::state::Account::LEN])
                .unwrap();
        token.owner = creator;
        spl_token_2022::state::Account::pack(
            token,
            &mut data[..spl_token_2022::state::Account::LEN],
        )
        .unwrap();
    }
    let roles: Vec<_> = f
        .accounts
        .iter()
        .map(|account| {
            world
                .iter()
                .position(|existing| existing.key == account.key)
                .unwrap_or_else(|| {
                    let role = world.len();
                    world.push(copy(account));
                    role
                })
        })
        .collect();
    assert_eq!(world.len(), 29);
    let creation_metas: Vec<_> = f
        .accounts
        .iter()
        .map(|account| {
            json!({
                "pubkey": account.key.to_string(),
                "isSigner": account.is_signer,
                "isWritable": account.is_writable,
            })
        })
        .collect();
    let admin_roles = [1, 2, 9, 10, roles[18], 14, 15, 16];
    let admin = |name, active, revision| {
        json!({
            "name": name,
            "kind": "admin",
            "roles": admin_roles,
            "metas": admin_roles.iter().enumerate().map(|(index, role)| json!({
                "pubkey": world[*role].key.to_string(),
                "isSigner": index == 0,
                "isWritable": matches!(index, 0 | 1 | 4),
            })).collect::<Vec<_>>(),
            "data": STANDARD.encode(SetAdminTokenDecisionV1 {
                active,
                expected_revision: revision,
                reason_hash: [9; 32],
            }.encode().unwrap()),
            "rollback": false,
            "errorCode": null,
            "verify": false,
            "versioned": false,
        })
    };
    let create = |name, rollback, error_code| {
        json!({
            "name": name,
            "kind": "creation",
            "roles": roles,
            "metas": creation_metas,
            "data": STANDARD.encode(f.data()),
            "rollback": rollback,
            "errorCode": error_code,
            "verify": false,
            "versioned": false,
        })
    };
    let cases = vec![
        admin("admin-initial-denial", false, 0),
        create(
            "admin-creation-denied",
            false,
            Some(CoordinatorError::TokenApprovalInactive.code()),
        ),
        admin("admin-reactivation", true, 1),
        create("admin-creation-rollback", true, None),
        create("admin-creation-success", false, None),
        admin("admin-denial-after-creation", false, 2),
    ];
    let mut genesis = Vec::new();
    let genesis_roles = if real_mint.is_some() {
        vec![0, 1, 2, roles[2]]
    } else {
        vec![0, 1, 2, 9, roles[2], roles[10]]
    };
    for role in genesis_roles {
        let account = &world[role];
        if !genesis
            .iter()
            .any(|entry: &Value| entry["pubkey"] == account.key.to_string())
        {
            genesis.push(json!({
                "pubkey": account.key.to_string(),
                "account": stored(account),
            }));
        }
    }
    let mut fixture = json!({
        "scope": "admin-complete-v3-creation",
        "creator": creator.to_string(),
        "authority": authority.to_string(),
        "keys": world.iter().map(|account| account.key.to_string()).collect::<Vec<_>>(),
        "metas": world.iter().map(|account| json!({"pubkey": account.key.to_string()})).collect::<Vec<_>>(),
        "genesis": genesis,
        "cases": cases,
        "creationRoles": roles,
        "lookupAddresses": [],
    });
    if let Some((_, _, base_price)) = real_mint {
        fixture["realMint"] = json!(true);
        if base_price != 1 {
            fixture["realMintBasePrice"] = json!(base_price);
        }
    }
    fixture
}

#[test]
#[ignore = "exports a disposable production registry plus V3 creation validator fixture"]
fn export_validator_production_creation_fixture() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let creator = std::env::var("SOVEREIGN_TEST_CREATOR")
        .unwrap()
        .parse()
        .unwrap();
    let authority = std::env::var("SOVEREIGN_TEST_AUTHORITY")
        .unwrap()
        .parse()
        .unwrap();
    crate::approval::tests::dumpster::write_new(
        &Path::new(&directory).join("creation-fixture.json"),
        &production_creation_fixture(creator, authority),
    );
}

fn execute(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> crate::approval::tests::dumpster::ExecutionResult {
    if case["kind"] == "admin" {
        let (roles, mut infos) = crate::approval::tests::dumpster::case_accounts(world, case);
        let ids = ProgramIds {
            coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
            engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
        };
        let event = crate::admin_eligibility::tests::execute_validator_production(
            &ids,
            &mut infos,
            &crate::approval::tests::dumpster::bytes(&case["data"]),
            clock,
        )?;
        for (role, account) in roles.into_iter().zip(infos) {
            world[role] = account;
        }
        return Ok((event, None));
    }
    if case["kind"] != "creation" {
        return crate::approval::tests::production_registry::execute(world, case, clock);
    }

    let (roles, mut infos) = crate::approval::tests::dumpster::case_accounts(world, case);
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let mut event = None;
    execute_with_mode(
        &ids.coordinator,
        &ids,
        &mut infos,
        &crate::approval::tests::dumpster::bytes(&case["data"]),
        true,
        (
            || Ok(Rent::default()),
            || Ok(clock.epoch),
            || Ok(clock.clone()),
        ),
        (
            transfer,
            |instruction, accounts, seeds| allocate(&ids.coordinator, instruction, accounts, seeds),
            |instruction, accounts, seeds, engine| {
                crate::creation_funding::eligibility::engine::tests::native_engine_at_epoch(
                    &ids,
                    instruction,
                    accounts,
                    seeds,
                    engine,
                    clock.epoch,
                )
            },
            |instruction, accounts, seeds| {
                native_ownership(&ids, instruction, accounts, seeds, None)
            },
            |instruction, accounts, seeds| {
                assert!(event.replace(instruction.data.clone()).is_none());
                emit(&ids, instruction, accounts, seeds)
            },
        ),
    )?;
    for (role, account) in roles.into_iter().zip(infos) {
        world[role] = account;
    }
    Ok((event.unwrap(), None))
}

#[test]
#[ignore = "exports disposable production Admin decision and V3 creation validator fixture"]
fn export_validator_production_admin_fixture() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let creator = std::env::var("SOVEREIGN_TEST_CREATOR")
        .unwrap()
        .parse()
        .unwrap();
    let authority = std::env::var("SOVEREIGN_TEST_AUTHORITY")
        .unwrap()
        .parse()
        .unwrap();
    crate::approval::tests::dumpster::write_new(
        &Path::new(&directory).join("creation-fixture.json"),
        &production_admin_fixture(creator, authority, None),
    );
}

#[test]
#[ignore = "exports disposable production Admin creation with dynamically created mint addresses"]
fn export_validator_real_mint_admin_fixture() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let parse = |name| std::env::var(name).unwrap().parse().unwrap();
    let fixture = production_admin_fixture(
        parse("SOVEREIGN_TEST_CREATOR"),
        parse("SOVEREIGN_TEST_AUTHORITY"),
        Some((
            parse("SOVEREIGN_TEST_MINT"),
            parse("SOVEREIGN_TEST_SOURCE"),
            1_000_000,
        )),
    );
    crate::approval::tests::dumpster::write_new(
        &Path::new(&directory).join("creation-fixture.json"),
        &fixture,
    );
}

#[test]
fn real_mint_admin_fixture_rebinds_decision_and_omits_token_genesis() {
    let creator = Pubkey::new_from_array([41; 32]);
    let authority = Pubkey::new_from_array([42; 32]);
    let mint = Pubkey::new_from_array([43; 32]);
    let source = Pubkey::new_from_array([44; 32]);
    let fixture = production_admin_fixture(creator, authority, Some((mint, source, 1_000_000)));
    let keys = fixture["keys"].as_array().unwrap();
    let roles = fixture["creationRoles"].as_array().unwrap();
    let key = |role: usize| {
        keys[roles[role].as_u64().unwrap() as usize]
            .as_str()
            .unwrap()
    };
    assert_eq!(key(9), mint.to_string());
    assert_eq!(key(10), source.to_string());
    let coordinator = Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID"));
    let decision =
        sovereign_protocol_abi::admin_approval::address(&coordinator.to_bytes(), &mint.to_bytes())
            .unwrap();
    assert_eq!(
        key(18),
        Pubkey::new_from_array(decision.address).to_string()
    );
    for entry in fixture["genesis"].as_array().unwrap() {
        assert_ne!(entry["pubkey"], mint.to_string());
        assert_ne!(entry["pubkey"], source.to_string());
    }
}

#[test]
fn original_admin_fixture_keeps_genesis_order_and_mint() {
    let fixture = production_admin_fixture(
        Pubkey::new_from_array([41; 32]),
        Pubkey::new_from_array([42; 32]),
        None,
    );
    let keys = fixture["keys"].as_array().unwrap();
    let roles = fixture["creationRoles"].as_array().unwrap();
    let indices = [
        0,
        1,
        2,
        9,
        roles[2].as_u64().unwrap() as usize,
        roles[10].as_u64().unwrap() as usize,
    ];
    let expected: Vec<_> = indices.iter().map(|&index| keys[index].clone()).collect();
    let actual: Vec<_> = fixture["genesis"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["pubkey"].clone())
        .collect();
    assert_eq!(actual, expected);
    assert!(fixture.get("realMint").is_none());
}

#[test]
#[ignore = "replays actual fee-mint production Admin creation receipts against native state"]
fn verify_validator_real_mint_admin_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let keys = fixture["keys"].as_array().unwrap();
    let roles = fixture["creationRoles"].as_array().unwrap();
    let role = |index: usize| roles[index].as_u64().unwrap() as usize;
    assert_eq!(
        fixture,
        production_admin_fixture(
            fixture["creator"].as_str().unwrap().parse().unwrap(),
            fixture["authority"].as_str().unwrap().parse().unwrap(),
            Some((
                keys[role(9)].as_str().unwrap().parse().unwrap(),
                keys[role(10)].as_str().unwrap().parse().unwrap(),
                fixture["realMintBasePrice"].as_u64().unwrap_or(1),
            )),
        )
    );
    let read = |name| -> Value {
        serde_json::from_slice(&fs::read(directory.join("runtime-smoke").join(name)).unwrap())
            .unwrap()
    };
    let initialized = read("real-fee-mint-initialize.json");
    let rejected = read("real-fee-mint-incorrect-fee.json");
    let transferred = read("real-fee-mint-transfer.json");
    let first = read("admin-initial-denial.json");
    assert!(initialized["error"].is_null());
    assert!(!rejected["error"].is_null());
    assert!(transferred["error"].is_null());
    assert_eq!(initialized["after"], rejected["before"]);
    assert_eq!(rejected["after"], transferred["before"]);
    for (setup, world) in [(0, 0), (1, role(9)), (2, role(10))] {
        assert_eq!(transferred["after"][setup], first["before"][world]);
    }
    for entry in fixture["genesis"].as_array().unwrap() {
        let index = keys.iter().position(|key| key == &entry["pubkey"]).unwrap();
        if index != 0 {
            assert_eq!(first["before"][index], entry["account"]);
        } else {
            assert_eq!(initialized["before"][0], entry["account"]);
        }
    }
    assert!(initialized["before"].as_array().unwrap()[1..]
        .iter()
        .all(Value::is_null));
    crate::approval::tests::dumpster::assert_receipt_continuity(
        directory,
        &fixture,
        Some(&first["before"]),
    );
    let verified = crate::approval::tests::dumpster::replay_receipts(directory, &fixture, execute);
    assert_eq!(verified.len(), 6);
    crate::approval::tests::dumpster::write_new(
        &directory
            .join("runtime-smoke")
            .join("real-mint-admin-oracle.json"),
        &json!({
            "scope": fixture["scope"],
            "verified": verified,
            "tokenSetup": "actual validator instructions with snapshot continuity",
            "systemCpi": "native model",
            "transactionRollback": "fee-only snapshot",
        }),
    );
}

fn real_financial_world(fixture: &Value, setup: &Value) -> Vec<AccountInfo<'static>> {
    let keys = fixture["keys"].as_array().unwrap();
    let states = setup["accounts"].as_array().unwrap();
    assert_eq!(keys.len(), 29);
    assert_eq!(states.len(), keys.len());
    keys.iter()
        .zip(states)
        .map(|(key, state)| {
            crate::approval::tests::account(
                key.as_str().unwrap().parse().unwrap(),
                state["owner"].as_str().unwrap().parse().unwrap(),
                state["lamports"].as_u64().unwrap(),
                crate::approval::tests::dumpster::bytes(&state["data"]),
                state["executable"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn execute_real_financial(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> crate::approval::tests::dumpster::ExecutionResult {
    let (roles, infos) = crate::approval::tests::dumpster::case_accounts(world, case);
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let result = crate::fee_policy::execute_validator_fee_policy(
        &ids,
        &infos,
        &crate::approval::tests::dumpster::bytes(&case["data"]),
        clock,
        case["kind"] == "buy",
    )?;
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok(result)
}

fn real_financial_journey(fixture: &Value, setup: &Value) -> Value {
    use solana_program_pack::Pack;
    use sovereign_protocol_abi::instructions::{
        CoordinatorFeePolicyBuyInstruction, CoordinatorFeePolicySellInstruction,
    };
    let mut world = real_financial_world(fixture, setup);
    let clock: Clock =
        bincode::deserialize(&crate::approval::tests::dumpster::bytes(&setup["clock"])).unwrap();
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let policy = crate::fee_policy::load_fee_policy_accounts(
        &world[19],
        &world[21],
        &ids.engine,
        &ids.coordinator,
    )
    .unwrap();
    let quote = crate::transfer_fee::load_transfer_fee_with_epoch(
        &world[9],
        world[9].key,
        world[9].owner,
        || Ok(clock.epoch),
    )
    .unwrap()
    .quote();
    let buy_data = CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
        expected_revision: policy.pool.fee_policy.revision,
        gor_input: 1_000_000,
        min_tokens_out: 1,
        max_swap_fee_bps: sovereign_engine_math::MAX_SWAP_FEE_BPS,
        transfer_fee_quote: quote,
    }
    .encode()
    .unwrap();
    let make_case = |world: &[AccountInfo<'static>],
                     name: &str,
                     kind: &str,
                     roles: &[usize],
                     writable: &[usize],
                     data: &[u8]| {
        json!({
            "name": name, "kind": kind, "roles": roles,
            "metas": roles.iter().enumerate().map(|(index, role)| json!({
                "pubkey": world[*role].key.to_string(),
                "isSigner": index == 0,
                "isWritable": writable.contains(&index),
            })).collect::<Vec<_>>(),
            "data": STANDARD.encode(data), "errorCode": null, "rollback": false,
        })
    };
    let mut buy = make_case(
        &world,
        "post-denial-buy",
        "buy",
        &[0, 2, 19, 21, 9, 23, 24, 25, 10, 17, 14, 15, 16, 22],
        &[0, 2, 3, 5, 6, 7, 13],
        &buy_data,
    );
    let (_, infos) = crate::approval::tests::dumpster::case_accounts(&world, &buy);
    let expected = crate::fee_policy::validator_fee_policy_buy_expectation(
        &ids,
        &infos,
        &buy_data,
        clock.epoch,
    )
    .unwrap();
    let before = spl_token_2022::state::Account::unpack(
        &world[25].try_borrow_data().unwrap()[..spl_token_2022::state::Account::LEN],
    )
    .unwrap()
    .amount;
    let (_, returned) = execute_real_financial(&mut world, &buy, clock.clone()).unwrap();
    assert_eq!(returned.as_ref().unwrap(), &expected);
    buy["nativeExpectedEngineReturn"] = json!(STANDARD.encode(expected));
    let received = spl_token_2022::state::Account::unpack(
        &world[25].try_borrow_data().unwrap()[..spl_token_2022::state::Account::LEN],
    )
    .unwrap()
    .amount
    .checked_sub(before)
    .unwrap();
    assert!(received > 0);
    let policy = crate::fee_policy::load_fee_policy_accounts(
        &world[19],
        &world[21],
        &ids.engine,
        &ids.coordinator,
    )
    .unwrap();
    let sell_data = CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
        expected_revision: policy.pool.fee_policy.revision,
        token_input: received,
        min_gor_out: 1,
        max_swap_fee_bps: sovereign_engine_math::MAX_SWAP_FEE_BPS,
        transfer_fee_quote: quote,
    }
    .encode()
    .unwrap();
    let mut sell = make_case(
        &world,
        "post-denial-sell",
        "sell",
        &[0, 2, 19, 21, 9, 23, 24, 25, 10, 17, 15, 16, 22],
        &[0, 2, 3, 5, 6, 7, 12],
        &sell_data,
    );
    let (_, returned) = execute_real_financial(&mut world, &sell, clock.clone()).unwrap();
    sell["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    let mut buy_rollback = buy.clone();
    buy_rollback["name"] = json!("post-denial-buy-rollback");
    buy_rollback["rollback"] = json!(true);
    let mut sell_rollback = sell.clone();
    sell_rollback["name"] = json!("post-denial-sell-rollback");
    sell_rollback["rollback"] = json!(true);
    json!({
        "scope": "post-creation-financial-transactions",
        "profile": "real-fee-mint", "creator": fixture["creator"], "keys": fixture["keys"],
        "epoch": clock.epoch, "cases": [buy_rollback, buy, sell_rollback, sell],
    })
}

#[test]
#[ignore = "quotes a real-mint financial journey from the connected validator state"]
fn export_validator_real_financial_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let setup: Value =
        serde_json::from_slice(&fs::read(directory.join("real-financial-setup.json")).unwrap())
            .unwrap();
    crate::approval::tests::dumpster::write_new(
        &directory.join("financial-journey.json"),
        &real_financial_journey(&fixture, &setup),
    );
}

#[test]
#[ignore = "replays connected real-mint buy and sell receipts"]
fn verify_validator_real_financial_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let setup: Value =
        serde_json::from_slice(&fs::read(directory.join("real-financial-setup.json")).unwrap())
            .unwrap();
    let journey: Value =
        serde_json::from_slice(&fs::read(directory.join("financial-journey.json")).unwrap())
            .unwrap();
    assert_eq!(journey, real_financial_journey(&fixture, &setup));
    crate::approval::tests::dumpster::assert_receipt_continuity(
        directory,
        &journey,
        Some(&setup["accounts"]),
    );
    let verified = crate::approval::tests::dumpster::replay_receipts(
        directory,
        &journey,
        execute_real_financial,
    );
    assert_eq!(verified.len(), 4);
    crate::approval::tests::dumpster::write_new(
        &directory
            .join("runtime-smoke")
            .join("real-financial-oracle.json"),
        &json!({"verified": verified, "systemCpi": "native model", "tokenCpi": "native model"}),
    );
}

#[cfg(feature = "production-lifecycle")]
fn execute_real_claim(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> crate::approval::tests::dumpster::ExecutionResult {
    let (roles, infos) = crate::approval::tests::dumpster::case_accounts(world, case);
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let mut backend = super::claim_cpi::ClaimCpi {
        ids,
        returned: None,
        events: Vec::new(),
        corrupt_return: false,
    };
    let event = crate::fee_claim::execute_coordinator_owner_fee_claim_with(
        &ids.coordinator,
        &ids,
        &infos,
        &crate::approval::tests::dumpster::bytes(&case["data"]),
        || Ok((Rent::default(), clock)),
        &mut backend,
    )?;
    assert_eq!(backend.events, vec![event.encode_cpi().unwrap()]);
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    let (producer, returned) = backend.returned.unwrap();
    assert_eq!(producer, ids.engine);
    Ok((event.encode_cpi().unwrap(), Some(returned)))
}

#[cfg(feature = "production-lifecycle")]
fn real_claim_journey(fixture: &Value, trade: &Value) -> Value {
    use sovereign_protocol_abi::instructions::CoordinatorOwnerFeeClaimInstruction;
    let setup = json!({"accounts": trade["after"]});
    let mut world = real_financial_world(fixture, &setup);
    let clock: Clock = bincode::deserialize(&crate::approval::tests::dumpster::bytes(
        &trade["clockAfter"],
    ))
    .unwrap();
    let roles = [0, 19, 21, 23, 24, 17, 15, 16, 9, 26, 27];
    let data = CoordinatorOwnerFeeClaimInstruction::ClaimOwnerFeesV1 {}
        .encode()
        .unwrap();
    let mut claim = json!({
        "name": "real-owner-claim", "kind": "owner-claim", "roles": roles,
        "metas": roles.iter().enumerate().map(|(index, role)| json!({
            "pubkey": world[*role].key.to_string(),
            "isSigner": index == 0,
            "isWritable": matches!(index, 0..=3),
        })).collect::<Vec<_>>(),
        "data": STANDARD.encode(data), "rollback": false, "errorCode": null,
        "feePayerRole": 0, "epoch": clock.epoch,
    });
    let before = world[23].lamports();
    let (_, returned) = execute_real_claim(&mut world, &claim, clock.clone()).unwrap();
    assert!(
        world[23].lamports() < before,
        "trade must accrue claimable fees"
    );
    claim["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    let mut rollback = claim.clone();
    rollback["name"] = json!("real-owner-claim-rollback");
    rollback["rollback"] = json!(true);
    let mut empty = claim.clone();
    empty["name"] = json!("real-owner-claim-empty");
    let (_, returned) = execute_real_claim(&mut world, &empty, clock.clone()).unwrap();
    empty["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    json!({
        "scope": "real-mint-owner-claim-transactions", "profile": "real-fee-mint",
        "creator": fixture["creator"], "authority": fixture["authority"], "keys": fixture["keys"],
        "epoch": clock.epoch, "cases": [rollback, claim, empty],
    })
}

#[cfg(feature = "production-lifecycle")]
#[test]
#[ignore = "quotes owner claims from the connected real-mint trading state"]
fn export_validator_real_owner_claim_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let trade: Value = serde_json::from_slice(
        &fs::read(directory.join("runtime-smoke/post-denial-sell.json")).unwrap(),
    )
    .unwrap();
    crate::approval::tests::dumpster::write_new(
        &directory.join("real-owner-claim-journey.json"),
        &real_claim_journey(&fixture, &trade),
    );
}

#[cfg(feature = "production-lifecycle")]
#[test]
#[ignore = "replays connected real-mint owner claim receipts"]
fn verify_validator_real_owner_claim_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let read = |name| -> Value {
        serde_json::from_slice(&fs::read(directory.join(name)).unwrap()).unwrap()
    };
    let fixture = read("creation-fixture.json");
    let trade = read("runtime-smoke/post-denial-sell.json");
    let journey = read("real-owner-claim-journey.json");
    assert_eq!(journey, real_claim_journey(&fixture, &trade));
    crate::approval::tests::dumpster::assert_receipt_continuity(
        directory,
        &journey,
        Some(&trade["after"]),
    );
    let verified =
        crate::approval::tests::dumpster::replay_receipts(directory, &journey, execute_real_claim);
    assert_eq!(verified.len(), 3);
    crate::approval::tests::dumpster::write_new(
        &directory.join("runtime-smoke/real-owner-claim-oracle.json"),
        &json!({"verified": verified, "engineCpi": "native model", "eventCpi": "native model"}),
    );
}

#[test]
#[ignore = "replays isolated production Admin decision and creation receipts against native state"]
fn verify_validator_production_admin_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(
        fixture,
        production_admin_fixture(
            fixture["creator"].as_str().unwrap().parse().unwrap(),
            fixture["authority"].as_str().unwrap().parse().unwrap(),
            None,
        )
    );
    assert_eq!(fixture["cases"].as_array().unwrap().len(), 6);
    crate::approval::tests::dumpster::assert_receipt_continuity(directory, &fixture, None);
    let verified = crate::approval::tests::dumpster::replay_receipts(directory, &fixture, execute);
    assert_eq!(verified.len(), 6);
    crate::approval::tests::dumpster::write_new(
        &directory
            .join("runtime-smoke")
            .join("production-admin-oracle.json"),
        &json!({
            "scope": fixture["scope"],
            "verified": verified,
            "systemCpi": "native model",
            "transactionRollback": "fee-only snapshot",
        }),
    );
}

#[test]
#[ignore = "replays isolated production verifier and creation receipts against native state"]
fn verify_validator_production_creation_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(
        fixture,
        production_creation_fixture(
            fixture["creator"].as_str().unwrap().parse().unwrap(),
            fixture["authority"].as_str().unwrap().parse().unwrap(),
        )
    );
    let runtime_smoke = directory.join("runtime-smoke");
    let lookup_create: Value =
        serde_json::from_slice(&fs::read(runtime_smoke.join("lookup-create-extend.json")).unwrap())
            .unwrap();
    let lookup_freeze: Value =
        serde_json::from_slice(&fs::read(runtime_smoke.join("lookup-freeze.json")).unwrap())
            .unwrap();
    assert!(lookup_create["error"].is_null());
    assert!(lookup_freeze["error"].is_null());
    assert_eq!(
        lookup_create["after"]["accounts"], lookup_freeze["before"]["accounts"],
        "lookup-table setup continuity"
    );
    assert_eq!(
        lookup_create["before"]["programs"],
        lookup_create["after"]["programs"]
    );
    assert_eq!(
        lookup_freeze["before"]["programs"],
        lookup_freeze["after"]["programs"]
    );
    for entry in fixture["genesis"].as_array().unwrap() {
        let role = fixture["keys"]
            .as_array()
            .unwrap()
            .iter()
            .position(|key| key == &entry["pubkey"])
            .unwrap();
        assert_eq!(
            lookup_create["before"]["accounts"][role], entry["account"],
            "lookup setup genesis"
        );
    }
    crate::approval::tests::dumpster::assert_receipt_continuity(
        directory,
        &fixture,
        Some(&lookup_freeze["after"]["accounts"]),
    );
    let verified = crate::approval::tests::dumpster::replay_receipts(directory, &fixture, execute);
    assert_eq!(verified.len(), 16);
    crate::approval::tests::dumpster::write_new(
        &directory
            .join("runtime-smoke")
            .join("production-creation-oracle.json"),
        &json!({
            "scope": fixture["scope"],
            "verified": verified,
            "verifierModel": "native production verifier proof",
            "systemCpi": "native model",
            "engineCpi": "native model",
            "accountRollback": "fee-only snapshot",
        }),
    );
}
