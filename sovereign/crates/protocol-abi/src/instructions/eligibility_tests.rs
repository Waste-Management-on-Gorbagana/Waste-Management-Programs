use super::*;
use crate::{
    account_metas::{Creation, ExecutableRule, RemainingAccounts},
    creation_eligibility::CreationEligibilitySourceV1,
};

#[test]
fn eligibility_creation_wire_is_exact_source_tagged_and_isolated() {
    let mut args = CreateSovereignArgs::try_from_slice(&[0; 266]).unwrap();
    args.expected_sovereign_id = u64::MAX;
    args.requested_inventory = 321;
    args.min_initial_inventory_received = 123;
    args.base_price = 7;
    let legacy = CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
        args: args.clone(),
    }
    .encode()
    .unwrap();
    for (tag, source) in [
        (0, CreationEligibilitySourceV1::Admin),
        (1, CreationEligibilitySourceV1::Dumpster),
    ] {
        let instruction = CoordinatorEligibilityCreateInstruction::CreateSovereignEligibilityV1 {
            source,
            args: args.clone(),
        };
        let data = instruction.encode().unwrap();
        assert_eq!(data.len(), 275);
        assert_eq!(instruction.data_len(), 275);
        assert_eq!(
            &data[..8],
            &discriminator("global", "create_sovereign_eligibility_v1")
        );
        assert_eq!(data[8], tag);
        assert_eq!(&data[9..], &legacy[8..]);
        assert_eq!(
            CoordinatorEligibilityCreateInstruction::decode(&data),
            Ok(instruction)
        );
        for length in 0..275 {
            assert!(CoordinatorEligibilityCreateInstruction::decode(&data[..length]).is_err());
        }
        for invalid in 2..=u8::MAX {
            let mut changed = data.clone();
            changed[8] = invalid;
            assert!(CoordinatorEligibilityCreateInstruction::decode(&changed).is_err());
        }
        for (offset, value) in [(0, data[0] ^ 1), (17, 33), (50, 201)] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert!(CoordinatorEligibilityCreateInstruction::decode(&changed).is_err());
        }
        let mut changed = data.clone();
        changed.push(0);
        assert!(CoordinatorEligibilityCreateInstruction::decode(&changed).is_err());
        assert!(CoordinatorInstruction::decode(&data).is_err());
        assert!(CoordinatorFeePolicyCreateInstruction::decode(&data).is_err());
        assert!(EngineFeePolicyInitializeInstruction::decode(&data).is_err());
        assert!(CoordinatorEligibilityCreateInstruction::decode(&legacy).is_err());
        let frozen = CoordinatorInstruction::CreateSovereign { args: args.clone() }
            .encode()
            .unwrap();
        assert!(CoordinatorEligibilityCreateInstruction::decode(&frozen).is_err());
    }
}

#[test]
fn eligibility_creation_schemas_have_exact_roles_without_admin_placeholders() {
    let args = CreateSovereignArgs::try_from_slice(&[0; 266]).unwrap();
    let common = [
        "creator",
        "protocol_state",
        "treasury",
        "sovereign",
        "sovereign_name",
        "engine_pool",
        "bin_array_page_0",
        "gor_vault",
        "token_vault",
        "mint",
        "creator_source_token",
        "token_program",
        "engine_program",
        "system_program",
        "event_authority",
        "coordinator_program",
        "sovereign_ownership",
        "engine_ownership",
        "admin_token_decision",
    ];
    for (source, length) in [
        (CreationEligibilitySourceV1::Admin, 19),
        (CreationEligibilitySourceV1::Dumpster, 26),
    ] {
        let instruction = CoordinatorEligibilityCreateInstruction::CreateSovereignEligibilityV1 {
            source,
            args: args.clone(),
        };
        let schema = instruction.account_schema();
        assert_eq!(schema.declared.len(), length);
        assert_eq!(schema.remaining, RemainingAccounts::None);
        for (index, spec) in schema.declared.iter().enumerate() {
            if index < 19 {
                assert_eq!(spec.name, common[index]);
            }
            assert_eq!(spec.privileges.signer, index == 0);
            assert_eq!(
                spec.privileges.writable,
                matches!(index, 0..=8 | 10 | 16 | 17)
            );
            assert_eq!(
                spec.executable == ExecutableRule::Program,
                matches!(index, 11..=13 | 15 | 24)
            );
            assert_eq!(
                spec.creation == Creation::Create,
                matches!(index, 3..=8 | 16 | 17)
            );
        }
        if length == 26 {
            assert_eq!(
                schema.declared[19..]
                    .iter()
                    .map(|s| s.name)
                    .collect::<Vec<_>>(),
                [
                    "approved_token",
                    "vetted_launcher",
                    "launcher_verifier",
                    "canonical_curve",
                    "migration_pool",
                    "verifier_program",
                    "verifier_program_data",
                ]
            );
        }
    }
}
