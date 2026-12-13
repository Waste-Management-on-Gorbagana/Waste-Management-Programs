use super::*;
use crate::business_settlement::drain::tests::{self as drain_tests, info, load, store};
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{
    accounts::{Bin, BinArray, EnginePoolV2, SovereignV2},
    AccountLayout,
};

fn request(index: u32, engine: bool) -> Vec<u8> {
    [
        if engine {
            abi::ENGINE_PAGE_PREFIX
        } else {
            abi::PAGE_PREFIX
        }
        .as_slice(),
        &index.to_le_bytes(),
    ]
    .concat()
}

fn fixture(
    count: u32,
) -> (
    ProgramIds,
    Vec<AccountInfo<'static>>,
    Vec<AccountInfo<'static>>,
) {
    let (ids, drained) = drain_tests::fixture(count.is_multiple_of(2));
    let mut pool: EnginePoolV2 = load(&drained, 2);
    pool.highest_allocated_page = count - 1;
    pool.open_bin_array_count = count;
    store(&drained, 2, &pool);
    drain_tests::execute(&drained, &ids, 0).unwrap();
    let recipient = info(Pubkey::new_unique(), system_program::ID, vec![], 1_000_000);
    let pages = (0..count)
        .map(|index| {
            let pda = EnginePda::BinArray {
                sovereign: &drained[1].key.to_bytes(),
                page_index: index,
            }
            .derive(&ids.engine.to_bytes())
            .unwrap();
            let payer = if index.is_multiple_of(2) {
                drained[0].key
            } else {
                recipient.key
            };
            let page = BinArray {
                sovereign: drained[1].key.to_bytes(),
                engine_pool: drained[2].key.to_bytes(),
                rent_refund_recipient: payer.to_bytes(),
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
            info(
                Pubkey::new_from_array(pda.address),
                ids.engine,
                encode_account(&page).unwrap(),
                Rent::default().minimum_balance(BinArray::LEN) + u64::from(index),
            )
        })
        .collect::<Vec<_>>();
    let mut c = vec![
        drained[1].clone(),
        drained[2].clone(),
        pages[0].clone(),
        drained[0].clone(),
        drained[3].clone(),
        drained[10].clone(),
        drained[11].clone(),
        drained[12].clone(),
    ];
    for (role, account) in c.iter_mut().enumerate() {
        account.is_writable = abi::page_writable(role);
        account.is_signer = false;
    }
    // Keep both immutable rent destinations available independently of the current cleanup caller.
    let payers = vec![drained[0].clone(), recipient];
    (ids, c, pages.into_iter().chain(payers).collect())
}

fn select(c: &mut [AccountInfo<'static>], pages_and_payers: &[AccountInfo<'static>], index: u32) {
    let count = pages_and_payers.len() - 2;
    c[2] = pages_and_payers[index as usize].clone();
    c[3] = pages_and_payers[count + index as usize % 2].clone();
    c[2].is_writable = true;
    c[3].is_writable = true;
    c[3].is_signer = index.is_multiple_of(2);
}

pub(in crate::business_settlement) fn execute(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    index: u32,
    mode: u8,
) -> Result<BusinessSovereignPageClosedV1, RuntimeError> {
    let mut event = None;
    coordinator_with(
        &ids.coordinator,
        ids,
        c,
        &request(index, false),
        || {
            Ok(Clock {
                slot: 102,
                unix_timestamp: 12346,
                ..Clock::default()
            })
        },
        |ix, infos, seeds| {
            if ix.program_id == ids.engine {
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[0].key
                );
                assert_eq!(ix.data, request(index, true));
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
                    &ix.data,
                    |page, recipient, owner| {
                        assert_eq!(owner, &ids.engine);
                        let pool: EnginePoolV2 = load(c, 1);
                        let floor =
                            crate::sovereign_account::load(&c[0], c[0].key, &ids.coordinator)
                                .unwrap();
                        assert_eq!(pool.open_bin_array_count + 1, floor.remaining_bin_arrays);
                        if mode == 3 {
                            return Ok(());
                        }
                        if mode == 4 {
                            return Err(RuntimeError::Program(ProgramError::Custom(997)));
                        }
                        let payout = page.lamports();
                        **recipient.try_borrow_mut_lamports().unwrap() += payout;
                        **page.try_borrow_mut_lamports().unwrap() = 0;
                        // Native AccountInfo fixtures lack runtime realloc metadata.
                        *page.try_borrow_mut_data().unwrap() = &mut [];
                        page.assign(&system_program::ID);
                        if mode == 5 {
                            **recipient.try_borrow_mut_lamports().unwrap() -= 1;
                        }
                        if mode == 6 {
                            c[4].try_borrow_mut_data().unwrap()[0] ^= 1;
                        }
                        if mode == 7 {
                            recipient.try_borrow_mut_data().unwrap()[0] ^= 1;
                        }
                        Ok(())
                    },
                )
            } else {
                assert_eq!(ix.program_id, ids.coordinator);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[6].key
                );
                if mode == 8 {
                    return Err(RuntimeError::Program(ProgramError::Custom(998)));
                }
                let mut signer = infos[0].clone();
                signer.is_signer = true;
                process_event(&ids.coordinator, ids, &[signer], &ix.data)?;
                event = Some(BusinessSovereignPageClosedV1::decode_cpi(&ix.data).unwrap());
                Ok(())
            }
        },
    )?;
    Ok(event.unwrap())
}

