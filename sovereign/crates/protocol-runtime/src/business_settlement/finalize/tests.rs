use super::*;
use crate::business_settlement::{
    drain::tests::{self as drain_tests, info, load, store},
    pages::tests as page_tests,
};
use sovereign_protocol_abi::{
    accounts::{Bin, BinArray, EnginePoolV2, SovereignV2},
    pda::EnginePda,
};

fn request() -> Vec<u8> {
    [abi::FINALIZE_PREFIX.as_slice(), &8u64.to_le_bytes()].concat()
}

fn fixture(
    count: u32,
    token_2022: bool,
    tokens: u64,
    gor: u64,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    fixture_with_evidence(count, token_2022, tokens, gor, None)
}

fn fixture_with_evidence(
    count: u32,
    token_2022: bool,
    tokens: u64,
    gor: u64,
    admin: Option<bool>,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    let (ids, mut d) = drain_tests::fixture(token_2022);
    let mut floor: SovereignV2 = load(&d, 1);
    let name_pda = CoordinatorPda::SovereignName {
        creator: &floor.creator,
        normalized_name_hash: &floor.normalized_name_hash,
    }
    .derive(&ids.coordinator.to_bytes())
    .unwrap();
    floor.sovereign_name = name_pda.address;
    store(&d, 1, &floor);
    if let Some(admin) = admin {
        d[1] = crate::sovereign_account::tests::v3_fixture(&d[1], admin);
    }
    let name = SovereignName {
        account_version: SovereignName::VERSION,
        bump: name_pda.bump,
        creator: floor.creator,
        normalized_name_hash: floor.normalized_name_hash,
        sovereign: d[1].key.to_bytes(),
        rent_refund_recipient: floor.creator,
    };
    let name_info = info(
        Pubkey::new_from_array(name_pda.address),
        ids.coordinator,
        encode_account(&name).unwrap(),
        Rent::default().minimum_balance(SovereignName::LEN),
    );
    let mut pool: EnginePoolV2 = load(&d, 2);
    pool.highest_allocated_page = count - 1;
    pool.open_bin_array_count = count;
    store(&d, 2, &pool);
    drain_tests::execute(&d, &ids, 0).unwrap();
    for index in 0..count {
        let pda = EnginePda::BinArray {
            sovereign: &d[1].key.to_bytes(),
            page_index: index,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let page = BinArray {
            sovereign: d[1].key.to_bytes(),
            engine_pool: d[2].key.to_bytes(),
            rent_refund_recipient: floor.creator,
            page_index: index,
            initialized_bins: (6250 - index * 128).min(128) as u16,
            account_version: BinArray::VERSION,
            bump: pda.bump,
            bins: [Bin {
                original_capacity: 8,
                tokens_remaining: 6,
                gor_locked: 1,
            }; 128],
        };
        let mut c = vec![
            d[1].clone(),
            d[2].clone(),
            info(
                Pubkey::new_from_array(pda.address),
                ids.engine,
                encode_account(&page).unwrap(),
                Rent::default().minimum_balance(BinArray::LEN),
            ),
            d[0].clone(),
            d[3].clone(),
            d[10].clone(),
            d[11].clone(),
            d[12].clone(),
        ];
        for (role, a) in c.iter_mut().enumerate() {
            a.is_writable = abi::page_writable(role);
            a.is_signer = false;
        }
        page_tests::execute(&ids, &c, index, 0).unwrap();
    }
    let mut c = vec![
        d[0].clone(),
        d[1].clone(),
        name_info,
        d[2].clone(),
        d[3].clone(),
        d[4].clone(),
        d[5].clone(),
        d[6].clone(),
        d[7].clone(),
        d[8].clone(),
        d[9].clone(),
        d[10].clone(),
        d[11].clone(),
        d[12].clone(),
    ];
    for (role, a) in c.iter_mut().enumerate() {
        a.is_writable = abi::finalize_writable(role);
        a.is_signer = role == 0;
    }
    c[5].try_borrow_mut_data().unwrap()[64..72].copy_from_slice(&tokens.to_le_bytes());
    **c[4].try_borrow_mut_lamports().unwrap() += gor;
    for role in abi::FINALIZE_CLOSED_ROLES {
        if role != 4 {
            **c[role].try_borrow_mut_lamports().unwrap() += (role as u64 + 1) * 11;
        }
    }
    (ids, c)
}

#[cfg(feature = "creation-eligibility")]
#[test]
fn v3_sources_complete_drain_pages_and_finalization_without_reapproval_accounts() {
    use sovereign_protocol_abi::accounts::SovereignV3;
    for (admin, token_2022) in [(true, false), (true, true), (false, true)] {
        for count in [1, 49] {
            let (ids, c) = fixture_with_evidence(count, token_2022, 11, 17, Some(admin));
            let floor: SovereignV3 = load(&c, 1);
            assert_eq!(floor.lifecycle, Lifecycle::Closed);
            assert_eq!(floor.remaining_bin_arrays, 0);
            assert_eq!(
                floor.eligibility.snapshot().admin_decision_revision,
                if admin { 3 } else { 0 }
            );
            assert_eq!(
                floor.eligibility.snapshot().source(),
                if admin {
                    sovereign_protocol_abi::creation_eligibility::CreationEligibilitySourceV1::Admin
                } else {
                    sovereign_protocol_abi::creation_eligibility::CreationEligibilitySourceV1::Dumpster
                }
            );
            assert!(c
                .iter()
                .all(|a| a.key.to_bytes() != floor.eligibility.snapshot().admin_decision));
            let before = c[0].lamports();
            let native = abi::FINALIZE_CLOSED_ROLES
                .iter()
                .map(|role| c[*role].lamports())
                .sum::<u64>();
            let event = execute(&ids, &c, 0).unwrap();
            assert!(abi::FINALIZE_CLOSED_ROLES
                .iter()
                .all(|role| account_close::closed(&c[*role])));
            assert_eq!(c[0].lamports(), before + native);
            assert_eq!(event.original_tokens_returned, 807);
            assert_eq!(event.original_principal_returned, 50);
            assert_eq!(event.original_creator_fees_returned, 10);
            assert_eq!(event.pre_close_outstanding_tokens, 200);
            assert_eq!(event.late_tokens_returned, 11);
            assert_eq!(event.late_gor_returned, 17);
            assert_eq!(event.native_returned, native);
            assert_eq!(
                event.total_cleanup_rent,
                floor.cumulative_cleanup_rent + native - 17
            );
            assert_eq!(event.header.sequence, floor.event_sequence + 1);
            assert_eq!(event.remaining_state_accounts, 0);
        }
    }
}

fn mock_close(
    account: &AccountInfo<'_>,
    recipient: &AccountInfo<'_>,
    owner: &Pubkey,
) -> Result<(), RuntimeError> {
    assert_eq!(account.owner, owner);
    **recipient.try_borrow_mut_lamports().unwrap() += account.lamports();
    **account.try_borrow_mut_lamports().unwrap() = 0;
    account.try_borrow_mut_data().unwrap().fill(0);
    // Native fixtures do not contain the runtime's realloc metadata.
    *account.try_borrow_mut_data().unwrap() = &mut [];
    account.assign(&system_program::ID);
    Ok(())
}

fn execute(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    mode: u8,
) -> Result<BusinessSovereignFinalizedV1, RuntimeError> {
    let mut event = None;
    let mut transfers = 0;
    let original_tokens =
        u64::from_le_bytes(c[5].try_borrow_data().unwrap()[64..72].try_into().unwrap());
    let original_authority = c[0].lamports();
    let original_gor = c[4].lamports();
    coordinator_with(
        &ids.coordinator,
        ids,
        c,
        &request(),
        || {
            Ok((
                Rent::default(),
                Clock {
                    slot: 103,
                    unix_timestamp: 12347,
                    ..Clock::default()
                },
            ))
        },
        |ix, infos, seeds| {
            if ix.program_id == ids.engine {
                assert_eq!(ix.data, abi::ENGINE_FINALIZE_PREFIX);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[1].key
                );
                if mode == 1 {
                    return Ok(());
                }
                if mode == 2 {
                    return Err(RuntimeError::Program(ProgramError::Custom(999)));
                }
                let child = infos
                    .iter()
                    .zip(&ix.accounts)
                    .map(|(a, meta)| {
                        let mut a = a.clone();
                        a.is_signer = meta.is_signer;
                        a.is_writable = meta.is_writable;
                        a
                    })
                    .collect::<Vec<_>>();
                engine_with(
                    &ids.engine,
                    ids,
                    &child,
                    || Ok(Rent::default()),
                    |ix, infos, seeds| {
                        assert_eq!(ix.program_id, *c[10].key);
                        assert_eq!(
                            Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                            *c[3].key
                        );
                        if ix.data[0] == 12 {
                            transfers += 1;
                            if mode == 3 {
                                return Ok(());
                            }
                            let amount = u64::from_le_bytes(ix.data[1..9].try_into().unwrap());
                            assert_eq!(amount, original_tokens);
                            for (role, debit) in [(0, true), (2, false)] {
                                let mut data = infos[role].try_borrow_mut_data().unwrap();
                                let before = u64::from_le_bytes(data[64..72].try_into().unwrap());
                                data[64..72].copy_from_slice(
                                    &(if debit {
                                        before - amount
                                    } else {
                                        before + amount
                                    })
                                    .to_le_bytes(),
                                );
                            }
                            if mode == 4 {
                                c[7].try_borrow_mut_data().unwrap()[0] ^= 1;
                            }
                            if mode == 5 {
                                **c[0].try_borrow_mut_lamports().unwrap() -= 1;
                            }
                            Ok(())
                        } else {
                            assert_eq!(ix.data, [9]);
                            assert_eq!(c[0].lamports(), original_authority);
                            assert_eq!(c[4].lamports(), original_gor);
                            assert_eq!(load::<EnginePoolV2>(c, 3).open_vault_count, 0);
                            assert_eq!(
                                &infos[0].try_borrow_data().unwrap()[64..72],
                                &0u64.to_le_bytes()
                            );
                            if mode == 6 {
                                return Ok(());
                            }
                            if mode == 7 {
                                return Err(RuntimeError::Program(ProgramError::Custom(997)));
                            }
                            mock_close(&infos[0], &infos[1], c[10].key)?;
                            if mode == 8 {
                                **c[4].try_borrow_mut_lamports().unwrap() += 1;
                            }
                            Ok(())
                        }
                    },
                    |a, recipient, owner| {
                        if mode == 9 {
                            return Ok(());
                        }
                        if mode == 10 {
                            return Err(RuntimeError::Program(ProgramError::Custom(996)));
                        }
                        mock_close(a, recipient, owner)
                    },
                )
            } else {
                assert_eq!(ix.program_id, ids.coordinator);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[12].key
                );
                assert!(abi::FINALIZE_CLOSED_ROLES
                    .iter()
                    .all(|role| account_close::closed(&c[*role])));
                if mode == 13 {
                    return Err(RuntimeError::Program(ProgramError::Custom(998)));
                }
                let mut signer = infos[0].clone();
                signer.is_signer = true;
                process_event(&ids.coordinator, ids, &[signer], &ix.data)?;
                event = Some(BusinessSovereignFinalizedV1::decode_cpi(&ix.data).unwrap());
                if mode == 14 {
                    **c[0].try_borrow_mut_lamports().unwrap() -= 1;
                }
                Ok(())
            }
        },
        |a, recipient, owner| {
            if mode == 11 {
                return Ok(());
            }
            if mode == 12 {
                return Err(RuntimeError::Program(ProgramError::Custom(995)));
            }
            mock_close(a, recipient, owner)
        },
    )?;
    assert_eq!(transfers, usize::from(original_tokens != 0));
    Ok(event.unwrap())
}

