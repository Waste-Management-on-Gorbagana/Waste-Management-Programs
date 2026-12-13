use super::*;
use crate::bin_page_allocation::{
    execute_coordinator_allocate_bin_page_with, execute_engine_allocate_bin_page_with,
    process_event_cpi,
};
use solana_system_interface::instruction::SystemInstruction;
use sovereign_protocol_abi::{
    accounts::{BinArray, ProtocolState},
    events::BinArrayAllocated,
    instructions::{CoordinatorInstruction, EngineInstruction},
    return_data::{decode_engine_return, AllocateBinPage, RuntimeReturn},
};

fn allocation_fixture(
    token_2022: bool,
    page_index: u32,
    prefunded: u64,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    let (ids, original) = fixture(token_2022);
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let mut raw = vec![0; ProtocolState::LEN];
    raw[..8].copy_from_slice(&discriminator("account", ProtocolState::NAME));
    raw[8] = ProtocolState::VERSION;
    let mut protocol: ProtocolState = decode_account(
        AccountView {
            address: &protocol_pda.address,
            owner: &ids.coordinator.to_bytes(),
            data: &raw,
        },
        &protocol_pda.address,
        &ids.coordinator.to_bytes(),
    )
    .unwrap();
    protocol.bump = protocol_pda.bump;
    let page = EnginePda::BinArray {
        sovereign: &original[1].key.to_bytes(),
        page_index,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let system = system_program::ID;
    let mut accounts = vec![
        info(
            Pubkey::new_from_array([41; 32]),
            system,
            vec![],
            100_000_000,
        ),
        info(
            Pubkey::new_from_array(protocol_pda.address),
            ids.coordinator,
            encode_account(&protocol).unwrap(),
            1,
        ),
        original[1].clone(),
        original[2].clone(),
        info(
            Pubkey::new_from_array(page.address),
            system,
            vec![],
            prefunded,
        ),
        original[3].clone(),
        original[4].clone(),
        original[10].clone(),
        info(system, solana_sdk_ids::native_loader::ID, vec![], 1),
        original[11].clone(),
        original[12].clone(),
    ];
    for (index, account) in accounts.iter_mut().enumerate() {
        account.is_signer = index == 0;
        account.is_writable = [0, 2, 3, 4].contains(&index);
        account.executable = [7, 8, 10].contains(&index);
    }
    (ids, accounts)
}

fn system_cpi(
    ids: &ProgramIds,
    instruction: &Instruction,
    infos: &[AccountInfo<'_>],
    seeds: &[&[&[u8]]],
) -> Result<(), ProgramError> {
    assert_eq!(instruction.program_id, system_program::ID);
    match bincode::deserialize(&instruction.data).unwrap() {
        SystemInstruction::Transfer { lamports } => {
            assert!(seeds.is_empty());
            **infos[0].try_borrow_mut_lamports()? -= lamports;
            **infos[1].try_borrow_mut_lamports()? += lamports;
        }
        SystemInstruction::Allocate { space } => {
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                *infos[0].key
            );
            *infos[0].try_borrow_mut_data()? =
                Box::leak(vec![0; space as usize].into_boxed_slice());
        }
        SystemInstruction::Assign { owner } => {
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                *infos[0].key
            );
            infos[0].assign(&owner);
        }
        other => panic!("unexpected system instruction {other:?}"),
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Tamper {
    Return,
    Page,
    Vault,
}

fn run_allocation(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    page_index: u32,
    fail_engine: bool,
    fail_event: bool,
    fail_system_at: Option<usize>,
    tamper: Option<Tamper>,
) -> Result<Option<BinArrayAllocated>, RuntimeError> {
    let mut event = None;
    let data = CoordinatorInstruction::AllocateBinPage { page_index }
        .encode()
        .unwrap();
    execute_coordinator_allocate_bin_page_with(
        &ids.coordinator,
        ids,
        accounts,
        &data,
        || Ok(Rent::default()),
        || Ok(clock()),
        |instruction, inner, seeds, _| {
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                *accounts[2].key
            );
            if fail_engine {
                return Err(RuntimeError::Program(ProgramError::Custom(71)));
            }
            let mut engine_accounts = inner[..7].to_vec();
            engine_accounts[0].is_signer = true;
            engine_accounts[0].is_writable = false;
            let mut returned = Vec::new();
            let mut system_calls = 0;
            execute_engine_allocate_bin_page_with(
                &ids.engine,
                ids,
                &engine_accounts,
                &instruction.data,
                || Ok(Rent::default()),
                |ix, infos, signer| {
                    system_calls += 1;
                    if Some(system_calls) == fail_system_at {
                        return Err(ProgramError::Custom(73));
                    }
                    system_cpi(ids, ix, infos, signer)
                },
                |data| returned.extend_from_slice(data),
            )?;
            let mut result = decode_engine_return::<AllocateBinPage>(
                Some(RuntimeReturn {
                    program: &ids.engine.to_bytes(),
                    data: &returned,
                }),
                &ids.engine.to_bytes(),
                &accounts[2].key.to_bytes(),
                &accounts[3].key.to_bytes(),
            )
            .map_err(RuntimeError::Return)?;
            match tamper {
                Some(Tamper::Return) => result.rent_funded += 1,
                Some(Tamper::Page) => accounts[4].try_borrow_mut_data().unwrap()[100] ^= 1,
                Some(Tamper::Vault) => accounts[6].try_borrow_mut_data().unwrap()[64] ^= 1,
                None => {}
            }
            Ok(result)
        },
        |instruction, _, seeds| {
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                *accounts[9].key
            );
            if fail_event {
                return Err(RuntimeError::Program(ProgramError::Custom(72)));
            }
            let mut authority = accounts[9].clone();
            authority.is_signer = true;
            process_event_cpi(&ids.coordinator, ids, &[authority], &instruction.data)?;
            event = Some(BinArrayAllocated::decode_cpi(&instruction.data).unwrap());
            Ok(())
        },
    )?;
    Ok(event)
}

