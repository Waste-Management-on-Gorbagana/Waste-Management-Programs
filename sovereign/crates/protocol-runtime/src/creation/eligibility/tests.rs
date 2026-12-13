use super::*;
use crate::{
    approval::tests::account, creation_eligibility::tests::Fixture as TokenFixture,
    decode_runtime_account,
};
use alloc::{vec, vec::Vec};
use solana_program_pack::Pack;
use sovereign_protocol_abi::{
    accounts::ProtocolState,
    admin_approval::AdminTokenDecisionV1,
    creation_eligibility::{CreationEligibilitySourceV1, CreationEvidenceV1},
    encode_account,
    instructions::CreateSovereignArgs,
    pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
};
use spl_token_2022::state::Account;

pub(crate) struct Fixture {
    pub(crate) ids: ProgramIds,
    pub(crate) accounts: Vec<AccountInfo<'static>>,
    pub(crate) args: CreateSovereignArgs,
    pub(crate) source: CreationEligibilitySourceV1,
}

pub(crate) fn copy(a: &AccountInfo<'_>) -> AccountInfo<'static> {
    let mut result = account(
        *a.key,
        *a.owner,
        a.lamports(),
        a.try_borrow_data().unwrap().to_vec(),
        a.executable,
    );
    result.is_signer = a.is_signer;
    result.is_writable = a.is_writable;
    result
}

pub(crate) fn snapshot(accounts: &[AccountInfo<'_>]) -> Vec<(u64, Vec<u8>)> {
    accounts
        .iter()
        .map(|a| (a.lamports(), a.try_borrow_data().unwrap().to_vec()))
        .collect()
}

impl Fixture {
    pub(crate) fn from_legacy(
        program: Pubkey,
        withheld: Option<u64>,
    ) -> (Self, PreparedSovereignCreation) {
        let mut result = None;
        crate::creation::tests::with_source_accounts(program, withheld, |outer, ids, data| {
            let legacy = prepare_sovereign_creation(&ids.coordinator, ids, outer, data).unwrap();
            let CoordinatorInstruction::CreateSovereign { args } =
                CoordinatorInstruction::decode(data).unwrap()
            else {
                unreachable!()
            };
            let mut accounts: Vec<_> = [0, 1, 2, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18]
                .into_iter()
                .map(|role| copy(&outer[role]))
                .collect();
            for pda in [
                OwnershipPda::Coordinator {
                    sovereign: &legacy.addresses().sovereign.address,
                }
                .derive(&ids.coordinator.to_bytes())
                .unwrap(),
                OwnershipPda::Engine {
                    engine_pool: &legacy.addresses().engine_pool.address,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap(),
            ] {
                let mut target = account(
                    Pubkey::new_from_array(pda.address),
                    solana_system_interface::program::ID,
                    77,
                    vec![],
                    false,
                );
                target.is_writable = true;
                accounts.push(target);
            }
            let mut token = TokenFixture::new();
            token.accounts[1] = copy(&accounts[9]);
            token.accounts[2] = copy(&accounts[11]);
            token.decision(true, 1, 1);
            token.change::<AdminTokenDecisionV1>(3, |d| {
                d.token_decimals = legacy.token().mint().base.decimals
            });
            accounts.push(copy(&token.accounts[3]));
            result = Some((
                Self {
                    ids: *ids,
                    accounts,
                    args,
                    source: CreationEligibilitySourceV1::Admin,
                },
                legacy,
            ));
        });
        result.unwrap()
    }

    pub(crate) fn recorded(source: CreationEligibilitySourceV1) -> Self {
        let (mut result, _) = Self::from_legacy(TOKEN_2022_PROGRAM, None);
        let mut token = TokenFixture::new();
        if source == CreationEligibilitySourceV1::Admin {
            token.decision(true, 1, 1);
        }
        result.accounts[1] = copy(&token.accounts[0]);
        result.accounts[9] = copy(&token.accounts[1]);
        result.accounts[11] = copy(&token.accounts[2]);
        result.accounts[18] = copy(&token.accounts[3]);
        if source == CreationEligibilitySourceV1::Dumpster {
            result.accounts.extend(token.accounts[4..].iter().map(copy));
        }
        let mut bytes = result.accounts[10].try_borrow_mut_data().unwrap();
        let mut base = Account::unpack(&bytes[..Account::LEN]).unwrap();
        base.mint = *result.accounts[9].key;
        Account::pack(base, &mut bytes[..Account::LEN]).unwrap();
        drop(bytes);
        result.source = source;
        result
    }

    pub(crate) fn data(&self) -> Vec<u8> {
        CoordinatorEligibilityCreateInstruction::CreateSovereignEligibilityV1 {
            source: self.source,
            args: self.args.clone(),
        }
        .encode()
        .unwrap()
    }

    fn prepare(&self) -> Result<PreparedEligibilityCreation, RuntimeError> {
        prepare_eligibility_creation(
            &self.ids.coordinator,
            &self.ids,
            &self.accounts,
            &self.data(),
        )
    }

    pub(crate) fn change<T: AccountLayout>(&self, role: usize, edit: impl FnOnce(&mut T)) {
        let a = &self.accounts[role];
        let mut value = decode_runtime_account(a, a.key, a.owner).unwrap();
        edit(&mut value);
        a.try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&value).unwrap());
    }
}

#[test]
fn admin_creation_planning_matches_legacy_financial_oracles_without_proof_accounts() {
    for (program, withheld) in [
        (LEGACY_TOKEN_PROGRAM, None),
        (TOKEN_2022_PROGRAM, None),
        (TOKEN_2022_PROGRAM, Some(777)),
    ] {
        let (f, legacy) = Fixture::from_legacy(program, withheld);
        let before = snapshot(&f.accounts);
        let eligible = f.prepare().unwrap();
        assert_eq!(snapshot(&f.accounts), before);
        assert_eq!(f.accounts.len(), 19);
        assert!(matches!(
            eligible.token().snapshot().evidence,
            CreationEvidenceV1::Admin(_)
        ));
        assert_eq!(eligible.terms(), legacy.terms());
        assert_eq!(eligible.addresses(), legacy.addresses());
        assert_eq!(eligible.source(), legacy.source());
        assert_eq!(
            eligible.initialize_pool_instruction().unwrap(),
            legacy.initialize_pool_instruction().unwrap()
        );
        for received in [
            0,
            3124,
            3125,
            f.args.min_initial_inventory_received,
            f.args.requested_inventory,
            u64::MAX,
        ] {
            assert_eq!(
                eligible.plan_initial_fee_policy_engine_state(received),
                legacy.plan_initial_fee_policy_engine_state(received)
            );
        }
    }
}

#[test]
fn recorded_dumpster_and_admin_plans_keep_distinct_evidence_and_identical_economics() {
    let admin = Fixture::recorded(CreationEligibilitySourceV1::Admin);
    let dumpster = Fixture::recorded(CreationEligibilitySourceV1::Dumpster);
    for f in [&admin, &dumpster] {
        let before = snapshot(&f.accounts);
        let _ = f.prepare().unwrap();
        assert_eq!(snapshot(&f.accounts), before);
        assert_eq!(
            crate::dispatch::process_coordinator(
                &f.ids.coordinator,
                &f.ids,
                &f.accounts,
                &f.data()
            ),
            Err(if cfg!(feature = "eligibility-sbf-fixture") {
                RuntimeError::Program(solana_program_error::ProgramError::UnsupportedSysvar)
            } else if cfg!(feature = "production-creation") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
            })
        );
        assert_eq!(snapshot(&f.accounts), before);
    }
    let admin = admin.prepare().unwrap();
    let dumpster = dumpster.prepare().unwrap();
    assert!(matches!(
        admin.token().snapshot().evidence,
        CreationEvidenceV1::Admin(_)
    ));
    assert!(matches!(
        dumpster.token().snapshot().evidence,
        CreationEvidenceV1::Dumpster(_)
    ));
    assert_eq!(dumpster.token().snapshot().admin_decision_revision, 0);
    assert_eq!(admin.terms(), dumpster.terms());
    assert_eq!(admin.addresses(), dumpster.addresses());
    assert_eq!(
        admin
            .plan_initial_fee_policy_engine_state(admin.terms().requested_inventory())
            .unwrap(),
        dumpster
            .plan_initial_fee_policy_engine_state(dumpster.terms().requested_inventory())
            .unwrap()
    );
}