#[test]
fn complete_native_drain_pages_finalization_preserves_custody_and_original_history() {
    for count in [1, 49] {
        for token_2022 in [false, true] {
            for tokens in [0, 11] {
                for gor in [0, 17] {
                    let (ids, c) = fixture(count, token_2022, tokens, gor);
                    let floor: SovereignV2 = load(&c, 1);
                    let before = c[0].lamports();
                    let native = abi::FINALIZE_CLOSED_ROLES
                        .iter()
                        .map(|role| c[*role].lamports())
                        .sum::<u64>();
                    let mint_before = c[6].try_borrow_data().unwrap().to_vec();
                    let destination_rent = c[7].lamports();
                    let event = execute(&ids, &c, 0).unwrap();
                    assert!(abi::FINALIZE_CLOSED_ROLES
                        .iter()
                        .all(|role| account_close::closed(&c[*role])));
                    assert_eq!(c[0].lamports(), before + native);
                    assert_eq!(
                        u64::from_le_bytes(
                            c[7].try_borrow_data().unwrap()[64..72].try_into().unwrap()
                        ),
                        812 + tokens
                    );
                    assert_eq!(c[7].lamports(), destination_rent);
                    assert_eq!(*c[6].try_borrow_data().unwrap(), mint_before);
                    assert_eq!(event.late_tokens_returned, tokens);
                    assert_eq!(event.late_gor_returned, gor);
                    assert_eq!(event.native_returned, native);
                    assert_eq!(event.terminal_rent_recovered + gor, native);
                    assert_eq!(
                        event.total_cleanup_rent,
                        floor.cumulative_cleanup_rent + native - gor
                    );
                    assert_eq!(event.original_tokens_returned, 807);
                    assert_eq!(event.original_principal_returned, 50);
                    assert_eq!(event.original_creator_fees_returned, 10);
                    assert_eq!(event.original_gor_surplus, 3);
                    assert_eq!(event.pre_close_outstanding_tokens, 200);
                    assert_eq!(event.final_creator_fees_accrued, 30);
                    assert_eq!(event.final_creator_fees_claimed, 30);
                    assert_eq!(event.highest_allocated_page, count - 1);
                    assert_eq!(event.header.sequence, floor.event_sequence + 1);
                    assert_eq!(event.remaining_state_accounts, 0);
                    assert!(coordinator_with(
                        &ids.coordinator,
                        &ids,
                        &c,
                        &request(),
                        || Ok((Rent::default(), Clock::default())),
                        |_, _, _| panic!("replay CPI"),
                        mock_close
                    )
                    .is_err());
                }
            }
        }
    }
}

