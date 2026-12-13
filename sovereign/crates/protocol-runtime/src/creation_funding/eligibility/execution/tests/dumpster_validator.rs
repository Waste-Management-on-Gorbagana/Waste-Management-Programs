extern crate std;

use super::*;
use crate::approval::tests::dumpster as registry;
use alloc::string::ToString;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use registry::{bytes, stored, write_new};
use serde_json::{json, Value};
use sovereign_protocol_abi::{
    admin_approval::SetAdminTokenDecisionV1, creation_eligibility::CreationEligibilitySourceV1,
};
use std::{fs, path::Path};

#[cfg(feature = "eligibility-management-sbf-fixture")]
mod management;
#[cfg(feature = "eligibility-management-sbf-fixture")]
mod owner_lifecycle_replay;

const SCOPE: &str = "dumpster-complete-v3-creation";
const ADMIN_SCOPE: &str = "admin-complete-v3-creation";

fn source_from_spec(spec: &Value) -> CreationEligibilitySourceV1 {
    match spec["scope"].as_str().unwrap() {
        SCOPE => CreationEligibilitySourceV1::Dumpster,
        ADMIN_SCOPE => CreationEligibilitySourceV1::Admin,
        other => panic!("unsupported creation scope: {other}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Profile {
    Recorded,
    MaximumDisplay,
    MaximumMint,
    MaximumMintCappedFee,
    MaximumMintFeeTransition,
    MaximumMintPartialFill,
}

impl Profile {
    fn parse(name: &str) -> Self {
        match name {
            "recorded" => Self::Recorded,
            "maximum-display" => Self::MaximumDisplay,
            "maximum-mint" => Self::MaximumMint,
            "maximum-mint-capped-fee" => Self::MaximumMintCappedFee,
            "maximum-mint-fee-transition" => Self::MaximumMintFeeTransition,
            "maximum-mint-partial-fill" => Self::MaximumMintPartialFill,
            _ => panic!("unsupported Dumpster creation profile: {name}"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::MaximumDisplay => "maximum-display",
            Self::MaximumMint => "maximum-mint",
            Self::MaximumMintCappedFee => "maximum-mint-capped-fee",
            Self::MaximumMintFeeTransition => "maximum-mint-fee-transition",
            Self::MaximumMintPartialFill => "maximum-mint-partial-fill",
        }
    }

    fn apply(self, f: &mut Fixture) {
        if self == Self::Recorded {
            return;
        }
        f.args.display_name.len = 32;
        f.args.display_name.bytes = *b"ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
        f.args.image_uri.len = 200;
        f.args.image_uri.bytes.fill(b'x');
        let prefix = b"https://example.invalid/";
        f.args.image_uri.bytes[..prefix.len()].copy_from_slice(prefix);
        if self == Self::MaximumDisplay {
            return;
        }
        use solana_program_pack::Pack;
        use spl_token_2022::{
            extension::{
                transfer_fee::{TransferFeeAmount, TransferFeeConfig},
                BaseStateWithExtensionsMut, StateWithExtensionsMut,
            },
            state::Mint,
        };
        crate::creation_funding::eligibility::tests::set_maximum_metadata(f);
        let mut mint = f.accounts[9].try_borrow_mut_data().unwrap();
        let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut mint).unwrap();
        let config = state.get_extension_mut::<TransferFeeConfig>().unwrap();
        let cap = if matches!(
            self,
            Self::MaximumMintCappedFee
                | Self::MaximumMintFeeTransition
                | Self::MaximumMintPartialFill
        ) {
            777
        } else {
            0
        };
        for fee in [
            &mut config.older_transfer_fee,
            &mut config.newer_transfer_fee,
        ] {
            fee.transfer_fee_basis_points = 100.into();
            fee.maximum_fee = cap.into();
        }
        if self == Self::MaximumMintFeeTransition {
            config.older_transfer_fee.epoch = 0.into();
            config.newer_transfer_fee.epoch = 1.into();
            config.newer_transfer_fee.transfer_fee_basis_points = 250.into();
            config.newer_transfer_fee.maximum_fee = 1777.into();
        }
        let base =
            Account::unpack(&f.accounts[10].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
        let fee_fixture = fixture(2);
        let mut bytes = fee_fixture.accounts[10].try_borrow_data().unwrap().to_vec();
        let mut state = StateWithExtensionsMut::<Account>::unpack(&mut bytes).unwrap();
        state.base = base;
        state.pack_base();
        state
            .get_extension_mut::<TransferFeeAmount>()
            .unwrap()
            .withheld_amount = 0.into();
        *f.accounts[10].try_borrow_mut_data().unwrap() = Box::leak(bytes.into_boxed_slice());
    }
}

fn inputs_with_financial_trader(
    creator: Pubkey,
    authority: Pubkey,
    profile: Profile,
    financial_probe: bool,
) -> (Vec<AccountInfo<'static>>, Value) {
    inputs_with_source(
        creator,
        authority,
        profile,
        financial_probe,
        CreationEligibilitySourceV1::Dumpster,
    )
}

fn inputs_with_source(
    creator: Pubkey,
    authority: Pubkey,
    profile: Profile,
    financial_probe: bool,
    source: CreationEligibilitySourceV1,
) -> (Vec<AccountInfo<'static>>, Value) {
    let admin_source = source == CreationEligibilitySourceV1::Admin;
    let mut f = fixture(3);
    profile.apply(&mut f);
    validator::rebind_creator(&mut f, creator);
    f.change::<ProtocolState>(1, |p| p.authority = authority.to_bytes());
    if financial_probe {
        f.change::<ProtocolState>(1, |p| p.authorized_trader = creator.to_bytes());
        f.args.base_price = 1_000_000;
    }
    let mut world = registry::inputs(creator, authority);
    if admin_source {
        for role in [12, 13] {
            world[role].assign(&solana_system_interface::program::ID);
            **world[role].try_borrow_mut_lamports().unwrap() = 0;
            *world[role].try_borrow_mut_data().unwrap() = Box::leak(vec![].into_boxed_slice());
        }
    }
    world[0] = copy(&f.accounts[0]);
    **world[1].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
    world[2] = copy(&f.accounts[1]);
    world[9] = copy(&f.accounts[9]);
    **world[9].try_borrow_mut_lamports().unwrap() =
        Rent::default().minimum_balance(world[9].data_len());
    let roles: Vec<_> = f
        .accounts
        .iter()
        .map(|a| {
            world
                .iter()
                .position(|w| w.key == a.key)
                .unwrap_or_else(|| {
                    let role = world.len();
                    world.push(copy(a));
                    role
                })
        })
        .collect();
    assert_eq!(world.len(), 29);
    assert!(world[roles[18]].data_is_empty());
    for role in [roles[2], roles[10]] {
        **world[role].try_borrow_mut_lamports().unwrap() =
            Rent::default().minimum_balance(world[role].data_len());
    }
    let creation_metas: Vec<_> = f
        .accounts
        .iter()
        .map(|a| {
            json!({
                "pubkey":a.key.to_string(), "isSigner":a.is_signer, "isWritable":a.is_writable,
            })
        })
        .collect();
    let dumpster_data = STANDARD.encode(f.data());
    f.source = CreationEligibilitySourceV1::Admin;
    let admin_data = STANDARD.encode(f.data());
    let creation = |name, admin: bool, rollback, denied| {
        json!({
            "name":name, "kind":"creation", "roles":if admin { &roles[..19] } else { &roles[..] },
            "metas":if admin { &creation_metas[..19] } else { &creation_metas[..] },
            "data":if admin { &admin_data } else { &dumpster_data },
            "rollback":rollback, "errorCode":if denied { Some(CoordinatorError::TokenApprovalInactive.code()) } else { None },
            "verify":false, "versioned":!admin,
        })
    };
    let admin_roles = [1, 2, 9, 10, roles[18], 14, 15, 16];
    let admin = |name, active, revision| {
        json!({
            "name":name, "kind":"admin", "roles":admin_roles,
            "metas":admin_roles.iter().enumerate().map(|(i, role)| json!({
                "pubkey":world[*role].key.to_string(), "isSigner":i == 0, "isWritable":matches!(i, 0 | 1 | 4),
            })).collect::<Vec<_>>(),
            "data":STANDARD.encode(SetAdminTokenDecisionV1 {
                active, expected_revision:revision, reason_hash:[9;32],
            }.encode().unwrap()), "rollback":false, "errorCode":null, "verify":false,
        })
    };
    let cases = if admin_source {
        vec![
            admin("admin-initial-denial", false, 0),
            creation("admin-creation-denied", true, false, true),
            admin("admin-reactivation", true, 1),
            creation("admin-creation-rollback", true, true, false),
            creation("admin-creation-success", true, false, false),
            admin("admin-denial-after-creation", false, 2),
        ]
    } else {
        let mut cases = registry::cases(&world).as_array().unwrap().clone();
        cases.extend([
            creation("dumpster-without-admin-rollback", false, true, false),
            admin("admin-initial-denial", false, 0),
            creation("dumpster-creation-denied", false, false, true),
            creation("admin-creation-denied", true, false, true),
            admin("admin-reactivation", true, 1),
            creation("dumpster-creation-rollback", false, true, false),
            creation("dumpster-creation-success", false, false, false),
            admin("admin-denial-after-creation", false, 2),
        ]);
        cases
    };
    let genesis: Vec<_> = [0, 1, 2, 9, 12, 13, roles[2], roles[10]]
        .into_iter()
        .filter(|role| !admin_source || !matches!(role, 12 | 13))
        .map(|role| json!({"pubkey":world[role].key.to_string(),"account":stored(&world[role])}))
        .collect();
    let mut spec = json!({
        "scope":if admin_source { ADMIN_SCOPE } else { SCOPE }, "creator":creator.to_string(), "authority":authority.to_string(),
        "keys":world.iter().map(|a| a.key.to_string()).collect::<Vec<_>>(),
        "metas":world.iter().map(|a| json!({"pubkey":a.key.to_string()})).collect::<Vec<_>>(),
        "genesis":genesis, "cases":cases, "creationRoles":roles,
        "lookupAddresses":f.accounts[19..].iter().map(|a| a.key.to_string()).collect::<Vec<_>>(),
    });
    if admin_source {
        spec["lookupAddresses"] = json!([]);
    }
    if profile != Profile::Recorded {
        spec["profile"] = json!(profile.name());
    }
    if financial_probe {
        spec["financialProbe"] = json!(true);
    }
    (world, spec)
}

fn execute(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> registry::ExecutionResult {
    let kind = case["kind"].as_str().unwrap();
    if !matches!(kind, "admin" | "creation") {
        return registry::execute(world, case, clock);
    }
    let (roles, mut infos) = registry::case_accounts(world, case);
    let ids = registry::ids();
    let event = if kind == "admin" {
        crate::admin_eligibility::tests::execute_validator_fixture(
            &ids,
            &mut infos,
            &bytes(&case["data"]),
            clock,
        )?
    } else {
        let mut event = None;
        execute_with(
            &ids.coordinator,
            &ids,
            &mut infos,
            &bytes(&case["data"]),
            (
                || Ok(Rent::default()),
                || Ok(clock.epoch),
                || Ok(clock.clone()),
            ),
            (
                transfer,
                |i, a, s| allocate(&ids.coordinator, i, a, s),
                |i, a, s, e| {
                    crate::creation_funding::eligibility::engine::tests::native_engine_at_epoch(
                        &ids,
                        i,
                        a,
                        s,
                        e,
                        clock.epoch,
                    )
                },
                |i, a, s| native_ownership(&ids, i, a, s, None),
                |i, a, s| {
                    assert!(event.replace(i.data.clone()).is_none());
                    emit(&ids, i, a, s)
                },
            ),
        )?;
        event.unwrap()
    };
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok((event, None))
}

#[test]
fn complete_dumpster_creation_after_real_approval_enforces_both_source_denials() {
    assert_complete(Profile::Recorded, 42);
}

#[test]
fn complete_dumpster_creation_covers_maximum_display_mint_and_capped_fee_profiles() {
    for profile in [
        Profile::MaximumDisplay,
        Profile::MaximumMint,
        Profile::MaximumMintCappedFee,
    ] {
        for epoch in [0, 42] {
            assert_complete(profile, epoch);
        }
    }
}

fn assert_complete(profile: Profile, epoch: u64) {
    assert_complete_with_source(profile, epoch, CreationEligibilitySourceV1::Dumpster);
}

#[test]
fn admin_creation_needs_no_launcher_approval_curve_or_migrated_pool() {
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        for epoch in [0, 42] {
            assert_complete_with_source(profile, epoch, CreationEligibilitySourceV1::Admin);
        }
    }
}

fn assert_complete_with_source(profile: Profile, epoch: u64, source: CreationEligibilitySourceV1) {
    let (mut world, spec) = inputs_with_source(
        Pubkey::new_from_array([81; 32]),
        Pubkey::new_from_array([82; 32]),
        profile,
        false,
        source,
    );
    if source == CreationEligibilitySourceV1::Admin {
        for role in [4, 8, 11, 12, 13] {
            assert!(world[role].data_is_empty());
            assert_eq!(world[role].lamports(), 0);
            assert!(!spec["genesis"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["pubkey"] == world[role].key.to_string()));
        }
    }
    if matches!(
        profile,
        Profile::MaximumMint | Profile::MaximumMintCappedFee
    ) {
        assert_eq!(world[9].data_len(), 65_885);
    }
    let mut created = None;
    for (index, case) in spec["cases"].as_array().unwrap().iter().enumerate() {
        let before: Vec<_> = world.iter().map(copy).collect();
        let result = execute(
            &mut world,
            case,
            Clock {
                slot: 100 + index as u64,
                epoch,
                ..clock()
            },
        );
        if case["errorCode"].is_null() {
            let (event, proof) =
                result.unwrap_or_else(|error| panic!("{}: {error:?}", case["name"]));
            assert_eq!(proof.is_some(), case["verify"] == true);
            if case["kind"] == "creation" {
                let event = SovereignEligibilityCreatedV1::decode_cpi(&event).unwrap();
                let evidence = &event.eligibility.snapshot().evidence;
                use sovereign_protocol_abi::creation_eligibility::CreationEvidenceV1;
                assert!(matches!(
                    (source, evidence),
                    (
                        CreationEligibilitySourceV1::Dumpster,
                        CreationEvidenceV1::Dumpster(_)
                    ) | (
                        CreationEligibilitySourceV1::Admin,
                        CreationEvidenceV1::Admin(_)
                    )
                ));
                assert_eq!(
                    event.eligibility.snapshot().admin_decision_revision,
                    if case["name"] == "dumpster-without-admin-rollback" {
                        0
                    } else {
                        2
                    }
                );
                if case["rollback"] != true {
                    created = Some(event);
                }
            }
        } else {
            let expected = match case["errorCode"].as_u64().unwrap() {
                6501 => CoordinatorError::TokenApprovalInactive,
                6505 => CoordinatorError::ApprovalGenerationMismatch,
                6506 => CoordinatorError::FreshProofRequired,
                _ => unreachable!(),
            };
            assert_eq!(result, Err(RuntimeError::Coordinator(expected)));
        }
        if case["rollback"] == true || !case["errorCode"].is_null() {
            world = before;
        }
    }
    let created = created.unwrap();
    assert_eq!(created.header.sequence, 0);
    assert_eq!(
        created.creation_transfer_fee,
        if profile == Profile::MaximumMintCappedFee {
            777
        } else {
            0
        }
    );
    if profile != Profile::Recorded {
        assert_eq!(created.display_name.len, 32);
        assert_eq!(created.image_uri.len, 200);
    }
    let roles = spec["creationRoles"].as_array().unwrap();
    assert_eq!(world[roles[3].as_u64().unwrap() as usize].data_len(), 1234);
    let d = &world[roles[18].as_u64().unwrap() as usize];
    let decision: AdminTokenDecisionV1 =
        crate::decode_runtime_account(d, d.key, &registry::ids().coordinator).unwrap();
    assert!(!decision.active);
    assert_eq!(decision.revision, 3);
}

#[test]
#[ignore = "exports real approval plus full 26-account Dumpster creation"]
fn export_validator_dumpster_creation_fixture() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let profile = match std::env::var("SOVEREIGN_CREATION_PROFILE") {
        Ok(name) => Profile::parse(&name),
        Err(std::env::VarError::NotPresent) => Profile::Recorded,
        Err(error) => panic!("invalid Dumpster creation profile: {error}"),
    };
    let financial_probe = match std::env::var("SOVEREIGN_FINANCIAL_PROBE") {
        Ok(value) if value == "1" => true,
        Err(std::env::VarError::NotPresent) => false,
        other => panic!("invalid financial probe selector: {other:?}"),
    };
    let source = match std::env::var("SOVEREIGN_CREATION_SOURCE") {
        Ok(value) if value == "admin" => CreationEligibilitySourceV1::Admin,
        Ok(value) if value == "dumpster" => CreationEligibilitySourceV1::Dumpster,
        Err(std::env::VarError::NotPresent) => CreationEligibilitySourceV1::Dumpster,
        other => panic!("invalid creation source selector: {other:?}"),
    };
    let (_, spec) = inputs_with_source(
        std::env::var("SOVEREIGN_TEST_CREATOR")
            .unwrap()
            .parse()
            .unwrap(),
        std::env::var("SOVEREIGN_TEST_AUTHORITY")
            .unwrap()
            .parse()
            .unwrap(),
        profile,
        financial_probe,
        source,
    );
    write_new(&Path::new(&directory).join("creation-fixture.json"), &spec);
}

#[test]
#[ignore = "replays complete Dumpster creation including exact event and all account states"]
fn verify_validator_dumpster_creation_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let spec: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(
        spec,
        inputs_with_source(
            spec["creator"].as_str().unwrap().parse().unwrap(),
            spec["authority"].as_str().unwrap().parse().unwrap(),
            spec.get("profile")
                .map(|value| Profile::parse(value.as_str().expect("profile must be a string")))
                .unwrap_or(Profile::Recorded),
            spec.get("financialProbe") == Some(&json!(true)),
            source_from_spec(&spec),
        )
        .1
    );
    let verified = registry::replay_receipts(directory, &spec, execute);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("dumpster-creation-oracle.json"),
        &json!({"scope":spec["scope"],"verified":verified}),
    );
}