#[test]
fn allocation_route_populates_page_and_refunds_prefunding_shortfall() {
    let rent = Rent::default().minimum_balance(BinArray::LEN).max(1);
    for token_2022 in [false, true] {
        for prefunded in [0, rent / 2, rent + 1] {
            let (ids, accounts) = allocation_fixture(token_2022, 1, prefunded);
            let payer_before = accounts[0].lamports();
            let event = run_allocation(&ids, &accounts, 1, false, false, None, None)
                .unwrap()
                .unwrap();
            let page: BinArray = load(&accounts, 4);
            let pool: EnginePoolV2 = load(&accounts, 3);
            let sovereign: SovereignV2 = load(&accounts, 2);
            let funded = rent.saturating_sub(prefunded);
            assert_eq!(accounts[0].lamports(), payer_before - funded);
            assert_eq!(accounts[4].lamports(), prefunded + funded);
            assert_eq!(page.rent_refund_recipient, accounts[0].key.to_bytes());
            assert_eq!((page.page_index, page.initialized_bins), (1, 128));
            for (offset, bin) in page.bins.iter().enumerate() {
                let expected = sovereign_engine_math::bin_capacity(
                    pool.bin_zero_capacity,
                    128 + offset as u16,
                )
                .unwrap();
                assert_eq!(
                    (bin.original_capacity, bin.tokens_remaining, bin.gor_locked),
                    (expected, expected, 0)
                );
            }
            assert_eq!(
                (pool.highest_allocated_page, pool.open_bin_array_count),
                (1, 2)
            );
            assert_eq!(sovereign.event_sequence, 13);
            assert_eq!(
                (
                    event.first_bin_index,
                    event.last_bin_index,
                    event.rent_funded
                ),
                (128, 255, funded)
            );
            assert_eq!(event.rent_payer, accounts[0].key.to_bytes());
        }
    }
}

