use super::*;
use crate::{
    assets::{mint_profile, AssetPolicy, NativePolicy, ASSET_POLICY_SEED, NATIVE_POLICY_SEED},
    business::BusinessRecord,
    installations::{
        tests::{fixture as stake_fixture, packed_token},
        STAKE_SEED,
    },
    tests::account,
    tools::{ToolRegistration, TOOL_SEED},
    treasury::{TreasuryIndex, INDEX_SEED, VAULT_RECORD_SEED},
};

pub(super) fn fixture() -> (Pubkey, Vec<AccountInfo<'static>>, Vec<u8>) {
    let (master, old, mut installed) = stake_fixture();
    let mut business = BusinessRecord::decode(&old[2].try_borrow_data().unwrap()).unwrap();
    business.treasury_enabled = true;
    old[2]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&business.encode().unwrap());
    let mut raw = vec![0; 274];
    raw[..8].copy_from_slice(&sovereign_protocol_abi::discriminator(
        "global",
        "create_sovereign_inventory_fee_policy_v1",
    ));
    raw[250..258].copy_from_slice(&10u64.to_le_bytes());
    raw[258..266].copy_from_slice(&10u64.to_le_bytes());
    raw[266..274].copy_from_slice(&1u64.to_le_bytes());
    let instruction = CoordinatorFeePolicyCreateInstruction::decode(&raw).unwrap();
    let schema = instruction.account_schema();
    let mut c: Vec<_> = (0..21)
        .map(|i| {
            account(
                Pubkey::new_unique(),
                system_program::ID,
                0,
                vec![],
                false,
                schema.declared[i].privileges.writable,
                false,
            )
        })
        .collect();
    c[0] = old[4].clone();
    c[0].is_writable = true;
    c[6].key = Box::leak(Box::new(Pubkey::new_from_array(
        CoordinatorPda::Sovereign { sovereign_id: 0 }
            .derive(&COORDINATOR.to_bytes())
            .unwrap()
            .address,
    )));
    c[12] = old[5].clone();
    c[13] = account(
        vault_address(c[0].key, c[12].key, &spl_token::ID),
        spl_token::ID,
        2_039_280,
        packed_token(*c[12].key, *c[0].key, 10),
        false,
        true,
        false,
    );
    c[14] = old[9].clone();
    c[15] = account(ENGINE, bpf_loader::ID, 1, vec![], false, false, true);
    c[16] = old[12].clone();
    c[18] = account(COORDINATOR, bpf_loader::ID, 1, vec![], false, false, true);
    installed.tool = COORDINATOR;
    installed.scope = StakeScope::Instance;
    installed.instance = *c[6].key;
    installed.principal = 10;
    let installation = installed.address(&master).0;
    installed.vault = Pubkey::find_program_address(&[STAKE_SEED, installation.as_ref()], &master).0;
    let policy = ToolRegistration {
        program: COORDINATOR,
        interface_version: 1,
        stake_scope: StakeScope::Instance,
        required_stake_units: 10,
        revision: 1,
        status: ToolStatus::Active,
    };
    let index = TreasuryIndex {
        business: *old[2].key,
        open_vaults: 1,
        revision: 1,
        beneficiary: Pubkey::default(),
        epoch: 0,
        closing: false,
        closed: false,
    };
    let asset_policy = AssetPolicy {
        mint: *c[12].key,
        profile: mint_profile(&c[12]).unwrap(),
        revision: 1,
        exit_only: false,
    };
    let grant = Pubkey::find_program_address(
        &[
            GRANT_SEED,
            old[2].key.as_ref(),
            COORDINATOR.as_ref(),
            &7u64.to_le_bytes(),
        ],
        &master,
    )
    .0;
    let mut record = vec![0; 112];
    record[..8].copy_from_slice(b"WMVLT001");
    record[8..10].copy_from_slice(&[1, 1]);
    record[10..42].copy_from_slice(old[2].key.as_ref());
    record[42..74].copy_from_slice(c[12].key.as_ref());
    record[74..106].copy_from_slice(spl_token::ID.as_ref());
    let mut accounts = vec![
        old[0].clone(),
        old[1].clone(),
        old[2].clone(),
        old[3].clone(),
        account(
            Pubkey::find_program_address(&[INDEX_SEED, old[2].key.as_ref()], &master).0,
            master,
            1_000_000,
            index.encode().unwrap().to_vec(),
            false,
            true,
            false,
        ),
        account(
            Pubkey::find_program_address(&[TOOL_SEED, COORDINATOR.as_ref()], &master).0,
            master,
            1_000_000,
            policy.encode().unwrap().to_vec(),
            false,
            false,
            false,
        ),
        account(
            installation,
            master,
            10_000_000,
            installed.encode().unwrap().to_vec(),
            false,
            true,
            false,
        ),
        old[5].clone(),
        old[11].clone(),
        account(
            installed.vault,
            spl_token::ID,
            2_039_280,
            packed_token(*old[5].key, installation, 10),
            false,
            false,
            false,
        ),
        account(
            Pubkey::find_program_address(&[NATIVE_POLICY_SEED], &master).0,
            master,
            1_000_000,
            NativePolicy {
                enabled: true,
                revision: 1,
            }
            .encode()
            .unwrap()
            .to_vec(),
            false,
            false,
            false,
        ),
        account(
            Pubkey::find_program_address(&[ASSET_POLICY_SEED, c[12].key.as_ref()], &master).0,
            master,
            1_000_000,
            asset_policy.encode().unwrap().to_vec(),
            false,
            false,
            false,
        ),
        account(
            Pubkey::find_program_address(
                &[VAULT_RECORD_SEED, old[2].key.as_ref(), c[12].key.as_ref()],
                &master,
            )
            .0,
            master,
            1_000_000,
            record,
            false,
            false,
            false,
        ),
        account(grant, system_program::ID, 0, vec![], false, true, false),
    ];
    accounts.extend(c);
    let mut data = vec![CREATE];
    for value in [0u64, 7, 7, 1, 1, 1, 1, 1, 100_000_000] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend(raw);
    (master, accounts, data)
}