#[test]
#[ignore = "exports a native-quoted buy probe after complete creation and admin denial"]
fn export_validator_financial_buy_probe() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let spec: Value = serde_json::from_slice(
        &fs::read(Path::new(&directory).join("creation-fixture.json")).unwrap(),
    )
    .unwrap();
    let probe = financial_buy_probe(&spec).unwrap();
    write_new(
        &Path::new(&directory).join("financial-buy-probe.json"),
        &probe,
    );
}

fn financial_world(spec: &Value) -> Vec<AccountInfo<'static>> {
    let (mut world, expected) = inputs_with_source(
        spec["creator"].as_str().unwrap().parse().unwrap(),
        spec["authority"].as_str().unwrap().parse().unwrap(),
        spec.get("profile")
            .map(|p| Profile::parse(p.as_str().unwrap()))
            .unwrap_or(Profile::Recorded),
        spec.get("financialProbe") == Some(&json!(true)),
        source_from_spec(spec),
    );
    assert_eq!(*spec, expected);
    for (index, case) in spec["cases"].as_array().unwrap().iter().enumerate() {
        let before: Vec<_> = world.iter().map(copy).collect();
        let result = execute(
            &mut world,
            case,
            Clock {
                slot: 100 + index as u64,
                epoch: 0,
                ..clock()
            },
        );
        if case["errorCode"].is_null() {
            result.unwrap();
        } else {
            let RuntimeError::Coordinator(error) = result.unwrap_err() else {
                panic!("unexpected failure in {}", case["name"]);
            };
            assert_eq!(u64::from(error.code()), case["errorCode"].as_u64().unwrap());
        }
        if case["rollback"] == true || !case["errorCode"].is_null() {
            world = before;
        }
    }
    world
}

