use super::super::claim_cpi::ClaimCpi;
use super::*;
use sovereign_protocol_abi::instructions::CoordinatorFeePolicyInstruction;

fn update_data(world: &[AccountInfo<'static>]) -> Vec<u8> {
    let ids = registry::ids();
    let loaded = crate::fee_policy::load_fee_policy_accounts(
        &world[19],
        &world[21],
        &ids.engine,
        &ids.coordinator,
    )
    .unwrap();
    let mut policy = loaded.sovereign.fee_policy.clone();
    let expected_revision = policy.revision;
    policy.revision = expected_revision.checked_add(1).unwrap();
    policy.sell_fee_bps = if policy.sell_fee_bps == 10 { 20 } else { 10 };
    CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
        expected_revision,
        policy,
    }
    .encode()
    .unwrap()
}

fn update_case(
    world: &[AccountInfo<'static>],
    name: &str,
    actor: usize,
    data: &[u8],
    rollback: bool,
    error_code: Option<u32>,
    stale: bool,
) -> Value {
    let roles = [actor, 2, 19, 21, 23, 24, 17, 15, 16, 9, 26, 27];
    let metas: Vec<_> = roles
        .iter()
        .enumerate()
        .map(|(i, role)| {
            json!({
                "pubkey":world[*role].key.to_string(),
                "isSigner":i == 0,
                "isWritable":matches!(i, 2 | 3 | 10),
            })
        })
        .collect();
    json!({
        "name":name, "kind":"policy-update", "roles":roles, "metas":metas,
        "data":STANDARD.encode(data), "rollback":rollback, "errorCode":error_code,
        "errorKind":if stale { Some("stale-policy") } else { None },
        "feePayerRole":if actor == 0 { 1 } else { 0 },
    })
}

fn execute_update(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> registry::ExecutionResult {
    let (roles, infos) = registry::case_accounts(world, case);
    let mut valid_infos = infos.clone();
    valid_infos[0] = world[0].clone();
    valid_infos[0].is_signer = true;
    valid_infos[0].is_writable = false;
    let result = crate::fee_policy::execute_validator_policy_update(
        &registry::ids(),
        &infos,
        &valid_infos,
        &update_data(world),
        &bytes(&case["data"]),
        clock,
    )?;
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok(result)
}

fn journey(creation: &Value) -> Value {
    let mut world = financial_world(creation);
    let data = update_data(&world);
    let unauthorized = update_case(
        &world,
        "policy-unauthorized",
        1,
        &data,
        false,
        Some(CoordinatorError::UnauthorizedAuthority.code()),
        false,
    );
    let rollback = update_case(&world, "policy-rollback", 0, &data, true, None, false);
    let mut success = update_case(&world, "policy-update", 0, &data, false, None, false);
    let before: Vec<_> = world.iter().map(stored).collect();
    assert_eq!(
        execute_update(&mut world, &unauthorized, clock()),
        Err(RuntimeError::Coordinator(
            CoordinatorError::UnauthorizedAuthority
        ))
    );
    assert_eq!(world.iter().map(stored).collect::<Vec<_>>(), before);
    let (_, returned) = execute_update(&mut world, &success, clock()).unwrap();
    let returned = STANDARD.encode(returned.unwrap());
    success["nativeExpectedEngineReturn"] = json!(returned);
    let mut rollback = rollback;
    rollback["nativeExpectedEngineReturn"] = success["nativeExpectedEngineReturn"].clone();
    let stale = update_case(&world, "policy-stale", 0, &data, false, None, true);
    let updated: Vec<_> = world.iter().map(stored).collect();
    assert_eq!(
        execute_update(&mut world, &stale, clock()),
        Err(RuntimeError::FeePolicyRevisionMismatch)
    );
    assert_eq!(world.iter().map(stored).collect::<Vec<_>>(), updated);
    json!({
        "scope":"post-creation-management-transactions", "profile":creation["profile"],
        "creator":creation["creator"], "authority":creation["authority"], "keys":creation["keys"],
        "cases":[unauthorized, rollback, success, stale],
    })
}

fn post_policy_journey(creation: &Value) -> Value {
    let mut spec = journey(creation);
    let mut world = financial_world(creation);
    let update = &spec["cases"][2];
    execute_update(&mut world, update, clock()).unwrap();
    let mut trades = financial_round_trip(creation, &mut world, 0, financial_gor_input(creation));
    for case in &mut trades {
        case["name"] = json!(case["name"]
            .as_str()
            .unwrap()
            .replace("post-denial", "post-policy"));
        case["feePayerRole"] = json!(0);
    }
    spec["scope"] = json!("post-policy-financial-transactions");
    spec["epoch"] = json!(0);
    spec["cases"].as_array_mut().unwrap().extend(trades);
    spec
}

fn execute_post_policy(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> registry::ExecutionResult {
    match case["kind"].as_str() {
        Some("policy-update") => execute_update(world, case, clock),
        Some("owner-claim") => execute_owner_claim(world, case, clock),
        Some("buy" | "sell") => execute_financial(world, case, clock),
        _ => panic!("Unknown post-policy case"),
    }
}

fn execute_owner_claim(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> registry::ExecutionResult {
    let (roles, infos) = registry::case_accounts(world, case);
    let ids = registry::ids();
    let mut backend = ClaimCpi {
        ids,
        returned: None,
        events: Vec::new(),
        corrupt_return: false,
    };
    let event = crate::fee_claim::execute_coordinator_owner_fee_claim_with(
        &ids.coordinator,
        &ids,
        &infos,
        &bytes(&case["data"]),
        || Ok((solana_sysvar::rent::Rent::default(), clock)),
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

fn owner_claim_journey(creation: &Value) -> Value {
    use sovereign_protocol_abi::instructions::CoordinatorOwnerFeeClaimInstruction;
    let mut spec = post_policy_journey(creation);
    let mut world = financial_world(creation);
    for case in spec["cases"].as_array().unwrap() {
        let before: Vec<_> = world.iter().map(copy).collect();
        let result = execute_post_policy(
            &mut world,
            case,
            Clock {
                epoch: 0,
                ..clock()
            },
        );
        if case["errorCode"].is_null() && case["errorKind"].is_null() {
            result.unwrap();
        } else {
            assert!(result.is_err());
        }
        if case["rollback"] == true {
            world = before;
        }
    }
    let roles = [0, 19, 21, 23, 24, 17, 15, 16, 9, 26, 27];
    let metas: Vec<_> = roles
        .iter()
        .enumerate()
        .map(|(index, role)| {
            json!({
                "pubkey":world[*role].key.to_string(),
                "isSigner":index == 0,
                "isWritable":matches!(index, 0..=3),
            })
        })
        .collect();
    let data = CoordinatorOwnerFeeClaimInstruction::ClaimOwnerFeesV1 {}
        .encode()
        .unwrap();
    let mut claim = json!({
        "name":"owner-claim", "kind":"owner-claim", "roles":roles, "metas":metas,
        "data":STANDARD.encode(data), "rollback":false, "errorCode":null, "feePayerRole":0,
    });
    let (_, returned) = execute_owner_claim(
        &mut world,
        &claim,
        Clock {
            epoch: 0,
            ..clock()
        },
    )
    .unwrap();
    claim["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    let mut rollback = claim.clone();
    rollback["name"] = json!("owner-claim-rollback");
    rollback["rollback"] = json!(true);
    let mut empty = claim.clone();
    empty["name"] = json!("owner-claim-empty");
    let (_, returned) = execute_owner_claim(
        &mut world,
        &empty,
        Clock {
            epoch: 0,
            ..clock()
        },
    )
    .unwrap();
    empty["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    spec["scope"] = json!("post-policy-owner-claim-transactions");
    spec["cases"]
        .as_array_mut()
        .unwrap()
        .extend([rollback, claim, empty]);
    spec
}

#[test]
fn management_journey_native_oracle() {
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        for source in [
            CreationEligibilitySourceV1::Dumpster,
            CreationEligibilitySourceV1::Admin,
        ] {
            let (_, creation) = inputs_with_source(
                Pubkey::new_from_array([81; 32]),
                Pubkey::new_from_array([82; 32]),
                profile,
                true,
                source,
            );
            let spec = journey(&creation);
            assert_eq!(spec["cases"].as_array().unwrap().len(), 4);
        }
    }
}

#[test]
fn post_policy_journey_native_oracle() {
    use sovereign_protocol_abi::instructions::{
        CoordinatorFeePolicyBuyInstruction, CoordinatorFeePolicySellInstruction,
    };
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        for source in [
            CreationEligibilitySourceV1::Dumpster,
            CreationEligibilitySourceV1::Admin,
        ] {
            let (_, creation) = inputs_with_source(
                Pubkey::new_from_array([81; 32]),
                Pubkey::new_from_array([82; 32]),
                profile,
                true,
                source,
            );
            let spec = post_policy_journey(&creation);
            let cases = spec["cases"].as_array().unwrap();
            assert_eq!(cases.len(), 8);
            let CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
                expected_revision: buy_revision,
                ..
            } = CoordinatorFeePolicyBuyInstruction::decode(&bytes(&cases[5]["data"])).unwrap();
            let CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
                expected_revision: sell_revision,
                ..
            } = CoordinatorFeePolicySellInstruction::decode(&bytes(&cases[7]["data"])).unwrap();
            assert_eq!((buy_revision, sell_revision), (1, 1));
            let mut world = financial_world(&creation);
            for case in cases {
                let before: Vec<_> = world.iter().map(copy).collect();
                let result = execute_post_policy(
                    &mut world,
                    case,
                    Clock {
                        epoch: 0,
                        ..clock()
                    },
                );
                if case["errorCode"].is_null() && case["errorKind"].is_null() {
                    let (_, returned) = result.unwrap();
                    assert_eq!(
                        STANDARD.encode(returned.unwrap()),
                        case["nativeExpectedEngineReturn"]
                    );
                } else {
                    let expected = if case["errorKind"] == "stale-policy" {
                        RuntimeError::FeePolicyRevisionMismatch
                    } else {
                        RuntimeError::Coordinator(CoordinatorError::UnauthorizedAuthority)
                    };
                    assert_eq!(result, Err(expected));
                    assert_eq!(
                        world.iter().map(stored).collect::<Vec<_>>(),
                        before.iter().map(stored).collect::<Vec<_>>()
                    );
                }
                if case["rollback"] == true
                    || !case["errorCode"].is_null()
                    || !case["errorKind"].is_null()
                {
                    world = before;
                }
            }
            let ids = registry::ids();
            let loaded = crate::fee_policy::load_fee_policy_accounts(
                &world[19],
                &world[21],
                &ids.engine,
                &ids.coordinator,
            )
            .unwrap();
            assert_eq!(loaded.pool.fee_policy.revision, 1);
            assert_eq!(loaded.pool.fee_policy.sell_fee_bps, 20);
            assert!(loaded.pool.cumulative_creator_fees_accrued > 0);
        }
    }
}

#[test]
fn fee_claim_plan_preserves_principal_and_rent_after_trading() {
    use sovereign_protocol_abi::accounts::{EngineState, GorVault, VaultState};
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        let (_, creation) = inputs_with_source(
            Pubkey::new_from_array([81; 32]),
            Pubkey::new_from_array([82; 32]),
            profile,
            true,
            CreationEligibilitySourceV1::Admin,
        );
        let mut world = financial_world(&creation);
        financial_round_trip(&creation, &mut world, 0, financial_gor_input(&creation));
        let ids = registry::ids();
        let loaded = crate::fee_policy::load_fee_policy_accounts(
            &world[19],
            &world[21],
            &ids.engine,
            &ids.coordinator,
        )
        .unwrap();
        let pool = loaded.pool;
        let vault: GorVault =
            crate::decode_runtime_account(&world[23], world[23].key, &ids.engine).unwrap();
        let balance = world[23].lamports();
        let rent = solana_sysvar::rent::Rent::default().minimum_balance(GorVault::LEN);
        let claim = crate::fee_claim::plan_fee_claim(&pool, &vault, balance, rent, 1_000).unwrap();
        assert!(claim.amount > 0);
        assert_eq!(claim.amount, pool.unclaimed_creator_fees);
        assert_eq!(claim.vault_lamports_after, balance - claim.amount);
        assert_eq!(claim.recipient_lamports_after, 1_000 + claim.amount);
        assert!(claim.vault_lamports_after >= rent + pool.principal_gor_reserve);
        assert_eq!(
            claim.cumulative_claimed_after,
            pool.cumulative_creator_fees_accrued
        );

        let mut claimed = pool.clone();
        let mut empty_vault = vault.clone();
        claimed.unclaimed_creator_fees = 0;
        claimed.cumulative_creator_fees_claimed = claim.cumulative_claimed_after;
        empty_vault.accounted_creator_fees = 0;
        claimed.pool_state = EngineState::Paused;
        assert_eq!(
            crate::fee_claim::plan_fee_claim(
                &claimed,
                &empty_vault,
                claim.vault_lamports_after,
                rent,
                claim.recipient_lamports_after,
            )
            .unwrap()
            .amount,
            0
        );

        assert_eq!(
            crate::fee_claim::plan_fee_claim(
                &pool,
                &vault,
                rent + pool.principal_gor_reserve,
                rent,
                0
            ),
            Err(RuntimeError::GorVaultInsolvent)
        );
        assert!(crate::fee_claim::plan_fee_claim(&pool, &vault, balance, rent, u64::MAX).is_err());
        empty_vault.accounted_creator_fees = 1;
        assert_eq!(
            crate::fee_claim::plan_fee_claim(&claimed, &empty_vault, balance, rent, 0),
            Err(RuntimeError::VaultAccountingMismatch)
        );
        empty_vault.vault_state = VaultState::Drained;
        assert_eq!(
            crate::fee_claim::plan_fee_claim(&claimed, &empty_vault, balance, rent, 0),
            Err(RuntimeError::AccountRelationship)
        );
    }
}

#[test]
fn owner_fee_claim_engine_authenticates_and_preserves_reserves() {
    use sovereign_protocol_abi::{
        instructions::EngineOwnerFeeClaimInstruction,
        return_data::{decode_engine_return, ClaimCreatorFees, RuntimeReturn},
    };
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        let (_, creation) = inputs_with_source(
            Pubkey::new_from_array([81; 32]),
            Pubkey::new_from_array([82; 32]),
            profile,
            true,
            CreationEligibilitySourceV1::Admin,
        );
        let mut world = financial_world(&creation);
        financial_round_trip(&creation, &mut world, 0, financial_gor_input(&creation));
        let ids = registry::ids();
        let make_accounts = |actor: usize| {
            [19, 21, 23, 24, actor, 9, 26, 27]
                .iter()
                .enumerate()
                .map(|(index, role)| {
                    let mut account = world[*role].clone();
                    account.is_signer = matches!(index, 0 | 4);
                    account.is_writable = matches!(index, 1 | 2 | 4);
                    account
                })
                .collect::<Vec<_>>()
        };
        let data = EngineOwnerFeeClaimInstruction::ClaimOwnerFeesV1 {}
            .encode()
            .unwrap();
        let accounts = make_accounts(0);
        let before: Vec<_> = world.iter().map(stored).collect();
        let mut unauthorized = make_accounts(1);
        assert!(crate::fee_claim::execute_engine_owner_fee_claim_with(
            &ids.engine,
            &ids,
            &unauthorized,
            &data,
            || Ok(solana_sysvar::rent::Rent::default()),
            |_| {},
        )
        .is_err());
        assert_eq!(world.iter().map(stored).collect::<Vec<_>>(), before);
        unauthorized = accounts.clone();
        unauthorized[0].is_signer = false;
        assert!(crate::fee_claim::execute_engine_owner_fee_claim_with(
            &ids.engine,
            &ids,
            &unauthorized,
            &data,
            || Ok(solana_sysvar::rent::Rent::default()),
            |_| {},
        )
        .is_err());
        assert_eq!(world.iter().map(stored).collect::<Vec<_>>(), before);
        let loaded = crate::fee_policy::load_fee_policy_accounts(
            &world[19],
            &world[21],
            &ids.engine,
            &ids.coordinator,
        )
        .unwrap();
        let principal = loaded.pool.principal_gor_reserve;
        let fee = loaded.pool.unclaimed_creator_fees;
        assert!(fee > 0);
        let payer_before = world[0].lamports();
        let vault_before = world[23].lamports();
        let mut returned = Vec::new();
        let result = crate::fee_claim::execute_engine_owner_fee_claim_with(
            &ids.engine,
            &ids,
            &accounts,
            &data,
            || Ok(solana_sysvar::rent::Rent::default()),
            |bytes| returned.extend_from_slice(bytes),
        )
        .unwrap();
        assert_eq!(result.amount_claimed, fee);
        assert_eq!(world[0].lamports(), payer_before + fee);
        assert_eq!(world[23].lamports(), vault_before - fee);
        assert_eq!(result.snapshot.principal_gor_reserve, principal);
        let engine = ids.engine.to_bytes();
        assert_eq!(
            decode_engine_return::<ClaimCreatorFees>(
                Some(RuntimeReturn {
                    program: &engine,
                    data: &returned
                }),
                &engine,
                &world[19].key.to_bytes(),
                &world[21].key.to_bytes(),
            )
            .unwrap(),
            result,
        );
        let again = crate::fee_claim::execute_engine_owner_fee_claim_with(
            &ids.engine,
            &ids,
            &accounts,
            &data,
            || Ok(solana_sysvar::rent::Rent::default()),
            |_| {},
        )
        .unwrap();
        assert_eq!(again.amount_claimed, 0);
        assert_eq!(world[0].lamports(), payer_before + fee);
        assert_eq!(world[23].lamports(), vault_before - fee);
    }
}

#[test]
fn owner_fee_claim_coordinator_reconciles_engine_and_event() {
    use sovereign_protocol_abi::instructions::CoordinatorOwnerFeeClaimInstruction;
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        let (_, creation) = inputs_with_source(
            Pubkey::new_from_array([81; 32]),
            Pubkey::new_from_array([82; 32]),
            profile,
            true,
            CreationEligibilitySourceV1::Admin,
        );
        let mut world = financial_world(&creation);
        financial_round_trip(&creation, &mut world, 0, financial_gor_input(&creation));
        let ids = registry::ids();
        let accounts_for = |actor: usize| {
            [actor, 19, 21, 23, 24, 17, 15, 16, 9, 26, 27]
                .iter()
                .enumerate()
                .map(|(index, role)| {
                    let mut account = world[*role].clone();
                    account.is_signer = index == 0;
                    account.is_writable = matches!(index, 0..=3);
                    account
                })
                .collect::<Vec<_>>()
        };
        let data = CoordinatorOwnerFeeClaimInstruction::ClaimOwnerFeesV1 {}
            .encode()
            .unwrap();
        let mut backend = ClaimCpi {
            ids,
            returned: None,
            events: Vec::new(),
            corrupt_return: false,
        };
        let before: Vec<_> = world.iter().map(stored).collect();
        assert!(crate::fee_claim::execute_coordinator_owner_fee_claim_with(
            &ids.coordinator,
            &ids,
            &accounts_for(1),
            &data,
            || Ok((solana_sysvar::rent::Rent::default(), clock())),
            &mut backend,
        )
        .is_err());
        assert!(backend.events.is_empty());
        assert_eq!(world.iter().map(stored).collect::<Vec<_>>(), before);
        let loaded = crate::fee_policy::load_fee_policy_accounts(
            &world[19],
            &world[21],
            &ids.engine,
            &ids.coordinator,
        )
        .unwrap();
        let fees = loaded.pool.unclaimed_creator_fees;
        assert!(fees > 0);
        let creator_before = world[0].lamports();
        let event = crate::fee_claim::execute_coordinator_owner_fee_claim_with(
            &ids.coordinator,
            &ids,
            &accounts_for(0),
            &data,
            || Ok((solana_sysvar::rent::Rent::default(), clock())),
            &mut backend,
        )
        .unwrap();
        assert_eq!(event.amount_claimed, fees);
        assert_eq!(world[0].lamports(), creator_before + fees);
        assert_eq!(backend.events, vec![event.encode_cpi().unwrap()]);
        assert_eq!(event.header.sequence, loaded.sovereign.event_sequence + 1);
        let isolated: Vec<_> = world.iter().map(copy).collect();
        let fault_accounts: Vec<_> = [0, 19, 21, 23, 24, 17, 15, 16, 9, 26, 27]
            .iter()
            .enumerate()
            .map(|(index, role)| {
                let mut account = isolated[*role].clone();
                account.is_signer = index == 0;
                account.is_writable = matches!(index, 0..=3);
                account
            })
            .collect();
        let mut fault = ClaimCpi {
            ids,
            returned: None,
            events: Vec::new(),
            corrupt_return: true,
        };
        assert!(crate::fee_claim::execute_coordinator_owner_fee_claim_with(
            &ids.coordinator,
            &ids,
            &fault_accounts,
            &data,
            || Ok((solana_sysvar::rent::Rent::default(), clock())),
            &mut fault,
        )
        .is_err());
        assert!(fault.events.is_empty());
    }
}

#[test]
fn owner_claim_journey_native_oracle() {
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        let (_, creation) = inputs_with_source(
            Pubkey::new_from_array([81; 32]),
            Pubkey::new_from_array([82; 32]),
            profile,
            true,
            CreationEligibilitySourceV1::Admin,
        );
        let spec = owner_claim_journey(&creation);
        assert_eq!(spec["cases"].as_array().unwrap().len(), 11);
        let mut world = financial_world(&creation);
        for case in spec["cases"].as_array().unwrap() {
            let before: Vec<_> = world.iter().map(copy).collect();
            let result = execute_post_policy(
                &mut world,
                case,
                Clock {
                    epoch: 0,
                    ..clock()
                },
            );
            if case["errorCode"].is_null() && case["errorKind"].is_null() {
                let (_, returned) = result.unwrap();
                assert_eq!(
                    STANDARD.encode(returned.unwrap()),
                    case["nativeExpectedEngineReturn"]
                );
            } else {
                assert!(result.is_err());
            }
            if case["rollback"] == true {
                world = before;
            }
        }
        let ids = registry::ids();
        let loaded = crate::fee_policy::load_fee_policy_accounts(
            &world[19],
            &world[21],
            &ids.engine,
            &ids.coordinator,
        )
        .unwrap();
        assert_eq!(loaded.pool.unclaimed_creator_fees, 0);
        assert!(loaded.pool.cumulative_creator_fees_claimed > 0);
    }
}