#[test]
fn every_page_count_closes_in_generated_order_with_exact_payer_conservation() {
    for count in 1..=49 {
        let (ids, mut c, pages) = fixture(count);
        let initial_floor: SovereignV2 = load(&c, 0);
        let initial_pool: EnginePoolV2 = load(&c, 1);
        let before = pages[count as usize..]
            .iter()
            .map(|a| u128::from(a.lamports()))
            .sum::<u128>();
        let total = pages[..count as usize]
            .iter()
            .map(|a| u128::from(a.lamports()))
            .sum::<u128>();
        let mut order = (0..count).collect::<Vec<_>>();
        let mut seed = u64::from(count);
        for j in (1..count as usize).rev() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            order.swap(j, seed as usize % (j + 1));
        }
        let mut recovered = 0u64;
        for (step, index) in order.into_iter().enumerate() {
            select(&mut c, &pages, index);
            let payout = c[2].lamports();
            let payer_before = c[3].lamports();
            let event = execute(&ids, &c, index, 0).unwrap();
            recovered += payout;
            assert_eq!(c[3].lamports(), payer_before + payout);
            assert!(account_close::closed(&c[2]));
            assert_eq!(event.page_index, index);
            assert_eq!(event.bin_array, c[2].key.to_bytes());
            assert_eq!(event.rent_refund_recipient, c[3].key.to_bytes());
            assert_eq!(event.recovered_lamports, payout);
            assert_eq!(event.previous_open_count, count - step as u32);
            assert_eq!(event.new_open_count, count - step as u32 - 1);
            assert_eq!(event.highest_allocated_page, count - 1);
            assert_eq!(event.cumulative_cleanup_rent, recovered);
            assert_eq!(
                event.header.sequence,
                initial_floor.event_sequence + step as u64 + 1
            );
            let mut expected_floor = initial_floor.clone();
            expected_floor.remaining_bin_arrays = event.new_open_count;
            expected_floor.cumulative_cleanup_rent = recovered;
            expected_floor.event_sequence = event.header.sequence;
            assert_eq!(load::<SovereignV2>(&c, 0), expected_floor);
            let mut expected_pool = initial_pool.clone();
            expected_pool.open_bin_array_count = event.new_open_count;
            assert_eq!(load::<EnginePoolV2>(&c, 1), expected_pool);
            assert!(execute(&ids, &c, index, 0).is_err());
            assert_eq!(load::<SovereignV2>(&c, 0), expected_floor);
        }
        let after = pages[count as usize..]
            .iter()
            .map(|a| u128::from(a.lamports()))
            .sum::<u128>();
        assert_eq!(after - before, total);
        assert_eq!(load::<SovereignV2>(&c, 0).remaining_vaults, 2);
        assert!(!load::<SovereignV2>(&c, 0).engine_pool_closed);
    }
}