fn financial_buy_probe(spec: &Value) -> Result<Value, crate::fee_policy::FeePolicyPricingError> {
    financial_buy_probe_at_epoch(spec, &financial_world(spec), 0, financial_gor_input(spec))
}

fn financial_gor_input(spec: &Value) -> u64 {
    if spec["profile"] == Profile::MaximumMintPartialFill.name() {
        100_000_000
    } else {
        1_000_000
    }
}

fn financial_buy_probe_at_epoch(
    spec: &Value,
    world: &[AccountInfo<'static>],
    epoch: u64,
    gor_input: u64,
) -> Result<Value, crate::fee_policy::FeePolicyPricingError> {
    use sovereign_protocol_abi::{
        instructions::CoordinatorFeePolicyBuyInstruction,
        return_data::{decode_engine_return, BuyInventoryFeePolicyV1, RuntimeReturn},
    };
    let ids = registry::ids();
    let loaded = crate::fee_policy::load_fee_policy_accounts(
        &world[19],
        &world[21],
        &ids.engine,
        &ids.coordinator,
    )
    .unwrap();
    assert_eq!(
        loaded.sovereign.trading_mode,
        sovereign_protocol_abi::accounts::TradingMode::Restricted
    );
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &world[9],
        world[9].key,
        world[9].owner,
        || Ok(epoch),
    )
    .unwrap();
    let data = CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
        expected_revision: loaded.pool.fee_policy.revision,
        gor_input,
        min_tokens_out: 1,
        max_swap_fee_bps: sovereign_engine_math::MAX_SWAP_FEE_BPS,
        transfer_fee_quote: fee.quote(),
    }
    .encode()
    .unwrap();
    let roles = [0, 2, 19, 21, 9, 23, 24, 25, 10, 17, 14, 15, 16, 22];
    let metas: Vec<_> = roles
        .iter()
        .enumerate()
        .map(|(i, role)| {
            json!({
                "pubkey":world[*role].key.to_string(), "isSigner":i == 0,
                "isWritable":matches!(i, 0 | 2 | 3 | 5 | 6 | 7 | 13),
            })
        })
        .collect();
    let mut probe = json!({"name":"post-denial-buy", "roles":roles, "metas":metas, "data":STANDARD.encode(&data)});
    let (_, infos) = registry::case_accounts(world, &probe);
    let returned =
        crate::fee_policy::validator_fee_policy_buy_expectation(&ids, &infos, &data, epoch)?;
    if spec["profile"] == Profile::MaximumMintPartialFill.name() {
        let engine = ids.engine.to_bytes();
        let buy = decode_engine_return::<BuyInventoryFeePolicyV1>(
            Some(RuntimeReturn {
                program: &engine,
                data: &returned,
            }),
            &engine,
            &world[19].key.to_bytes(),
            &world[21].key.to_bytes(),
        )
        .unwrap()
        .buy;
        assert!(buy.is_partial && buy.gor_refunded >= 1_000_000);
        assert_eq!((buy.start_bin, buy.end_bin), (0, 127));
        assert_eq!((buy.start_page, buy.end_page), (0, 0));
        assert_eq!(buy.net_gor_consumed + buy.gor_refunded, gor_input);
        probe["buyExecution"] = json!({
            "requestedGor":buy.requested_gor, "consumedGor":buy.net_gor_consumed,
            "refundedGor":buy.gor_refunded, "startBin":buy.start_bin, "endBin":buy.end_bin,
            "isPartial":buy.is_partial,
        });
    }
    Ok(json!({
        "scope":"post-creation-financial-resource-probe",
        "profile":spec.get("profile").cloned().unwrap_or(json!("recorded")),
        "epoch":epoch, "creator":spec["creator"], "keys":spec["keys"],
        "probe":probe, "nativeExpectedEngineReturn":STANDARD.encode(returned),
    }))
}