#[cfg(feature = "production-eligibility")]
pub(crate) fn production_fixture(source: CreationEligibilitySourceV1) -> Fixture {
    let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let (ids, _) = crate::creation_eligibility::tests::production_test_ids(verifier);
    let hash = sovereign_protocol_abi::dumpster::production_policy_hash(
        &dumpster_graduation::policy_hash(),
    );
    let mut token = TokenFixture::with_verifier(ids, verifier, hash);
    if source == CreationEligibilitySourceV1::Admin {
        token.decision(true, 1, 1);
    }
    let mut f = Fixture::recorded(CreationEligibilitySourceV1::Dumpster);
    f.ids = ids;
    for (target, source) in [(1, 0), (9, 1), (11, 2), (18, 3)] {
        f.accounts[target] = copy(&token.accounts[source]);
    }
    for (target, source) in (19..26).zip(4..11) {
        f.accounts[target] = copy(&token.accounts[source]);
    }
    if source == CreationEligibilitySourceV1::Admin {
        f.accounts.truncate(19);
    }
    f.source = source;
    let protocol: ProtocolState =
        decode_runtime_account(&f.accounts[1], f.accounts[1].key, &ids.coordinator).unwrap();
    let terms = prepare_creation_terms(&protocol, &f.args).unwrap();
    let creator = f.accounts[0].key.to_bytes();
    let derived = derive_creation_addresses(&ids, &creator, &terms).unwrap();
    let ownership = [
        OwnershipPda::Coordinator {
            sovereign: &derived.sovereign.address,
        }
        .derive(&ids.coordinator.to_bytes())
        .unwrap(),
        OwnershipPda::Engine {
            engine_pool: &derived.engine_pool.address,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap(),
    ];
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    for (role, key) in [
        (3, derived.sovereign.address),
        (4, derived.name.address),
        (5, derived.engine_pool.address),
        (6, derived.page_zero.address),
        (7, derived.gor_vault.address),
        (8, derived.token_vault.address),
        (12, ids.engine.to_bytes()),
        (14, event.address),
        (15, ids.coordinator.to_bytes()),
        (16, ownership[0].address),
        (17, ownership[1].address),
    ] {
        let old = &f.accounts[role];
        let mut replacement = account(
            Pubkey::new_from_array(key),
            *old.owner,
            old.lamports(),
            old.try_borrow_data().unwrap().to_vec(),
            old.executable,
        );
        replacement.is_signer = old.is_signer;
        replacement.is_writable = old.is_writable;
        f.accounts[role] = replacement;
    }
    f
}

#[cfg(feature = "production-eligibility")]
#[test]
fn production_planning_uses_pinned_eligibility_without_mutation() {
    let f = production_fixture(CreationEligibilitySourceV1::Dumpster);
    let ids = f.ids;
    let before = snapshot(&f.accounts);
    let plan =
        prepare_production_eligibility_creation(&ids.coordinator, &ids, &f.accounts, &f.data())
            .unwrap();
    assert!(matches!(
        plan.token().snapshot().evidence,
        CreationEvidenceV1::Dumpster(_)
    ));
    assert_eq!(snapshot(&f.accounts), before);
    f.change::<sovereign_protocol_abi::accounts::LauncherVerifier>(21, |record| {
        record.approval_metadata_hash =
            sovereign_protocol_abi::dumpster::policy_hash(&dumpster_graduation::policy_hash());
    });
    assert!(prepare_production_eligibility_creation(
        &ids.coordinator,
        &ids,
        &f.accounts,
        &f.data(),
    )
    .is_err());
}

#[test]
fn eligibility_creation_denial_and_reactivation_apply_to_both_sources() {
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let mut f = Fixture::recorded(source);
        let admin = Fixture::recorded(CreationEligibilitySourceV1::Admin);
        f.accounts[18] = copy(&admin.accounts[18]);
        let _ = f.prepare().unwrap();
        f.change::<AdminTokenDecisionV1>(18, |d| {
            d.active = false;
            d.revision = 2;
        });
        assert!(f.prepare().is_err());
        f.change::<AdminTokenDecisionV1>(18, |d| {
            d.active = true;
            d.revision = 3;
            d.approval_generation = 2;
        });
        let reactivated = f.prepare().unwrap();
        assert_eq!(reactivated.token().snapshot().admin_decision_revision, 3);
        f.change::<ProtocolState>(1, |p| p.globally_paused = true);
        assert_eq!(
            f.prepare(),
            Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused))
        );
    }
    let mut f = Fixture::recorded(CreationEligibilitySourceV1::Admin);
    let absent = Fixture::recorded(CreationEligibilitySourceV1::Dumpster);
    f.accounts[18] = copy(&absent.accounts[18]);
    assert_eq!(
        f.prepare(),
        Err(RuntimeError::Coordinator(
            CoordinatorError::TokenNotApproved
        ))
    );
}