#[test]
fn allocation_route_rejects_bad_inputs_before_cpi() {
    for case in [
        "paused",
        "duplicate",
        "gap",
        "wrong_page",
        "no_signature",
        "occupied",
    ] {
        let page_index = match case {
            "duplicate" => 0,
            "gap" => 2,
            _ => 1,
        };
        let (ids, mut accounts) = allocation_fixture(false, page_index, 0);
        match case {
            "paused" => {
                let mut protocol: ProtocolState = load(&accounts, 1);
                protocol.globally_paused = true;
                store(&accounts, 1, &protocol);
            }
            "wrong_page" => accounts[4].key = Box::leak(Box::new(Pubkey::new_unique())),
            "no_signature" => accounts[0].is_signer = false,
            "occupied" => {
                *accounts[4].try_borrow_mut_data().unwrap() = Box::leak(vec![1].into_boxed_slice())
            }
            _ => {}
        }
        let before: Vec<_> = accounts
            .iter()
            .map(crate::account_snapshot::Snapshot::read)
            .collect::<Result<_, _>>()
            .unwrap();
        let result = run_allocation(&ids, &accounts, page_index, true, false, None, None);
        assert!(result.is_err(), "{case}");
        assert_ne!(
            result,
            Err(RuntimeError::Program(ProgramError::Custom(71))),
            "{case}"
        );
        for (account, snapshot) in accounts.iter().zip(&before) {
            assert!(snapshot.matches(account).unwrap(), "{case}");
        }
    }
}

#[test]
fn allocation_route_propagates_engine_and_event_failures() {
    let (ids, accounts) = allocation_fixture(false, 1, 0);
    let before: Vec<_> = accounts
        .iter()
        .map(crate::account_snapshot::Snapshot::read)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        run_allocation(&ids, &accounts, 1, true, false, None, None),
        Err(RuntimeError::Program(ProgramError::Custom(71)))
    );
    for (account, snapshot) in accounts.iter().zip(&before) {
        assert!(snapshot.matches(account).unwrap());
    }
    let (ids, accounts) = allocation_fixture(false, 1, 0);
    assert_eq!(
        run_allocation(&ids, &accounts, 1, false, true, None, None),
        Err(RuntimeError::Program(ProgramError::Custom(72)))
    );
    for step in 1..=3 {
        let (ids, accounts) = allocation_fixture(false, 1, 0);
        assert_eq!(
            run_allocation(&ids, &accounts, 1, false, false, Some(step), None),
            Err(RuntimeError::Program(ProgramError::Custom(73))),
            "system CPI {step}"
        );
    }
}

#[test]
fn allocation_route_initializes_only_final_page_bins() {
    let (ids, accounts) = allocation_fixture(false, 48, 0);
    let mut pool: EnginePoolV2 = load(&accounts, 3);
    pool.highest_allocated_page = 47;
    pool.open_bin_array_count = 48;
    store(&accounts, 3, &pool);
    let event = run_allocation(&ids, &accounts, 48, false, false, None, None)
        .unwrap()
        .unwrap();
    let page: BinArray = load(&accounts, 4);
    let pool: EnginePoolV2 = load(&accounts, 3);
    assert_eq!((page.page_index, page.initialized_bins), (48, 106));
    assert_eq!((event.first_bin_index, event.last_bin_index), (6144, 6249));
    assert_eq!(
        (pool.highest_allocated_page, pool.open_bin_array_count),
        (48, 49)
    );
    for (offset, bin) in page.bins.iter().enumerate() {
        let expected = if offset < 106 {
            sovereign_engine_math::bin_capacity(pool.bin_zero_capacity, 6144 + offset as u16)
                .unwrap()
        } else {
            0
        };
        assert_eq!(
            (bin.original_capacity, bin.tokens_remaining, bin.gor_locked),
            (expected, expected, 0)
        );
    }
}

#[test]
fn allocation_route_preserves_token_2022_transfer_fee_amount() {
    for withheld in [0, 77] {
        let (ids, mut accounts) = allocation_fixture(true, 1, 0);
        let pool: EnginePoolV2 = load(&accounts, 3);
        let data = crate::token_vault::tests::account_bytes(
            Account {
                mint: Pubkey::new_from_array(pool.token_mint),
                owner: *accounts[3].key,
                amount: 807,
                delegate: None.into(),
                state: AccountState::Initialized,
                is_native: None.into(),
                delegated_amount: 0,
                close_authority: None.into(),
            },
            true,
            Some(withheld),
        );
        let lamports = Rent::default().minimum_balance(data.len());
        accounts[6] = info(*accounts[6].key, TOKEN_2022_PROGRAM, data, lamports);
        let before = accounts[6].try_borrow_data().unwrap().to_vec();
        run_allocation(&ids, &accounts, 1, false, false, None, None).unwrap();
        assert_eq!(accounts[6].try_borrow_data().unwrap().as_ref(), before);
    }
}