fn execute_financial(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> registry::ExecutionResult {
    let (roles, infos) = registry::case_accounts(world, case);
    let result = crate::fee_policy::execute_validator_fee_policy(
        &registry::ids(),
        &infos,
        &bytes(&case["data"]),
        clock,
        case["kind"] == "buy",
    )?;
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok(result)
}

fn financial_journey(spec: &Value) -> Value {
    let mut world = financial_world(spec);
    let mut cases = financial_round_trip(spec, &mut world, 0, financial_gor_input(spec));
    let transition = spec["profile"] == Profile::MaximumMintFeeTransition.name();
    if transition {
        use sovereign_protocol_abi::instructions::{
            CoordinatorFeePolicyBuyInstruction, CoordinatorFeePolicySellInstruction,
        };
        for case in &mut cases {
            case["epoch"] = json!(0);
        }
        let old_quote = crate::transfer_fee::load_transfer_fee_with_epoch(
            &world[9],
            world[9].key,
            world[9].owner,
            || Ok(0),
        )
        .unwrap()
        .quote();
        let next = financial_round_trip(spec, &mut world, 1, 1_000_000);
        for mut case in next {
            case["epoch"] = json!(1);
            case["name"] = json!(case["name"]
                .as_str()
                .unwrap()
                .replace("post-denial", "epoch-1"));
            if case["rollback"] == true {
                let mut stale = case.clone();
                stale["name"] = json!(if case["kind"] == "buy" {
                    "epoch-1-stale-buy"
                } else {
                    "epoch-1-stale-sell"
                });
                stale["rollback"] = json!(false);
                stale["errorCode"] = json!(CoordinatorError::TransferFeeQuoteStale.code());
                stale["nativeExpectedEngineReturn"] = Value::Null;
                let data = bytes(&case["data"]);
                let encoded = if case["kind"] == "buy" {
                    let mut request = CoordinatorFeePolicyBuyInstruction::decode(&data).unwrap();
                    let CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
                        transfer_fee_quote,
                        ..
                    } = &mut request;
                    *transfer_fee_quote = old_quote;
                    request.encode().unwrap()
                } else {
                    let mut request = CoordinatorFeePolicySellInstruction::decode(&data).unwrap();
                    let CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
                        transfer_fee_quote,
                        ..
                    } = &mut request;
                    *transfer_fee_quote = old_quote;
                    request.encode().unwrap()
                };
                stale["data"] = json!(STANDARD.encode(encoded));
                cases.push(stale);
            }
            cases.push(case);
        }
    }
    let mut journey = json!({"scope":"post-creation-financial-transactions", "profile":spec["profile"],
        "creator":spec["creator"], "keys":spec["keys"], "epoch":0, "cases":cases});
    if transition {
        journey["epochTransition"] = json!({"fromEpoch":0,"toEpoch":1,"slotsPerEpoch":1024});
    }
    journey
}