#[test]
fn eligibility_creation_rejects_context_roles_borrows_and_initialized_targets() {
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        let f = Fixture::recorded(source);
        assert_eq!(
            prepare_eligibility_creation(&f.ids.engine, &f.ids, &f.accounts, &f.data()),
            Err(RuntimeError::WrongProgram)
        );
        for count in 0..f.accounts.len() {
            assert!(prepare_eligibility_creation(
                &f.ids.coordinator,
                &f.ids,
                &f.accounts[..count],
                &f.data()
            )
            .is_err());
        }
        for role in 0..f.accounts.len() {
            for fault in ["key", "owner", "signer", "writable", "executable", "borrow"] {
                let mut f = Fixture::recorded(source);
                match fault {
                    "key" => {
                        f.accounts[role].key = if role == 10 {
                            f.accounts[5].key
                        } else {
                            &LEGACY_TOKEN_PROGRAM
                        }
                    }
                    "owner" => f.accounts[role].owner = &LEGACY_TOKEN_PROGRAM,
                    "signer" => f.accounts[role].is_signer = !f.accounts[role].is_signer,
                    "writable" => f.accounts[role].is_writable = !f.accounts[role].is_writable,
                    "executable" => f.accounts[role].executable = !f.accounts[role].executable,
                    _ => (),
                }
                // These roles only bind identities/privileges during read-only planning.
                if matches!(fault, "borrow" | "owner") && matches!(role, 2 | 11..=15) {
                    continue;
                }
                let before = snapshot(&f.accounts);
                let borrowed = f.accounts[role].clone();
                let held = (fault == "borrow").then(|| borrowed.try_borrow_mut_data().unwrap());
                assert!(f.prepare().is_err(), "{source:?} {role} {fault}");
                drop(held);
                assert_eq!(snapshot(&f.accounts), before);
            }
        }
        for role in (3..9).chain([16, 17]) {
            let mut f = Fixture::recorded(source);
            let old = &f.accounts[role];
            let mut occupied = account(*old.key, *old.owner, 77, vec![1], false);
            occupied.is_writable = true;
            f.accounts[role] = occupied;
            assert!(f.prepare().is_err());
        }
    }
}