fn reject(master: &Pubkey, accounts: &[AccountInfo<'_>], data: &[u8]) -> ProgramError {
    process(
        master,
        accounts,
        data,
        || panic!("invalid request reached rent"),
        || Ok(1),
        |_, _, _| panic!("invalid request reached CPI"),
    )
    .unwrap_err()
}

#[test]
fn owner_quotes_roles_policy_and_source_are_checked_before_cpi() {
    for offset in [1, 9, 17, 25, 33, 41, 49, 57] {
        let (master, accounts, mut data) = fixture();
        data[offset] ^= 1;
        reject(&master, &accounts, &data);
    }
    for role in 0..35 {
        let (master, mut accounts, data) = fixture();
        accounts[role].is_writable = !accounts[role].is_writable;
        assert_eq!(
            reject(&master, &accounts, &data),
            ProgramError::InvalidAccountData
        );
    }
    let (master, mut accounts, data) = fixture();
    accounts[0].is_signer = false;
    assert_eq!(
        reject(&master, &accounts, &data),
        ProgramError::MissingRequiredSignature
    );
    for role in [
        6,
        8,
        9,
        11,
        12,
        13,
        FIXED,
        FIXED + 6,
        FIXED + 13,
        FIXED + 15,
        FIXED + 18,
    ] {
        let (master, mut accounts, data) = fixture();
        accounts[role].key = Box::leak(Box::new(Pubkey::new_unique()));
        reject(&master, &accounts, &data);
    }
}

#[test]
fn malformed_envelopes_never_invoke() {
    let (master, accounts, data) = fixture();
    for size in 0..data.len() {
        assert_eq!(
            reject(&master, &accounts, &data[..size]),
            ProgramError::InvalidInstructionData
        );
    }
    for size in 0..accounts.len() {
        reject(&master, &accounts[..size], &data);
    }
}

#[test]
fn deficient_stakes_disabled_assets_and_used_installations_reject() {
    for case in 0..7 {
        let (master, accounts, data) = fixture();
        match case {
            0 => {
                let mut s = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
                s.creation_stake_units = 2;
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&s.encode().unwrap());
            }
            1 => {
                let mut s = bound_registration(&master, &accounts[5]).unwrap();
                s.required_stake_units = 11;
                accounts[5]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&s.encode().unwrap());
            }
            2 => {
                let mut s = bound_registration(&master, &accounts[5]).unwrap();
                s.status = ToolStatus::Disabled;
                accounts[5]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&s.encode().unwrap());
            }
            3 => {
                let mut s = bound_installation(&master, &accounts[6]).unwrap();
                s.used = true;
                s.obligations = 1;
                accounts[6]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&s.encode().unwrap());
            }
            4 => {
                accounts[10].try_borrow_mut_data().unwrap()[9] = 0;
            }
            5 => {
                accounts[11].try_borrow_mut_data().unwrap()[9] = 2;
            }
            6 => {
                accounts[FIXED + 13].try_borrow_mut_data().unwrap()[64..72]
                    .copy_from_slice(&9u64.to_le_bytes());
            }
            _ => unreachable!(),
        }
        reject(&master, &accounts, &data);
    }
}