#[test]
fn malformed_pages_privileges_payloads_and_live_state_fail_before_cpi() {
    let (ids, c, _) = fixture(49);
    let reject = |accounts: &[AccountInfo<'_>], data: &[u8]| {
        assert!(coordinator_with(
            &ids.coordinator,
            &ids,
            accounts,
            data,
            || Ok(Clock::default()),
            |_, _, _| panic!("CPI before rejection")
        )
        .is_err());
    };
    for role in 0..c.len() {
        let mut changed = c.clone();
        changed[role].is_writable = !changed[role].is_writable;
        reject(&changed, &request(0, false));
        if role != 3 {
            changed = c.clone();
            changed[role].is_signer = true;
            reject(&changed, &request(0, false));
        }
        changed = c.clone();
        changed[role].key = Box::leak(Box::new(Pubkey::new_unique()));
        reject(&changed, &request(0, false));
        changed = c.clone();
        changed[role].executable = !changed[role].executable;
        reject(&changed, &request(0, false));
    }
    for length in 0..12 {
        reject(&c, &request(0, false)[..length]);
    }
    reject(&c, &[request(0, false), vec![0]].concat());
    reject(&c, &request(49, false));
    reject(&c, &request(u32::MAX, false));
    for length in 0..c.len() {
        reject(&c[..length], &request(0, false));
    }
    let page: BinArray = load(&c, 2);
    for case in 0..6 {
        let mut altered = page.clone();
        match case {
            0 => altered.rent_refund_recipient = [99; 32],
            1 => altered.engine_pool = [99; 32],
            2 => altered.sovereign = [99; 32],
            3 => altered.page_index = 1,
            4 => altered.bump ^= 1,
            _ => altered.initialized_bins = 127,
        }
        store(&c, 2, &altered);
        reject(&c, &request(0, false));
    }
    store(&c, 2, &page);
    c[2].try_borrow_mut_data().unwrap()[BinArray::VERSION_OFFSET] = 0;
    reject(&c, &request(0, false));
    store(&c, 2, &page);
    let floor: SovereignV2 = load(&c, 0);
    for case in 0..8 {
        let mut altered = floor.clone();
        match case {
            0 => altered.lifecycle = Lifecycle::Open,
            1 => altered.remaining_bin_arrays = 0,
            2 => altered.remaining_bin_arrays -= 1,
            3 => altered.event_sequence = u64::MAX,
            4 => altered.creator_control_renounced = true,
            5 => altered.engine_pool_closed = true,
            6 => altered.highest_allocated_page_at_close = 49,
            _ => altered.remaining_vaults = 0,
        }
        store(&c, 0, &altered);
        reject(&c, &request(0, false));
    }
    store(&c, 0, &floor);
    let pool: EnginePoolV2 = load(&c, 1);
    for case in 0..7 {
        let mut altered = pool.clone();
        match case {
            0 => altered.pool_state = sovereign_protocol_abi::accounts::EngineState::Trading,
            1 => altered.spendable_token_reserve = 1,
            2 => altered.cumulative_creator_fees_claimed = 0,
            3 => altered.open_bin_array_count = 50,
            4 => altered.open_vault_count = 1,
            5 => altered.total_bins = 6251,
            _ => altered.highest_allocated_page = 49,
        }
        store(&c, 1, &altered);
        reject(&c, &request(0, false));
    }
    store(&c, 1, &pool);
    let gor: GorVault = load(&c, 4);
    for case in 0..3 {
        let mut altered = gor.clone();
        match case {
            0 => altered.vault_state = sovereign_protocol_abi::accounts::VaultState::Active,
            1 => altered.accounted_principal_gor = 1,
            _ => altered.bump ^= 1,
        }
        store(&c, 4, &altered);
        reject(&c, &request(0, false));
    }
    store(&c, 4, &gor);
    assert!(engine(&ids.engine, &ids, &c[..6], &request(0, true)).is_err());
    let (live_ids, live) = drain_tests::fixture(false);
    let mut undrained = c.clone();
    undrained[0] = live[1].clone();
    undrained[1] = live[2].clone();
    undrained[4] = live[3].clone();
    assert_eq!(live_ids.coordinator, ids.coordinator);
    reject(&undrained, &request(0, false));
}

#[test]
fn failed_noop_corrupt_and_event_cpis_never_report_page_cleanup_success() {
    for mode in 1..=8 {
        let (ids, mut c, pages) = fixture(1);
        select(&mut c, &pages, 0);
        *c[3].try_borrow_mut_data().unwrap() = Box::leak(vec![0; 65_536].into_boxed_slice());
        assert!(execute(&ids, &c, 0, mode).is_err(), "mode {mode}");
    }
}

#[test]
fn telemetry_saturates_but_actual_recipient_balance_and_event_sequence_do_not() {
    let (ids, c, _) = fixture(1);
    let mut floor: SovereignV2 = load(&c, 0);
    floor.cumulative_cleanup_rent = u64::MAX - 1;
    store(&c, 0, &floor);
    let before = c[3].lamports();
    *c[3].try_borrow_mut_data().unwrap() = Box::leak(vec![7; 65_536].into_boxed_slice());
    let recipient_data = c[3].try_borrow_data().unwrap().to_vec();
    let payout = c[2].lamports();
    let event = execute(&ids, &c, 0, 0).unwrap();
    assert_eq!(event.cumulative_cleanup_rent, u64::MAX);
    assert_eq!(c[3].lamports(), before + payout);
    assert_eq!(*c[3].try_borrow_data().unwrap(), recipient_data);
    let bytes = event.encode_cpi().unwrap();
    assert_eq!(bytes.len(), 209);
    for length in 0..bytes.len() {
        assert!(BusinessSovereignPageClosedV1::decode_cpi(&bytes[..length]).is_err());
    }
    assert!(process_event(&ids.coordinator, &ids, &[c[6].clone()], &bytes).is_err());
    let (ids, c, _) = fixture(1);
    **c[3].try_borrow_mut_lamports().unwrap() = u64::MAX;
    assert!(coordinator_with(
        &ids.coordinator,
        &ids,
        &c,
        &request(0, false),
        || Ok(Clock::default()),
        |_, _, _| panic!("overflow reached CPI")
    )
    .is_err());
}
