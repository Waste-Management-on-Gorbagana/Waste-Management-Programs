use super::*;
use solana_instruction::AccountMeta;
use wm_tool_interface::{
    account_commitment, payload_commitment, OperationGrant, AUTHORITY_SEED, GRANT_LEN,
};

fn ids() -> ProgramIds {
    ProgramIds {
        coordinator: Pubkey::new_from_array([6; 32]),
        engine: Pubkey::new_from_array([5; 32]),
    }
}

#[test]
fn admin_event_forwarding_is_gated_and_never_opens_admin_mutations() {
    use sovereign_protocol_abi::{
        admin_approval::{address, AdminTokenDecisionV1, SetAdminTokenDecisionV1},
        events::{AdminTokenDecisionChangedV1, ProtocolEventHeader},
        pda::{CoordinatorPda, LEGACY_TOKEN_PROGRAM},
    };
    let ids = ids();
    let mint = [7; 32];
    let decision = address(&ids.coordinator.to_bytes(), &mint).unwrap();
    let event = AdminTokenDecisionChangedV1 {
        header: ProtocolEventHeader {
            event_version: 1,
            protocol_state: CoordinatorPda::ProtocolState
                .derive(&ids.coordinator.to_bytes())
                .unwrap()
                .address,
            sequence: 1,
            slot: 1,
            unix_timestamp: 1,
        },
        actor: [1; 32],
        decision: decision.address,
        previous_active: false,
        record: AdminTokenDecisionV1 {
            account_version: 1,
            bump: decision.bump,
            active: false,
            token_decimals: 0,
            mint,
            token_program: LEGACY_TOKEN_PROGRAM.to_bytes(),
            authority: [1; 32],
            rent_refund_recipient: [1; 32],
            revision: 1,
            approval_generation: 0,
            approval_slot: 0,
            approval_timestamp: 0,
            decision_slot: 1,
            decision_timestamp: 1,
            token_policy_version: 0,
            mint_snapshot_hash: [0; 32],
            reason_hash: [0; 32],
        },
    };
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let mut signer = account(
        Pubkey::new_from_array(event_authority.address),
        Pubkey::default(),
        vec![],
    );
    signer.is_signer = true;
    assert_eq!(
        process(
            &ids.coordinator,
            &ids,
            None,
            &[signer.clone()],
            &event.encode_cpi().unwrap()
        ),
        if cfg!(feature = "admin-eligibility-fixture") {
            Ok(())
        } else {
            Err(ProgramError::InvalidInstructionData)
        },
    );
    signer.is_signer = false;
    assert!(process(
        &ids.coordinator,
        &ids,
        None,
        &[signer],
        &event.encode_cpi().unwrap()
    )
    .is_err());
    let request = SetAdminTokenDecisionV1 {
        active: false,
        expected_revision: 0,
        reason_hash: [0; 32],
    };
    assert_eq!(
        process(
            &ids.coordinator,
            &ids,
            None,
            &[],
            &request.encode().unwrap()
        ),
        Err(ProgramError::InvalidInstructionData)
    );
}

