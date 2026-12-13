use super::*;
use crate::{
    business::BusinessRecord, installations::tests::packed_token, tests::account,
    treasury::ASSOCIATED_TOKEN,
};
use sovereign_protocol_abi::{
    accounts::{Lifecycle, TradingMode},
    encode_account,
    fee_policy::InventoryFeePolicyV1,
    primitives::FixedAscii,
};

pub(crate) fn fixture() -> (Pubkey, Vec<AccountInfo<'static>>, Vec<u8>) {
    let (master, original, _) = super::super::tests::fixture();
    let old = &original[14..];
    let mut c: Vec<_> = [0, 6, 7, 8, 9, 10, 11, 12, 13, 19, 20, 14, 15]
        .into_iter()
        .map(|role| old[role].clone())
        .collect();
    for (role, info) in c.iter_mut().enumerate() {
        info.is_writable = abi::writable(role);
    }
    let floor = SovereignV2 {
        account_version: 2,
        bump: 0,
        lifecycle: Lifecycle::Open,
        trading_mode: TradingMode::Public,
        creator_control_renounced: false,
        token_decimals: 0,
        display_name: FixedAscii {
            len: 0,
            bytes: [0; 32],
        },
        image_uri: FixedAscii {
            len: 0,
            bytes: [0; 200],
        },
        sovereign_id: 0,
        normalized_name_hash: [0; 32],
        creator: c[0].key.to_bytes(),
        token_mint: c[7].key.to_bytes(),
        token_program: c[11].key.to_bytes(),
        approved_token: old[3].key.to_bytes(),
        vetted_launcher: old[4].key.to_bytes(),
        launcher_verifier: old[5].key.to_bytes(),
        engine_pool: c[3].key.to_bytes(),
        sovereign_name: c[2].key.to_bytes(),
        engine_token_vault: c[6].key.to_bytes(),
        engine_gor_vault: c[5].key.to_bytes(),
        rent_refund_recipient: c[0].key.to_bytes(),
        base_price: 1,
        initial_spendable_inventory: 10,
        fee_policy: InventoryFeePolicyV1::creation_default(10).unwrap(),
        created_at: 0,
        closed_at: 0,
        event_sequence: 0,
        cumulative_cleanup_rent: 0,
        creator_token_recipient: [0; 32],
        gross_tokens_returned: 0,
        closure_token_transfer_fee: 0,
        net_tokens_returned: 0,
        vault_withheld_harvested_to_mint: 0,
        total_principal_gor_returned: 0,
        total_creator_fees_returned: 0,
        total_surplus_gor_returned: 0,
        pre_close_outstanding_settled_tokens: 0,
        final_creator_fees_accrued: 0,
        final_creator_fees_claimed: 0,
        highest_allocated_page_at_close: 0,
        remaining_bin_arrays: 0,
        remaining_vaults: 0,
        engine_pool_closed: false,
    };
    c[1] = account(
        *c[1].key,
        COORDINATOR,
        10_000_000,
        encode_account(&floor).unwrap(),
        false,
        true,
        false,
    );
    c[6] = account(
        *c[6].key,
        spl_token::ID,
        2_039_280,
        packed_token(*c[7].key, *c[3].key, 10),
        false,
        true,
        false,
    );
    c[8].try_borrow_mut_data().unwrap()[64..72].fill(0);
    let mut installed = bound_installation(&master, &original[6]).unwrap();
    installed.used = true;
    installed.obligations = 1;
    original[6]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&installed.encode().unwrap());
    let mut accounts: Vec<_> = [0, 1, 2, 3, 4, 6, 12, 13, 30]
        .into_iter()
        .map(|role| original[role].clone())
        .collect();
    accounts[6].is_writable = true;
    accounts.push(account(
        ASSOCIATED_TOKEN,
        bpf_loader::ID,
        1,
        vec![],
        false,
        false,
        true,
    ));
    accounts.extend(c);
    accounts.push(old[18].clone());
    accounts.push(original[5].clone());
    let mut data = vec![CLEANUP];
    for value in [0u64, 7, 7, 1, 1, 10, 0, 0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    (master, accounts, data)
}