#[test]
fn finalization_rejects_missing_pages_aliases_privileges_locks_and_overflows_before_cpi() {
    let (ids, c) = fixture(1, false, 11, 17);
    let reject = |accounts: &[AccountInfo<'_>], data: &[u8]| {
        assert!(coordinator_with(
            &ids.coordinator,
            &ids,
            accounts,
            data,
            || Ok((Rent::default(), Clock::default())),
            |_, _, _| panic!("rejected input reached CPI"),
            |_, _, _| panic!("rejected input closed account")
        )
        .is_err());
    };
    for role in 0..c.len() {
        for case in 0..4 {
            let mut changed = c.clone();
            match case {
                0 => changed[role].key = Box::leak(Box::new(Pubkey::new_unique())),
                1 => changed[role].is_signer = !changed[role].is_signer,
                2 => changed[role].is_writable = !changed[role].is_writable,
                _ => changed[role].executable = !changed[role].executable,
            }
            reject(&changed, &request());
        }
    }
    for role in 1..c.len() {
        for previous in 0..role {
            let mut changed = c.clone();
            changed[role].key = changed[previous].key;
            reject(&changed, &request());
        }
    }
    for len in 0..request().len() {
        reject(&c, &request()[..len]);
    }
    reject(&c, &[request(), vec![0]].concat());
    for len in 0..c.len() {
        reject(&c[..len], &request());
    }
    let floor: SovereignV2 = load(&c, 1);
    let pool: EnginePoolV2 = load(&c, 3);
    for case in 0..7 {
        let mut changed = floor.clone();
        match case {
            0 => changed.remaining_bin_arrays = 1,
            1 => changed.event_sequence = u64::MAX,
            2 => changed.creator_control_renounced = true,
            3 => changed.remaining_vaults = 1,
            4 => changed.creator_token_recipient = [99; 32],
            5 => changed.engine_pool_closed = true,
            _ => changed.final_creator_fees_claimed += 1,
        }
        store(&c, 1, &changed);
        reject(&c, &request());
    }
    store(&c, 1, &floor);
    let mut changed = pool.clone();
    changed.open_bin_array_count = 1;
    store(&c, 3, &changed);
    reject(&c, &request());
    store(&c, 3, &pool);
    let mut owner: sovereign_protocol_abi::accounts::EngineOwnershipV1 = load(&c, 9);
    owner.authority.permanently_locked = true;
    owner.authority.ownership_revision = 1;
    store(&c, 9, &owner);
    reject(&c, &request());
    owner.authority.permanently_locked = false;
    owner.authority.ownership_revision = 0;
    store(&c, 9, &owner);
    let balance = c[0].lamports();
    **c[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
    reject(&c, &request());
    **c[0].try_borrow_mut_lamports().unwrap() = balance;
    let token_bytes = c[7].try_borrow_data().unwrap().to_vec();
    c[7].try_borrow_mut_data().unwrap()[64..72].copy_from_slice(&u64::MAX.to_le_bytes());
    reject(&c, &request());
    c[7].try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&token_bytes);
    assert!(engine(&ids.engine, &ids, &c[..12]).is_err());
}