#[test]
#[ignore = "exports an isolated post-trade owner-claim journey"]
fn export_validator_owner_claim_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    write_new(
        &directory.join("owner-claim-journey.json"),
        &owner_claim_journey(&creation),
    );
}

#[test]
#[ignore = "replays isolated post-trade owner-claim receipts"]
fn verify_validator_owner_claim_journey_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let mut spec: Value =
        serde_json::from_slice(&fs::read(directory.join("owner-claim-journey.json")).unwrap())
            .unwrap();
    assert_eq!(spec, owner_claim_journey(&creation));
    let cases = spec["cases"].as_array_mut().unwrap();
    let completed = cases
        .iter()
        .take_while(|case| {
            directory
                .join("runtime-smoke")
                .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
                .exists()
        })
        .count();
    assert!(completed > 0, "No submitted receipts to replay");
    for case in &cases[completed..] {
        assert!(!directory
            .join("runtime-smoke")
            .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
            .exists());
    }
    let complete = completed == cases.len();
    cases.truncate(completed);
    let verified = registry::replay_receipts(directory, &spec, execute_post_policy);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("owner-claim-journey-oracle.json"),
        &json!({"scope":spec["scope"], "verified":verified, "complete":complete}),
    );
}

#[test]
#[ignore = "exports management cases for isolated validator submission"]
fn export_validator_management_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    write_new(
        &directory.join("management-journey.json"),
        &journey(&creation),
    );
}