fn reject(master: &Pubkey, accounts: &[AccountInfo<'_>], data: &[u8]) -> ProgramError {
    process(
        master,
        accounts,
        data,
        || Ok(Rent::default()),
        || Ok(1),
        |_, _, _| panic!("invalid cleanup reached CPI"),
    )
    .unwrap_err()
}

#[test]
fn cleanup_rejects_malformed_envelopes_privileges_quotes_and_custody() {
    let (master, accounts, data) = fixture();
    for size in 0..data.len() {
        assert_eq!(
            reject(&master, &accounts, &data[..size]),
            ProgramError::InvalidInstructionData
        );
    }
    assert_eq!(
        reject(&master, &accounts, &[data.as_slice(), &[0]].concat()),
        ProgramError::InvalidInstructionData
    );
    for size in 0..accounts.len() {
        assert_eq!(
            reject(&master, &accounts[..size], &data),
            ProgramError::NotEnoughAccountKeys
        );
    }
    for role in 0..25 {
        let (master, mut accounts, data) = fixture();
        accounts[role].is_writable = !accounts[role].is_writable;
        reject(&master, &accounts, &data);
        accounts[role].is_writable = !accounts[role].is_writable;
        accounts[role].is_signer = !accounts[role].is_signer;
        reject(&master, &accounts, &data);
    }
    for (offset, value, code) in [
        (1, 1u64, 101),
        (9, 8, 102),
        (17, 8, 131),
        (25, 2, 106),
        (33, 2, 123),
        (41, 11, 138),
        (49, u64::MAX, 138),
    ] {
        let (master, accounts, mut data) = fixture();
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        assert_eq!(
            reject(&master, &accounts, &data),
            ProgramError::Custom(code)
        );
    }
    for role in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 17, 18, 21, 22, 23, 24] {
        let (master, mut accounts, data) = fixture();
        accounts[role].key = Box::leak(Box::new(Pubkey::new_unique()));
        reject(&master, &accounts, &data);
    }
}

#[test]
fn cleanup_rejects_inconsistent_treasury_lifecycle_and_vault_counts() {
    for case in 0..4 {
        let (master, accounts, data) = fixture();
        let mut index = bound_index(&master, &accounts[2], &accounts[4]).unwrap();
        let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
        match case {
            0 => business.closing = true,
            1 => {
                index.closing = true;
                index.beneficiary = *accounts[0].key;
                index.epoch = 7;
            }
            2 => {
                business.closing = true;
                index.closing = true;
                index.beneficiary = *accounts[0].key;
                index.epoch = 8;
            }
            _ => index.open_vaults = 0,
        }
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&business.encode().unwrap());
        accounts[4]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&index.encode().unwrap());
        reject(&master, &accounts, &data);
    }
}

#[test]
fn cleanup_commits_operation_two_grant_without_certifying_failed_or_noop_cpi() {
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
                assert_eq!(ix.accounts.len(), 14);
                assert_eq!(ix.data, [&abi::PREFIX[..], &7u64.to_le_bytes()].concat());
                assert_eq!(
                    BusinessRecord::decode(&accounts[2].try_borrow_data()?)?.tool_nonce,
                    8
                );
                assert_eq!(
                    bound_index(&master, &accounts[2], &accounts[4])?.revision,
                    2
                );
                let installed = bound_installation(&master, &accounts[5])?;
                assert_eq!((installed.revision, installed.obligations), (2, 1));
                assert_eq!(
                    installed.cleanup_proof,
                    crate::installations::CleanupProof::None
                );
                for (seed, expected) in [(seeds[0], accounts[7].key), (seeds[1], accounts[10].key)]
                {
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
                        operation: abi::OPERATION,
                        nonce: 7,
                        payload: &ix.data,
                        accounts: &child[1..],
                        invocation_height: 2,
                    },
                )?;
                assert_eq!(grant.installation, *accounts[5].key);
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
        assert_eq!(
            bound_installation(&master, &accounts[5])
                .unwrap()
                .cleanup_proof,
            crate::installations::CleanupProof::None
        );
    }
}