#[test]
fn failed_noop_and_corrupt_finalization_cpis_never_report_success() {
    for mode in 1..=14 {
        let (ids, c) = fixture(1, false, 11, 17);
        assert!(execute(&ids, &c, mode).is_err(), "mode {mode}");
    }
}

#[test]
fn exact_capacity_succeeds_without_combining_original_and_late_returns() {
    let (ids, c) = fixture(1, false, u64::MAX - 812, 17);
    let native = abi::FINALIZE_CLOSED_ROLES
        .iter()
        .map(|role| c[*role].lamports())
        .sum::<u64>();
    **c[0].try_borrow_mut_lamports().unwrap() = u64::MAX - native;
    let event = execute(&ids, &c, 0).unwrap();
    assert_eq!(c[0].lamports(), u64::MAX);
    assert_eq!(
        u64::from_le_bytes(c[7].try_borrow_data().unwrap()[64..72].try_into().unwrap()),
        u64::MAX
    );
    assert_eq!(event.original_tokens_returned, 807);
    assert_eq!(event.late_tokens_returned, u64::MAX - 812);
    let (ids, c) = fixture(1, false, u64::MAX - 811, 0);
    assert!(matches!(
        prepare(&ids, &c, false, &Rent::default(), &Clock::default()),
        Err(RuntimeError::Program(ProgramError::ArithmeticOverflow))
    ));
    let (ids, c) = fixture(1, false, 0, 0);
    let native = abi::FINALIZE_CLOSED_ROLES
        .iter()
        .map(|role| c[*role].lamports())
        .sum::<u64>();
    **c[0].try_borrow_mut_lamports().unwrap() = u64::MAX - native + 1;
    assert!(matches!(
        prepare(&ids, &c, false, &Rent::default(), &Clock::default()),
        Err(RuntimeError::Program(ProgramError::ArithmeticOverflow))
    ));
}