fn financial_round_trip(
    spec: &Value,
    world: &mut [AccountInfo<'static>],
    epoch: u64,
    gor_input: u64,
) -> Vec<Value> {
    use sovereign_protocol_abi::instructions::CoordinatorFeePolicySellInstruction;
    let mut buy =
        financial_buy_probe_at_epoch(spec, world, epoch, gor_input).unwrap()["probe"].clone();
    buy["kind"] = json!("buy");
    buy["errorCode"] = Value::Null;
    buy["rollback"] = json!(false);
    let before_tokens = Account::unpack(&world[25].try_borrow_data().unwrap()[..Account::LEN])
        .unwrap()
        .amount;
    let (_, returned) = execute_financial(world, &buy, Clock { epoch, ..clock() }).unwrap();
    buy["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    let received = Account::unpack(&world[25].try_borrow_data().unwrap()[..Account::LEN])
        .unwrap()
        .amount
        .checked_sub(before_tokens)
        .unwrap();
    assert!(received > 0);
    let pool = crate::fee_policy::load_fee_policy_accounts(
        &world[19],
        &world[21],
        &registry::ids().engine,
        &registry::ids().coordinator,
    )
    .unwrap()
    .pool;
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &world[9],
        world[9].key,
        world[9].owner,
        || Ok(epoch),
    )
    .unwrap();
    let data = CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
        expected_revision: pool.fee_policy.revision,
        token_input: received,
        min_gor_out: 1,
        max_swap_fee_bps: sovereign_engine_math::MAX_SWAP_FEE_BPS,
        transfer_fee_quote: fee.quote(),
    }
    .encode()
    .unwrap();
    let roles = [0, 2, 19, 21, 9, 23, 24, 25, 10, 17, 15, 16, 22];
    let metas: Vec<_> = roles
        .iter()
        .enumerate()
        .map(|(i, role)| {
            json!({
                "pubkey":world[*role].key.to_string(), "isSigner":i == 0,
                "isWritable":matches!(i, 0 | 2 | 3 | 5 | 6 | 7 | 12),
            })
        })
        .collect();
    let mut sell = json!({"name":"post-denial-sell", "kind":"sell", "errorCode":null,
        "rollback":false, "roles":roles, "metas":metas, "data":STANDARD.encode(data)});
    let (_, returned) = execute_financial(world, &sell, Clock { epoch, ..clock() }).unwrap();
    sell["nativeExpectedEngineReturn"] = json!(STANDARD.encode(returned.unwrap()));
    let mut buy_rollback = buy.clone();
    buy_rollback["name"] = json!("post-denial-buy-rollback");
    buy_rollback["rollback"] = json!(true);
    let mut sell_rollback = sell.clone();
    sell_rollback["name"] = json!("post-denial-sell-rollback");
    sell_rollback["rollback"] = json!(true);
    vec![buy_rollback, buy, sell_rollback, sell]
}