#[test]
fn allocation_route_preserves_v3_creation_evidence() {
    for admin in [false, true] {
        let (ids, mut accounts) = allocation_fixture(true, 1, 0);
        accounts[2] = crate::sovereign_account::tests::v3_fixture(&accounts[2], admin);
        let before = accounts[2].try_borrow_data().unwrap().to_vec();
        let event = run_allocation(&ids, &accounts, 1, false, false, None, None)
            .unwrap()
            .unwrap();
        let after = accounts[2].try_borrow_data().unwrap();
        assert_eq!(&after[..9], &before[..9]);
        assert_eq!(&after[384..804], &before[384..804]);
        let sovereign =
            crate::sovereign_account::load(&accounts[2], accounts[2].key, &ids.coordinator)
                .unwrap();
        assert_eq!(sovereign.event_sequence, 13);
        assert_eq!(event.header.sequence, 13);
    }
}

#[test]
fn allocation_route_rejects_mismatched_engine_effects() {
    for tamper in [Tamper::Return, Tamper::Page, Tamper::Vault] {
        let (ids, accounts) = allocation_fixture(false, 1, 0);
        assert_eq!(
            run_allocation(&ids, &accounts, 1, false, false, None, Some(tamper)),
            Err(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EngineStateMismatch
            ))
        );
    }
}

#[test]
fn engine_allocation_rejects_wrong_program_and_missing_accounts() {
    let ids = allocation_fixture(false, 1, 0).0;
    let data = EngineInstruction::AllocateBinPage { page_index: 1 }
        .encode()
        .unwrap();
    assert_eq!(
        execute_engine_allocate_bin_page_with(
            &ids.coordinator,
            &ids,
            &[],
            &data,
            || Ok(Rent::default()),
            |_, _, _| unreachable!(),
            |_| unreachable!()
        ),
        Err(RuntimeError::WrongProgram)
    );
    assert_eq!(
        execute_engine_allocate_bin_page_with(
            &ids.engine,
            &ids,
            &[],
            &data,
            || Ok(Rent::default()),
            |_, _, _| unreachable!(),
            |_| unreachable!()
        ),
        Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount
        ))
    );
}