#[test]
fn final_event_saturation_codec_and_zero_withheld_transfer_fee_rejection() {
    let (ids, c) = fixture(1, false, 0, 0);
    let mut floor: SovereignV2 = load(&c, 1);
    floor.cumulative_cleanup_rent = u64::MAX - 1;
    store(&c, 1, &floor);
    let event = execute(&ids, &c, 0).unwrap();
    assert_eq!(event.total_cleanup_rent, u64::MAX);
    let bytes = event.encode_cpi().unwrap();
    assert_eq!(bytes.len(), 342);
    for len in 0..bytes.len() {
        assert!(BusinessSovereignFinalizedV1::decode_cpi(&bytes[..len]).is_err());
    }
    assert!(process_event(&ids.coordinator, &ids, &[c[12].clone()], &bytes).is_err());
    let (ids, c) = fixture(1, true, 0, 0);
    let mut mint = crate::mint::tests::base_mint();
    mint.decimals = load::<EnginePoolV2>(&c, 3).token_decimals;
    *c[6].try_borrow_mut_data().unwrap() = Box::leak(
        crate::mint::tests::mint_bytes(
            mint,
            Some(spl_token_2022::extension::transfer_fee::TransferFeeConfig::default()),
        )
        .into_boxed_slice(),
    );
    assert!(matches!(
        prepare(&ids, &c, false, &Rent::default(), &Clock::default()),
        Err(RuntimeError::UnsupportedMintExtension)
    ));
}