#[test]
#[ignore = "exports native-executed buy/sell and rollback cases for isolated submission"]
fn export_validator_financial_journey() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let spec: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    write_new(
        &directory.join("financial-journey.json"),
        &financial_journey(&spec),
    );
}

#[test]
#[ignore = "replays every submitted financial receipt with exact native accounts, events and returns"]
fn verify_validator_financial_journey_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let creation: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    let mut spec: Value =
        serde_json::from_slice(&fs::read(directory.join("financial-journey.json")).unwrap())
            .unwrap();
    assert_eq!(spec, financial_journey(&creation));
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
    assert!(completed > 0, "No submitted financial receipts to replay");
    for case in &cases[completed..] {
        assert!(!directory
            .join("runtime-smoke")
            .join(alloc::format!("{}.json", case["name"].as_str().unwrap()))
            .exists());
    }
    let complete = completed == cases.len();
    cases.truncate(completed);
    let verified = registry::replay_receipts(directory, &spec, execute_financial);
    write_new(
        &directory
            .join("runtime-smoke")
            .join("financial-journey-oracle.json"),
        &json!({"scope":spec["scope"], "verified":verified, "complete":complete}),
    );
}

#[test]
fn native_financial_journey_executes_buys_sells_and_modeled_rollback() {
    for profile in [
        Profile::Recorded,
        Profile::MaximumMintCappedFee,
        Profile::MaximumMintFeeTransition,
        Profile::MaximumMintPartialFill,
    ] {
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
            let spec = financial_journey(&creation);
            let mut world = financial_world(&creation);
            for case in spec["cases"].as_array().unwrap() {
                let before: Vec<_> = world.iter().map(copy).collect();
                let result = execute_financial(
                    &mut world,
                    case,
                    Clock {
                        epoch: case["epoch"].as_u64().unwrap_or(0),
                        ..clock()
                    },
                );
                if case["errorCode"].is_null() {
                    let (_, returned) = result.unwrap();
                    assert_eq!(
                        STANDARD.encode(returned.unwrap()),
                        case["nativeExpectedEngineReturn"]
                    );
                } else {
                    assert_eq!(result, Err(RuntimeError::TransferFeeQuoteStale));
                    assert_eq!(
                        world.iter().map(stored).collect::<Vec<_>>(),
                        before.iter().map(stored).collect::<Vec<_>>()
                    );
                }
                if case["rollback"] == true || !case["errorCode"].is_null() {
                    world = before;
                }
            }
        }
    }
}