#[test]
#[ignore = "exports management and post-update trade cases for isolated submission"]
fn export_validator_post_policy_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    write_new(
        &directory.join("post-policy-journey.json"),
        &post_policy_journey(&creation),
    );
}

#[test]
#[ignore = "replays management and post-update trade receipts"]
fn verify_validator_post_policy_journey_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let mut spec: Value =
        serde_json::from_slice(&fs::read(directory.join("post-policy-journey.json")).unwrap())
            .unwrap();
    assert_eq!(spec, post_policy_journey(&creation));
    let cases = spec["cases"].as_array_mut().unwrap();
    let completed = cases
        .iter()
        .take_while(|case| {
            directory
                .join("runtime-smoke")
                .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
                .exists()
        })
        .count();
    assert!(completed > 0, "No submitted receipts to replay");
    for case in &cases[completed..] {
        assert!(!directory
            .join("runtime-smoke")
            .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
            .exists());
    }
    let complete = completed == cases.len();
    cases.truncate(completed);
    let verified = registry::replay_receipts(directory, &spec, execute_post_policy);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("post-policy-journey-oracle.json"),
        &json!({"scope":spec["scope"], "verified":verified, "complete":complete}),
    );
}

#[test]
#[ignore = "replays management receipts with exact native accounts, events and returns"]
fn verify_validator_management_journey_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let mut spec: Value =
        serde_json::from_slice(&fs::read(directory.join("management-journey.json")).unwrap())
            .unwrap();
    assert_eq!(spec, journey(&creation));
    let cases = spec["cases"].as_array_mut().unwrap();
    let completed = cases
        .iter()
        .take_while(|case| {
            directory
                .join("runtime-smoke")
                .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
                .exists()
        })
        .count();
    assert!(completed > 0, "No submitted management receipts to replay");
    for case in &cases[completed..] {
        assert!(!directory
            .join("runtime-smoke")
            .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
            .exists());
    }
    let complete = completed == cases.len();
    cases.truncate(completed);
    let verified = registry::replay_receipts(directory, &spec, execute_update);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("management-journey-oracle.json"),
        &json!({"scope":spec["scope"], "verified":verified, "complete":complete}),
    );
}