#[test]
fn eligibility_creation_rechecks_terms_inventory_and_selected_source_without_fallback() {
    for source in [
        CreationEligibilitySourceV1::Admin,
        CreationEligibilitySourceV1::Dumpster,
    ] {
        for fault in 0..7 {
            let mut f = Fixture::recorded(source);
            match fault {
                0 => f.args.expected_sovereign_id += 1,
                1 => f.args.requested_inventory = 0,
                2 => f.args.min_initial_inventory_received = f.args.requested_inventory + 1,
                3 => f.args.base_price = 0,
                4 => {
                    f.args.display_name.len = 0;
                    f.args.display_name.bytes.fill(0);
                }
                5 => f.args.requested_inventory += 1,
                6 => {
                    f.args.expected_sovereign_id = u64::MAX;
                    f.change::<ProtocolState>(1, |p| p.sovereign_counter = u64::MAX);
                }
                _ => unreachable!(),
            }
            assert!(f.prepare().is_err(), "{source:?} {fault}");
        }
        let mut f = Fixture::recorded(source);
        f.source = match source {
            CreationEligibilitySourceV1::Admin => CreationEligibilitySourceV1::Dumpster,
            _ => CreationEligibilitySourceV1::Admin,
        };
        assert!(f.prepare().is_err());
    }
    let mut f = Fixture::recorded(CreationEligibilitySourceV1::Dumpster);
    let admin = Fixture::recorded(CreationEligibilitySourceV1::Admin);
    f.accounts[18] = copy(&admin.accounts[18]);
    let _ = load_creation_eligibility_v1(
        &f.ids,
        &[
            f.accounts[1].clone(),
            f.accounts[9].clone(),
            f.accounts[11].clone(),
            f.accounts[18].clone(),
        ],
        CreationEligibilitySourceV1::Admin,
    )
    .unwrap();
    f.accounts[23].try_borrow_mut_data().unwrap()[0] ^= 1;
    assert!(f.prepare().is_err());
    f.accounts.push(copy(&f.accounts[18]));
    assert!(f.prepare().is_err());
}