#[cfg(not(feature = "business-settlement-fixture"))]
#[test]
fn drain_and_its_event_remain_disabled_in_creation_and_unused_cleanup_builds() {
    for data in [
        [
            sovereign_protocol_abi::business_settlement::FINALIZE_PREFIX.as_slice(),
            &8u64.to_le_bytes(),
        ]
        .concat(),
        [
            EVENT_CPI_PREFIX.as_slice(),
            &discriminator("event", "BusinessSovereignFinalizedV1"),
        ]
        .concat(),
        [
            sovereign_protocol_abi::business_settlement::PAGE_PREFIX.as_slice(),
            &0u32.to_le_bytes(),
        ]
        .concat(),
        [
            EVENT_CPI_PREFIX.as_slice(),
            &discriminator("event", "BusinessSovereignPageClosedV1"),
        ]
        .concat(),
        [
            sovereign_protocol_abi::business_settlement::DRAIN_PREFIX.as_slice(),
            &7u64.to_le_bytes(),
        ]
        .concat(),
        [
            EVENT_CPI_PREFIX.as_slice(),
            &discriminator("event", "BusinessSovereignDrainedV1"),
        ]
        .concat(),
    ] {
        assert_eq!(
            process(&ids().coordinator, &ids(), None, &[], &data),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}

#[test]
fn eligibility_event_forwarding_is_gated_and_authenticates_the_event_authority() {
    use sovereign_protocol_abi::{
        creation_eligibility::{
            AdminCreationEvidenceV1, CreationEligibilitySnapshotV1, CreationEvidenceV1,
        },
        events::SovereignEligibilityCreatedV1,
        fee_policy::InventoryFeePolicyV1,
        pda::{CoordinatorPda, TOKEN_2022_PROGRAM},
    };
    let ids = ids();
    let evidence = CreationEligibilitySnapshotV1 {
        version: 1,
        mint: [7; 32],
        token_program: TOKEN_2022_PROGRAM.to_bytes(),
        admin_decision: [8; 32],
        admin_decision_revision: 2,
        evidence: CreationEvidenceV1::Admin(AdminCreationEvidenceV1 {
            authority: [9; 32],
            approval_generation: 1,
            approval_slot: 3,
            token_policy_version: 4,
            mint_snapshot_hash: [10; 32],
        }),
    }
    .encode()
    .unwrap();
    let mut body = vec![0; SovereignEligibilityCreatedV1::STRUCT_LEN];
    body[0] = 1;
    body[427..459].copy_from_slice(&[7; 32]);
    body[459..491].copy_from_slice(&TOKEN_2022_PROGRAM.to_bytes());
    body[492..492 + evidence.len()].copy_from_slice(&evidence);
    body[936..944].copy_from_slice(&1000u64.to_le_bytes());
    body[1018..1118].copy_from_slice(
        &InventoryFeePolicyV1::creation_default(1000)
            .unwrap()
            .encode()
            .unwrap(),
    );
    let wire = [
        EVENT_CPI_PREFIX.as_slice(),
        &discriminator("event", "SovereignEligibilityCreatedV1"),
        &body,
    ]
    .concat();
    SovereignEligibilityCreatedV1::decode_cpi(&wire).unwrap();
    let authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let mut signer = account(
        Pubkey::new_from_array(authority.address),
        Pubkey::default(),
        vec![],
    );
    signer.is_signer = true;
    assert_eq!(
        sovereign_protocol_runtime::dispatch::process_coordinator(
            &ids.coordinator,
            &ids,
            &[signer.clone()],
            &wire
        )
        .is_ok(),
        cfg!(feature = "creation-eligibility-fixture"),
    );
    assert_eq!(
        process(&ids.coordinator, &ids, None, &[signer.clone()], &wire),
        if cfg!(feature = "creation-eligibility-fixture") {
            Ok(())
        } else {
            Err(ProgramError::InvalidInstructionData)
        },
    );
    for fault in [
        "signer",
        "writable",
        "executable",
        "key",
        "count",
        "program",
        "wire",
    ] {
        let mut child = signer.clone();
        let mut data = wire.clone();
        match fault {
            "signer" => child.is_signer = false,
            "writable" => child.is_writable = true,
            "executable" => child.executable = true,
            "key" => child.key = &TOKEN_2022_PROGRAM,
            "wire" => data.push(0),
            _ => {}
        }
        let accounts = if fault == "count" {
            vec![child.clone(), child]
        } else {
            vec![child]
        };
        assert!(
            process(
                if fault == "program" {
                    &ids.engine
                } else {
                    &ids.coordinator
                },
                &ids,
                None,
                &accounts,
                &data,
            )
            .is_err(),
            "{fault}"
        );
    }
}

fn account(key: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountInfo<'static> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        false,
        false,
        Box::leak(Box::new(1_000_000)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        false,
        0,
    )
}

struct Fixture {
    accounts: Vec<AccountInfo<'static>>,
    data: Vec<u8>,
    grant: OperationGrant,
}

#[cfg(feature = "business-cleanup-fixture")]
#[test]
fn cleanup_grants_are_operation_floor_payload_and_privilege_bound() {
    use sovereign_protocol_abi::business_cleanup as abi;
    let mut f = Fixture::new();
    f.accounts.truncate(abi::ACCOUNT_COUNT + 1);
    f.data = abi::PREFIX.to_vec();
    f.data.extend_from_slice(&7u64.to_le_bytes());
    f.grant.operation = abi::OPERATION;
    f.grant.installation = Pubkey::find_program_address(
        &[
            b"tool-installation",
            f.grant.business.as_ref(),
            ids().coordinator.as_ref(),
            f.accounts[2].key.as_ref(),
        ],
        &MASTER_PROGRAM,
    )
    .0;
    f.recommit();
    assert_eq!(authorize_cleanup(&ids(), &f.accounts, &f.data, 2), Ok(()));
    for length in 0..f.data.len() {
        assert!(authorize_cleanup(&ids(), &f.accounts, &f.data[..length], 2).is_err());
    }
    for byte in 0..f.data.len() {
        for bit in 0..8 {
            f.data[byte] ^= 1 << bit;
            assert!(authorize_cleanup(&ids(), &f.accounts, &f.data, 2).is_err());
            f.data[byte] ^= 1 << bit;
        }
    }
    for role in 0..f.accounts.len() {
        let mut changed = f.accounts.clone();
        changed[role].is_signer = !changed[role].is_signer;
        assert!(authorize_cleanup(&ids(), &changed, &f.data, 2).is_err());
        changed = f.accounts.clone();
        changed[role].is_writable = !changed[role].is_writable;
        assert!(authorize_cleanup(&ids(), &changed, &f.data, 2).is_err());
    }
    for height in 0..=u8::MAX {
        assert_eq!(
            authorize_cleanup(&ids(), &f.accounts, &f.data, usize::from(height)).is_ok(),
            height == 2
        );
    }
    f.grant.operation = CREATE_OPERATION;
    f.recommit();
    assert!(authorize_cleanup(&ids(), &f.accounts, &f.data, 2).is_err());
    f.grant.operation = abi::OPERATION;
    f.grant.installation = Pubkey::new_unique();
    f.recommit();
    assert!(authorize_cleanup(&ids(), &f.accounts, &f.data, 2).is_err());
}

#[cfg(feature = "business-settlement-fixture")]
#[test]
fn drain_grant_is_separate_from_creation_cleanup_and_binds_the_floor() {
    use sovereign_protocol_abi::business_settlement as abi;
    let mut f = Fixture::new();
    f.accounts.truncate(abi::DRAIN_ACCOUNT_COUNT + 1);
    f.data = [abi::DRAIN_PREFIX.as_slice(), &7u64.to_le_bytes()].concat();
    f.grant.operation = abi::DRAIN_OPERATION;
    f.grant.installation = Pubkey::find_program_address(
        &[
            b"tool-installation",
            f.grant.business.as_ref(),
            ids().coordinator.as_ref(),
            f.accounts[2].key.as_ref(),
        ],
        &MASTER_PROGRAM,
    )
    .0;
    f.recommit();
    assert_eq!(authorize_drain(&ids(), &f.accounts, &f.data, 2), Ok(()));
    assert!(authorize_cleanup(&ids(), &f.accounts, &f.data, 2).is_err());
    for size in 0..f.data.len() {
        assert!(authorize_drain(&ids(), &f.accounts, &f.data[..size], 2).is_err());
    }
    for byte in 0..f.data.len() {
        for bit in 0..8 {
            f.data[byte] ^= 1 << bit;
            assert!(authorize_drain(&ids(), &f.accounts, &f.data, 2).is_err());
            f.data[byte] ^= 1 << bit;
        }
    }
    for role in 0..f.accounts.len() {
        for signer in [true, false] {
            let mut changed = f.accounts.clone();
            if signer {
                changed[role].is_signer = !changed[role].is_signer;
            } else {
                changed[role].is_writable = !changed[role].is_writable;
            }
            assert!(authorize_drain(&ids(), &changed, &f.data, 2).is_err());
        }
    }
    for height in 0..=u8::MAX {
        assert_eq!(
            authorize_drain(&ids(), &f.accounts, &f.data, usize::from(height)).is_ok(),
            height == 2
        );
    }
    for operation in [1, 2] {
        f.grant.operation = operation;
        f.recommit();
        assert!(authorize_drain(&ids(), &f.accounts, &f.data, 2).is_err());
    }
    f.grant.operation = abi::DRAIN_OPERATION;
    f.grant.installation = Pubkey::new_unique();
    f.recommit();
    assert!(authorize_drain(&ids(), &f.accounts, &f.data, 2).is_err());
}

#[cfg(feature = "business-settlement-fixture")]
#[test]
fn finalization_grant_cannot_be_replaced_by_creation_drain_or_unused_cleanup() {
    use sovereign_protocol_abi::business_settlement as abi;
    let mut f = Fixture::new();
    f.accounts.truncate(abi::FINALIZE_ACCOUNT_COUNT + 1);
    f.data = [abi::FINALIZE_PREFIX.as_slice(), &7u64.to_le_bytes()].concat();
    f.grant.operation = abi::FINALIZE_OPERATION;
    f.grant.installation = Pubkey::find_program_address(
        &[
            b"tool-installation",
            f.grant.business.as_ref(),
            ids().coordinator.as_ref(),
            f.accounts[2].key.as_ref(),
        ],
        &MASTER_PROGRAM,
    )
    .0;
    f.recommit();
    let authorize = |accounts: &[AccountInfo<'_>], data: &[u8], height| {
        authorize_exit(
            &ids(),
            accounts,
            data,
            height,
            &abi::FINALIZE_PREFIX,
            abi::FINALIZE_ACCOUNT_COUNT,
            abi::FINALIZE_OPERATION,
        )
    };
    assert_eq!(authorize(&f.accounts, &f.data, 2), Ok(()));
    for height in 0..=u8::MAX {
        assert_eq!(
            authorize(&f.accounts, &f.data, usize::from(height)).is_ok(),
            height == 2
        );
    }
    for byte in 0..f.data.len() {
        f.data[byte] ^= 1;
        assert!(authorize(&f.accounts, &f.data, 2).is_err());
        f.data[byte] ^= 1;
    }
    for role in 0..f.accounts.len() {
        let mut changed = f.accounts.clone();
        changed[role].is_signer = !changed[role].is_signer;
        assert!(authorize(&changed, &f.data, 2).is_err());
        changed = f.accounts.clone();
        changed[role].is_writable = !changed[role].is_writable;
        assert!(authorize(&changed, &f.data, 2).is_err());
    }
    for operation in [1, 2, 3] {
        f.grant.operation = operation;
        f.recommit();
        assert!(authorize(&f.accounts, &f.data, 2).is_err());
    }
    f.grant.operation = abi::FINALIZE_OPERATION;
    f.grant.installation = Pubkey::new_unique();
    f.recommit();
    assert!(authorize(&f.accounts, &f.data, 2).is_err());
}

impl Fixture {
    fn new() -> Self {
        let business = Pubkey::new_from_array([60; 32]);
        let authority =
            Pubkey::find_program_address(&[AUTHORITY_SEED, business.as_ref()], &MASTER_PROGRAM).0;
        let mut creation: Vec<_> = (0..CREATION_ACCOUNTS)
            .map(|index| {
                let mut info = account(
                    Pubkey::new_from_array([100 + index as u8; 32]),
                    Pubkey::default(),
                    vec![],
                );
                info.is_writable = matches!(index, 0..=2 | 6..=11 | 13 | 19 | 20);
                info
            })
            .collect();
        creation[0].key = Box::leak(Box::new(authority));
        creation[0].is_signer = true;
        let mut data = CREATE_PREFIX.to_vec();
        data.extend_from_slice(&7_u64.to_le_bytes());
        data.extend_from_slice(&discriminator(
            "global",
            "create_sovereign_inventory_fee_policy_v1",
        ));
        data.resize(HEADER_LEN + 274, 0);
        let grant = OperationGrant {
            business,
            authority,
            tool: ids().coordinator,
            installation: Pubkey::find_program_address(
                &[
                    b"tool-installation",
                    business.as_ref(),
                    ids().coordinator.as_ref(),
                    creation[6].key.as_ref(),
                ],
                &MASTER_PROGRAM,
            )
            .0,
            ownership_epoch: 2,
            config_revision: 3,
            tool_revision: 4,
            nonce: 7,
            operation: CREATE_OPERATION,
            invocation_height: 2,
            payload_hash: payload_commitment(&data).unwrap(),
            accounts_hash: [0; 32],
        };
        let mut grant_account = account(
            grant.address(&MASTER_PROGRAM).0,
            MASTER_PROGRAM,
            vec![0; GRANT_LEN],
        );
        grant_account.is_signer = true;
        creation.insert(0, grant_account);
        let mut fixture = Self {
            accounts: creation,
            data,
            grant,
        };
        fixture.recommit();
        fixture
    }

    fn recommit(&mut self) {
        let metas: Vec<_> = self.accounts[1..]
            .iter()
            .map(|a| AccountMeta {
                pubkey: *a.key,
                is_signer: a.is_signer,
                is_writable: a.is_writable,
            })
            .collect();
        self.grant.accounts_hash = account_commitment(&metas).unwrap();
        self.grant.payload_hash = payload_commitment(&self.data).unwrap();
        self.accounts[0]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&self.grant.encode().unwrap());
    }

    fn authorize(&self, height: usize) -> ProgramResult {
        authorize_creation(&ids(), &self.accounts, &self.data, height).map(|_| ())
    }
}

#[test]
fn authorized_creation_forwards_only_original_accounts_and_payload() {
    let fixture = Fixture::new();
    let before = fixture.accounts[0].try_borrow_data().unwrap().to_vec();
    let (accounts, data) = authorize_creation(&ids(), &fixture.accounts, &fixture.data, 2).unwrap();
    assert_eq!(accounts.len(), CREATION_ACCOUNTS);
    assert_eq!(accounts.as_ptr(), fixture.accounts[1..].as_ptr());
    assert_eq!(data.as_ptr(), fixture.data[HEADER_LEN..].as_ptr());
    assert_eq!(
        fixture.accounts[0].try_borrow_data().unwrap().as_ref(),
        before
    );
}

#[test]
fn every_payload_bit_is_committed_and_all_wrong_lengths_reject() {
    let mut fixture = Fixture::new();
    for index in 0..fixture.data.len() {
        for bit in 0..8 {
            fixture.data[index] ^= 1 << bit;
            assert!(fixture.authorize(2).is_err(), "byte {index}, bit {bit}");
            fixture.data[index] ^= 1 << bit;
        }
    }
    for length in 0..fixture.data.len() {
        assert!(authorize_creation(&ids(), &fixture.accounts, &fixture.data[..length], 2).is_err());
    }
    fixture.data.push(0);
    fixture.recommit();
    assert!(fixture.authorize(2).is_err());
}

#[test]
fn account_order_identity_privileges_count_and_alias_are_committed() {
    let fixture = Fixture::new();
    for index in 1..fixture.accounts.len() {
        let mut changed = fixture.accounts.clone();
        changed[index].is_signer = !changed[index].is_signer;
        assert!(authorize_creation(&ids(), &changed, &fixture.data, 2).is_err());
        changed = fixture.accounts.clone();
        changed[index].is_writable = !changed[index].is_writable;
        assert!(authorize_creation(&ids(), &changed, &fixture.data, 2).is_err());
        changed = fixture.accounts.clone();
        changed[index].key = fixture.accounts[0].key;
        assert!(authorize_creation(&ids(), &changed, &fixture.data, 2).is_err());
        if index + 1 < changed.len() {
            changed = fixture.accounts.clone();
            changed.swap(index, index + 1);
            assert!(authorize_creation(&ids(), &changed, &fixture.data, 2).is_err());
        }
    }
    for count in 0..fixture.accounts.len() {
        assert!(authorize_creation(&ids(), &fixture.accounts[..count], &fixture.data, 2).is_err());
    }
    let mut extra = fixture.accounts.clone();
    extra.push(extra[1].clone());
    assert!(authorize_creation(&ids(), &extra, &fixture.data, 2).is_err());
}

#[test]
fn grant_requires_readonly_master_owned_pda_signature() {
    let fixture = Fixture::new();
    for case in 0..5 {
        let mut changed = fixture.accounts.clone();
        match case {
            0 => changed[0].is_signer = false,
            1 => changed[0].is_writable = true,
            2 => changed[0].executable = true,
            3 => changed[0].owner = fixture.accounts[1].owner,
            4 => changed[0].key = fixture.accounts[1].key,
            _ => unreachable!(),
        }
        assert!(authorize_creation(&ids(), &changed, &fixture.data, 2).is_err());
    }
}

#[test]
fn grant_operation_nonce_tool_and_actual_call_height_are_bound() {
    let mut fixture = Fixture::new();
    for height in 0..=255 {
        assert_eq!(fixture.authorize(height).is_ok(), height == 2);
    }
    for case in 0..3 {
        let original = fixture.grant.clone();
        match case {
            0 => fixture.grant.operation += 1,
            1 => fixture.grant.nonce += 1,
            2 => fixture.grant.tool = ids().engine,
            _ => unreachable!(),
        }
        fixture.recommit();
        assert!(fixture.authorize(2).is_err());
        fixture.grant = original;
    }
}

#[test]
fn issuer_commitment_cannot_substitute_actor_floor_or_installation() {
    for case in 0..6 {
        let mut fixture = Fixture::new();
        match case {
            0 => fixture.accounts[1].key = fixture.accounts[2].key,
            1 => fixture.accounts[1].is_signer = false,
            2 => fixture.accounts[1].is_writable = false,
            3 => fixture.accounts[7].key = fixture.accounts[8].key,
            4 => fixture.grant.installation = Pubkey::new_from_array([99; 32]),
            5 => {
                fixture.grant.installation = Pubkey::find_program_address(
                    &[
                        b"tool-installation",
                        fixture.grant.business.as_ref(),
                        ids().coordinator.as_ref(),
                        Pubkey::default().as_ref(),
                    ],
                    &MASTER_PROGRAM,
                )
                .0;
            }
            _ => unreachable!(),
        }
        fixture.recommit();
        assert!(fixture.authorize(2).is_err(), "case {case}");
    }
}

#[test]
fn raw_player_routes_and_unapproved_events_fail_closed() {
    let fixture = Fixture::new();
    for name in [
        "create_sovereign",
        "create_sovereign_inventory_fee_policy_v1",
        "swap_buy",
        "swap_sell",
        "close_sovereign",
        "unknown",
    ] {
        let data = discriminator("global", name);
        assert_eq!(
            process(&ids().coordinator, &ids(), None, &fixture.accounts, &data),
            Err(ProgramError::InvalidInstructionData)
        );
    }
    for name in ["BuyExecuted", "SellExecuted", "unknown"] {
        let mut data = EVENT_CPI_PREFIX.to_vec();
        data.extend_from_slice(&discriminator("event", name));
        assert_eq!(
            process(&ids().coordinator, &ids(), None, &[], &data),
            Err(ProgramError::InvalidInstructionData)
        );
    }
    for name in [
        "ProtocolInitialized",
        "SovereignInventoryFeePolicyCreatedV1",
    ] {
        let mut data = EVENT_CPI_PREFIX.to_vec();
        data.extend_from_slice(&discriminator("event", name));
        let expected =
            program_boundary::process_coordinator(&ids().coordinator, &ids(), &[], &data);
        assert!(expected.is_err());
        assert_ne!(expected, Err(ProgramError::InvalidInstructionData));
        assert_eq!(
            process(&ids().coordinator, &ids(), None, &[], &data),
            expected
        );
    }
}

#[test]
fn legacy_creation_policy_blocks_wrapped_requests_before_height_or_grant_access() {
    let fixture = Fixture::new();
    fixture.authorize(2).unwrap();
    let gate = sovereign_protocol_runtime::creation_funding::check_legacy_creation_policy();
    assert_eq!(
        process(
            &ids().coordinator,
            &ids(),
            None,
            &fixture.accounts,
            &fixture.data
        ),
        gate.clone().and(Err(ProgramError::UnsupportedSysvar))
    );
    if gate.is_err() {
        for account in &fixture.accounts {
            let _data = account.try_borrow_mut_data().unwrap();
            let _lamports = account.try_borrow_mut_lamports().unwrap();
            assert_eq!(
                process(
                    &ids().coordinator,
                    &ids(),
                    None,
                    &fixture.accounts,
                    &fixture.data
                ),
                Err(ProgramError::InvalidInstructionData)
            );
        }
        for length in CREATE_PREFIX.len()..fixture.data.len() {
            assert_eq!(
                process(
                    &ids().coordinator,
                    &ids(),
                    None,
                    &fixture.accounts,
                    &fixture.data[..length]
                ),
                Err(ProgramError::InvalidInstructionData)
            );
        }
    }
}

#[test]
fn committed_wrapper_cannot_authorize_other_instruction_kinds() {
    let mut fixture = Fixture::new();
    for name in [
        "swap_buy",
        "swap_sell",
        "create_sovereign",
        "initialize_protocol",
    ] {
        fixture.data[HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&discriminator("global", name));
        fixture.recommit();
        assert_eq!(
            fixture.authorize(2),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}

#[test]
fn bootstrap_remains_authenticated_and_native_height_is_not_faked() {
    let fixture = Fixture::new();
    assert_eq!(
        wm_tool_interface::invocation_height(),
        Err(ProgramError::UnsupportedSysvar)
    );
    assert_eq!(
        process(
            &ids().coordinator,
            &ids(),
            None,
            &fixture.accounts,
            &fixture.data
        ),
        sovereign_protocol_runtime::creation_funding::check_legacy_creation_policy()
            .and(Err(ProgramError::UnsupportedSysvar))
    );
    let data = discriminator("global", "initialize_protocol");
    assert_eq!(
        process(&ids().coordinator, &ids(), None, &[], &data),
        Err(ProgramError::InvalidInstructionData)
    );
    assert!(process(
        &ids().coordinator,
        &ids(),
        Some(&Pubkey::new_from_array([2; 32])),
        &[],
        &data
    )
    .is_err());
    for wrong in [Pubkey::default(), ids().engine] {
        assert_eq!(
            process(&wrong, &ids(), None, &fixture.accounts, &fixture.data),
            Err(ProgramError::IncorrectProgramId)
        );
    }
    for wrong in [
        ProgramIds {
            coordinator: Pubkey::new_from_array([9; 32]),
            engine: ids().engine,
        },
        ProgramIds {
            coordinator: ids().coordinator,
            engine: Pubkey::new_from_array([9; 32]),
        },
    ] {
        assert_eq!(
            process(
                &wrong.coordinator,
                &wrong,
                None,
                &fixture.accounts,
                &fixture.data
            ),
            Err(ProgramError::IncorrectProgramId)
        );
    }
}