#[test]
fn native_financial_trade_sizes_reconcile_refunds_and_token_movement() {
    use sovereign_protocol_abi::return_data::{
        decode_engine_return, BuyInventoryFeePolicyV1, RuntimeReturn, SellInventoryFeePolicyV1,
    };
    for source in [
        CreationEligibilitySourceV1::Dumpster,
        CreationEligibilitySourceV1::Admin,
    ] {
        let (_, creation) = inputs_with_source(
            Pubkey::new_from_array([81; 32]),
            Pubkey::new_from_array([82; 32]),
            Profile::MaximumMintCappedFee,
            true,
            source,
        );
        for gor_input in [1_000_000, 10_000_000, 100_000_000, 800_000_000] {
            let mut world = financial_world(&creation);
            let before_gor = world[0].lamports();
            let before_tokens =
                Account::unpack(&world[25].try_borrow_data().unwrap()[..Account::LEN])
                    .unwrap()
                    .amount;
            let cases = financial_round_trip(&creation, &mut world, 0, gor_input);
            let buy_bytes = bytes(&cases[1]["nativeExpectedEngineReturn"]);
            let sell_bytes = bytes(&cases[3]["nativeExpectedEngineReturn"]);
            let engine = registry::ids().engine.to_bytes();
            let buy = decode_engine_return::<BuyInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &engine,
                    data: &buy_bytes,
                }),
                &engine,
                &world[19].key.to_bytes(),
                &world[21].key.to_bytes(),
            )
            .unwrap()
            .buy;
            let sell = decode_engine_return::<SellInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &engine,
                    data: &sell_bytes,
                }),
                &engine,
                &world[19].key.to_bytes(),
                &world[21].key.to_bytes(),
            )
            .unwrap()
            .sell;
            assert_eq!(buy.requested_gor, gor_input);
            assert_eq!(buy.net_gor_consumed + buy.gor_refunded, gor_input);
            assert_eq!(buy.is_partial, buy.gor_refunded > 0);
            assert_eq!(buy.is_partial, gor_input >= 100_000_000);
            if buy.is_partial {
                assert_eq!((buy.start_bin, buy.end_bin), (0, 127));
                assert_eq!((buy.start_page, buy.end_page), (0, 0));
                assert!(buy.gor_refunded >= 1_000_000);
                assert!(buy.snapshot.spendable_token_reserve > 0);
            }
            assert_eq!(
                buy.gross_tokens_debited,
                buy.net_tokens_received + buy.token_transfer_fee
            );
            assert_eq!(sell.requested_gross_tokens, buy.net_tokens_received);
            assert_eq!(
                sell.gross_tokens_debited,
                sell.net_tokens_credited + sell.token_transfer_fee
            );
            assert_eq!(
                before_gor - world[0].lamports(),
                buy.net_gor_consumed - sell.net_gor_received
            );
            let after_tokens =
                Account::unpack(&world[25].try_borrow_data().unwrap()[..Account::LEN])
                    .unwrap()
                    .amount;
            assert_eq!(
                after_tokens - before_tokens,
                sell.gross_tokens_untransferred
            );
            std::println!("TRADE_SIZE source={source:?} input={gor_input} refund={} bins={}-{} sell_untransferred={}",
                buy.gor_refunded, buy.start_bin, buy.end_bin, sell.gross_tokens_untransferred);
        }
    }
}

#[test]
fn financial_probe_preserves_restricted_trading_and_binds_controlled_genesis_trader() {
    for profile in [Profile::Recorded, Profile::MaximumMintCappedFee] {
        for financial in [false, true] {
            let (_, spec) = inputs_with_financial_trader(
                Pubkey::new_from_array([81; 32]),
                Pubkey::new_from_array([82; 32]),
                profile,
                financial,
            );
            let result = financial_buy_probe(&spec);
            if financial {
                result.unwrap();
            } else {
                assert_eq!(
                    result,
                    Err(RuntimeError::Coordinator(CoordinatorError::UnauthorizedTrader).into())
                );
            }
        }
    }
}