#[test]
fn pre_cpi_state_commits_exact_grant_and_retains_floor_obligation() {
    for no_op in [false, true] {
        let (master, accounts, data) = fixture();
        let mut calls = 0;
        let result = process(
            &master,
            &accounts,
            &data,
            || Ok(Rent::default()),
            || Ok(1),
            |ix, infos, seeds| {
                calls += 1;
                if ix.program_id == system_program::ID {
                    let rent = Rent::default().minimum_balance(GRANT_LEN);
                    **infos[0].try_borrow_mut_lamports()? -= rent;
                    **infos[1].try_borrow_mut_lamports()? += rent;
                    infos[1].assign(&master);
                    *infos[1].try_borrow_mut_data()? =
                        Box::leak(vec![0; GRANT_LEN].into_boxed_slice());
                    return Ok(());
                }
                assert_eq!(ix.program_id, COORDINATOR);
                assert_eq!(ix.accounts.len(), 22);
                assert_eq!(
                    &ix.data[..16],
                    &[&b"WMSOV001"[..], &7u64.to_le_bytes()].concat()
                );
                assert_eq!(&ix.data[16..], &data[HEADER..]);
                assert_eq!(
                    BusinessRecord::decode(&accounts[2].try_borrow_data()?)?.tool_nonce,
                    8
                );
                assert_eq!(
                    bound_index(&master, &accounts[2], &accounts[4])?.revision,
                    2
                );
                let installed = bound_installation(&master, &accounts[6])?;
                assert!(installed.used);
                assert_eq!(installed.obligations, 1);
                assert_eq!(installed.cleanup_proof, CleanupProof::None);
                assert_eq!(installed.revision, 2);
                for (seed, expected) in [
                    (seeds[0], accounts[13].key),
                    (seeds[1], accounts[FIXED].key),
                ] {
                    assert_eq!(
                        Pubkey::create_program_address(seed, &master).unwrap(),
                        *expected
                    );
                }
                let child: Vec<_> = infos
                    .iter()
                    .zip(&ix.accounts)
                    .map(|(a, m)| {
                        let mut a = a.clone();
                        a.is_signer = m.is_signer;
                        a.is_writable = m.is_writable;
                        a
                    })
                    .collect();
                let grant = wm_tool_interface::validate_grant(
                    &child[0],
                    &wm_tool_interface::CallBinding {
                        master: &master,
                        tool: &COORDINATOR,
                        operation: 1,
                        nonce: 7,
                        payload: &ix.data,
                        accounts: &child[1..],
                        invocation_height: 2,
                    },
                )?;
                assert_eq!(grant.installation, *accounts[6].key);
                if no_op {
                    Ok(())
                } else {
                    Err(ProgramError::Custom(9999))
                }
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(
            result,
            Err(ProgramError::Custom(if no_op { 136 } else { 9999 }))
        );
    }
}