#[test]
#[ignore = "replays saved isolated allocation validator receipts"]
fn verify_validator_allocation_receipts() {
    extern crate std;

    use crate::approval::tests::dumpster::{bytes, stored, write_new};
    use serde_json::{json, Value};
    use std::{fs, path::Path};

    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("allocation-fixture.json")).unwrap())
            .unwrap();
    let keys: Vec<Pubkey> = fixture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(keys.len(), 29);
    let ids = ProgramIds {
        coordinator: keys[16],
        engine: keys[17],
    };
    let start_page = fixture["startPage"].as_u64().unwrap_or(1);
    assert!(start_page == 1 || start_page == 48);
    let extra_page = EnginePda::BinArray {
        sovereign: &keys[19].to_bytes(),
        page_index: if start_page == 48 { 50 } else { 49 },
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let world_keys = [
        fixture["payer"].as_str().unwrap().parse().unwrap(),
        keys[2],
        keys[19],
        keys[21],
        fixture["page1"].as_str().unwrap().parse().unwrap(),
        fixture["page2"].as_str().unwrap().parse().unwrap(),
        keys[23],
        keys[24],
        keys[22],
        Pubkey::new_from_array(extra_page.address),
    ];
    let mut verified = Vec::new();
    let cases: &[(u32, bool, &str)] = if fixture["syntheticFeeVaultWithheld"].is_u64() {
        assert_eq!(start_page, 1);
        &[
            (1, true, "allocation-page-1-rollback"),
            (1, false, "allocation-page-1"),
        ]
    } else if start_page == 48 {
        &[
            (48, true, "allocation-page-48-rollback"),
            (48, false, "allocation-page-48"),
        ]
    } else {
        &[
            (1, true, "allocation-page-1-rollback"),
            (1, false, "allocation-page-1"),
            (2, true, "allocation-page-2-rollback"),
            (2, false, "allocation-page-2"),
        ]
    };
    for &(index, rollback, name) in cases {
        let receipt: Value = serde_json::from_slice(
            &fs::read(
                directory
                    .join("runtime-smoke")
                    .join(alloc::format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            receipt["error"],
            if rollback {
                json!({"InstructionError":[3,"InvalidInstructionData"]})
            } else {
                Value::Null
            }
        );
        let before = receipt["before"].as_array().unwrap();
        assert_eq!(before.len(), world_keys.len());
        let world: Vec<_> = world_keys
            .iter()
            .zip(before)
            .map(|(key, state)| {
                let mut account = info(
                    *key,
                    state["owner"].as_str().unwrap().parse().unwrap(),
                    bytes(&state["data"]),
                    state["lamports"].as_u64().unwrap(),
                );
                account.executable = state["executable"].as_bool().unwrap();
                account
            })
            .collect();
        **world[0].try_borrow_mut_lamports().unwrap() -= receipt["fee"].as_u64().unwrap();
        let fee_only: Vec<_> = world.iter().map(stored).collect();
        let mut engine = info(ids.engine, solana_sdk_ids::bpf_loader::ID, vec![], 1);
        engine.executable = true;
        let mut system = info(
            system_program::ID,
            solana_sdk_ids::native_loader::ID,
            vec![],
            1,
        );
        system.executable = true;
        let authority = info(keys[15], system_program::ID, vec![], 0);
        let mut coordinator = info(ids.coordinator, solana_sdk_ids::bpf_loader::ID, vec![], 1);
        coordinator.executable = true;
        let mut accounts = vec![
            world[0].clone(),
            world[1].clone(),
            world[2].clone(),
            world[3].clone(),
            world[if u64::from(index) == start_page { 4 } else { 5 }].clone(),
            world[6].clone(),
            world[7].clone(),
            engine,
            system,
            authority,
            coordinator,
        ];
        for (i, account) in accounts.iter_mut().enumerate() {
            account.is_signer = i == 0;
            account.is_writable = [0, 2, 3, 4].contains(&i);
        }
        let event_bytes = bytes(&receipt["event"]);
        let expected_event = BinArrayAllocated::decode_cpi(&event_bytes).unwrap();
        assert_eq!(
            expected_event.header.slot,
            receipt["slot"].as_u64().unwrap()
        );
        let event_clock = Clock {
            slot: expected_event.header.slot,
            unix_timestamp: expected_event.header.unix_timestamp,
            ..Clock::default()
        };
        let mut emitted = None;
        let mut engine_return = Vec::new();
        execute_coordinator_allocate_bin_page_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorInstruction::AllocateBinPage { page_index: index }
                .encode()
                .unwrap(),
            || Ok(Rent::default()),
            || Ok(event_clock),
            |instruction, inner, seeds, _| {
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *accounts[2].key
                );
                let mut engine_accounts = inner[..7].to_vec();
                engine_accounts[0].is_signer = true;
                engine_accounts[0].is_writable = false;
                execute_engine_allocate_bin_page_with(
                    &ids.engine,
                    &ids,
                    &engine_accounts,
                    &instruction.data,
                    || Ok(Rent::default()),
                    |ix, infos, signer| system_cpi(&ids, ix, infos, signer),
                    |data| engine_return.extend_from_slice(data),
                )?;
                decode_engine_return::<AllocateBinPage>(
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: &engine_return,
                    }),
                    &ids.engine.to_bytes(),
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes(),
                )
                .map_err(RuntimeError::Return)
            },
            |instruction, _, seeds| {
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *accounts[9].key
                );
                let mut authority = accounts[9].clone();
                authority.is_signer = true;
                process_event_cpi(&ids.coordinator, &ids, &[authority], &instruction.data)?;
                emitted = Some(instruction.data.clone());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(emitted.unwrap(), event_bytes);
        assert_eq!(engine_return, bytes(&receipt["engineReturn"]));
        let after = if rollback {
            fee_only
        } else {
            world.iter().map(stored).collect()
        };
        assert_eq!(json!(after), receipt["after"], "{name}");
        verified.push(name);
    }
    write_new(
        &directory
            .join("runtime-smoke")
            .join("allocation-native-oracle.json"),
        &json!({"verified": verified, "complete": true, "systemCpi": "mocked"}),
    );
}
