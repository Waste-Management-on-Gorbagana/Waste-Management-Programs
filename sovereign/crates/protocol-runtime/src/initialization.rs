use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    accounts::ProtocolState, errors::CoordinatorError, instructions::InitializeProtocolArgs,
    AccountLayout,
};

use crate::RuntimeError;

pub fn initialize_protocol(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    genesis_authority: &Pubkey,
    accounts: &[solana_account_info::AccountInfo<'_>],
    data: &[u8],
) -> Result<sovereign_protocol_abi::events::ProtocolInitialized, RuntimeError> {
    initialize_protocol_with(
        executing_program,
        ids,
        genesis_authority,
        &mut accounts.to_vec(),
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

fn initialize_protocol_with<'info>(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    genesis_authority: &Pubkey,
    accounts: &mut [solana_account_info::AccountInfo<'info>],
    data: &[u8],
    read_context: impl FnOnce() -> Result<
        (solana_sysvar::rent::Rent, solana_sysvar::clock::Clock),
        RuntimeError,
    >,
    mut invoke: impl FnMut(
        &solana_instruction::Instruction,
        &mut [solana_account_info::AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> Result<(), solana_program_error::ProgramError>,
) -> Result<sovereign_protocol_abi::events::ProtocolInitialized, RuntimeError> {
    use solana_program_error::ProgramError;
    use sovereign_protocol_abi::{
        encode_account,
        events::{ProtocolEventHeader, ProtocolInitialized},
        pda::CoordinatorPda,
    };
    let prepared =
        prepare_protocol_initialization(executing_program, ids, genesis_authority, accounts, data)?;
    let (rent, clock) = read_context()?;
    let minimum = rent.minimum_balance(ProtocolState::LEN).max(1);
    let previous_balance = accounts[2].try_lamports().map_err(RuntimeError::Program)?;
    let top_up = minimum.saturating_sub(previous_balance);
    let payer_balance = accounts[0]
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(top_up)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let mut state = prepared.state;
    state.protocol_event_sequence =
        state
            .protocol_event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::EventSequenceOverflow,
            ))?;
    let event = ProtocolInitialized {
        header: ProtocolEventHeader {
            event_version: 1,
            protocol_state: prepared.address.to_bytes(),
            sequence: state.protocol_event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        authority: state.authority,
        treasury: state.treasury,
        authorized_trader: state.authorized_trader,
        creation_fee_lamports: state.creation_fee_lamports,
        min_base_price: state.min_base_price,
        max_base_price: state.max_base_price,
        max_swap_fee_bps: state.max_swap_fee_bps,
        globally_paused: state.globally_paused,
        allowed_token_programs: state.allowed_token_programs,
        allowed_extension_count: state.allowed_extension_count,
        allowed_extension_ids: state.allowed_extension_ids,
        token_policy_version: state.token_policy_version,
    };
    let bytes = encode_account(&state).map_err(RuntimeError::Abi)?;
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let emission = solana_instruction::Instruction {
        program_id: ids.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            Pubkey::new_from_array(event_authority.address),
            true
        )],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    if top_up != 0 {
        invoke(
            &solana_system_interface::instruction::transfer(
                accounts[0].key,
                &prepared.address,
                top_up,
            ),
            accounts,
            &[],
        )
        .map_err(RuntimeError::Program)?;
    }
    let bump = [state.bump];
    let seeds: &[&[u8]] = &[b"protocol_state", &bump];
    invoke(
        &solana_system_interface::instruction::allocate(
            &prepared.address,
            ProtocolState::LEN as u64,
        ),
        accounts,
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    invoke(
        &solana_system_interface::instruction::assign(&prepared.address, &ids.coordinator),
        accounts,
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    if accounts[2].key != &prepared.address
        || accounts[2].owner != &ids.coordinator
        || accounts[2].executable
        || !accounts[2].is_writable
        || accounts[2].try_lamports().map_err(RuntimeError::Program)?
            != previous_balance.max(minimum)
        || accounts[0].try_lamports().map_err(RuntimeError::Program)? != payer_balance
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidAccountRelationship,
        ));
    }
    {
        let mut target = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if target.len() != ProtocolState::LEN || target.iter().any(|byte| *byte != 0) {
            return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
        }
        target.copy_from_slice(&bytes);
    }
    invoke(
        &emission,
        accounts,
        &[&[b"__event_authority", &[event_authority.bump]]],
    )
    .map_err(RuntimeError::Program)?;
    Ok(event)
}

pub fn process_initialized_event_cpi(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[solana_account_info::AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        expected_coordinator,
        accounts,
    )?;
    sovereign_protocol_abi::events::ProtocolInitialized::decode_cpi(data)
        .map_err(RuntimeError::Abi)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Preflight is not initialization; allocation, state commit and canonical event emission must be atomic"]
pub struct PreparedProtocolInitialization {
    state: ProtocolState,
    address: Pubkey,
}

impl PreparedProtocolInitialization {
    pub fn state(&self) -> &ProtocolState {
        &self.state
    }
    pub fn address(&self) -> &Pubkey {
        &self.address
    }
}

pub fn prepare_protocol_initialization(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    genesis_authority: &Pubkey,
    accounts: &[solana_account_info::AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedProtocolInitialization, RuntimeError> {
    use sovereign_protocol_abi::{
        account_metas::MetaError, instructions::CoordinatorInstruction, pda::CoordinatorPda,
    };
    let error = RuntimeError::Coordinator;
    if executing_program != &ids.coordinator
        || ids.coordinator == ids.engine
        || ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
    {
        return Err(RuntimeError::WrongProgram);
    }
    if genesis_authority == &Pubkey::default() {
        return Err(error(CoordinatorError::InvalidProtocolConfig));
    }
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| error(CoordinatorError::InvalidInstructionData))?;
    let CoordinatorInstruction::InitializeProtocol { ref args } = instruction else {
        return Err(RuntimeError::OperationMismatch);
    };
    if accounts.len() != 10 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    if accounts[1].key != genesis_authority {
        return Err(error(CoordinatorError::UnauthorizedAuthority));
    }
    let protocol = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let coordinator_data = solana_loader_v3_interface::get_program_data_address(&ids.coordinator);
    let engine_data = solana_loader_v3_interface::get_program_data_address(&ids.engine);
    let expected = [
        accounts[0].key.to_bytes(),
        genesis_authority.to_bytes(),
        protocol.address,
        coordinator_data.to_bytes(),
        ids.engine.to_bytes(),
        engine_data.to_bytes(),
        solana_sdk_ids::bpf_loader_upgradeable::ID.to_bytes(),
        solana_system_interface::program::ID.to_bytes(),
        event.address,
        ids.coordinator.to_bytes(),
    ];
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)?;
    if accounts[0].owner != &solana_system_interface::program::ID {
        return Err(error(CoordinatorError::InvalidOwner));
    }
    if !accounts[0]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .is_empty()
    {
        return Err(error(CoordinatorError::InvalidAccountRelationship));
    }
    if accounts[2].owner != &solana_system_interface::program::ID
        || !accounts[2]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::Program(
            solana_program_error::ProgramError::AccountAlreadyInitialized,
        ));
    }
    let state = initial_state(genesis_authority, protocol.bump, args)?;
    validate_immutable_core(&accounts[9], &accounts[3])?;
    validate_immutable_core(&accounts[4], &accounts[5])?;
    Ok(PreparedProtocolInitialization {
        state,
        address: Pubkey::new_from_array(protocol.address),
    })
}

pub(crate) fn validate_immutable_core(
    program: &solana_account_info::AccountInfo<'_>,
    program_data: &solana_account_info::AccountInfo<'_>,
) -> Result<(), RuntimeError> {
    use solana_loader_v3_interface::state::UpgradeableLoaderState;
    let error = RuntimeError::Coordinator;
    if program.owner != &solana_sdk_ids::bpf_loader_upgradeable::ID {
        return Err(error(CoordinatorError::UnsupportedLoader));
    }
    if program_data.owner != &solana_sdk_ids::bpf_loader_upgradeable::ID {
        return Err(error(CoordinatorError::InvalidOwner));
    }
    if !program.executable
        || program_data.executable
        || *program_data.key != solana_loader_v3_interface::get_program_data_address(program.key)
    {
        return Err(error(CoordinatorError::InvalidProgramData));
    }
    let bytes = program.try_borrow_data().map_err(RuntimeError::Program)?;
    if bytes.len() != UpgradeableLoaderState::size_of_program() {
        return Err(error(CoordinatorError::InvalidProgramData));
    }
    let state: UpgradeableLoaderState =
        bincode::deserialize(&bytes).map_err(|_| error(CoordinatorError::InvalidProgramData))?;
    if state
        != (UpgradeableLoaderState::Program {
            programdata_address: *program_data.key,
        })
    {
        return Err(error(CoordinatorError::InvalidProgramData));
    }
    let bytes = program_data
        .try_borrow_data()
        .map_err(RuntimeError::Program)?;
    let header = bytes
        .get(..UpgradeableLoaderState::size_of_programdata_metadata())
        .ok_or(error(CoordinatorError::InvalidProgramData))?;
    let state: UpgradeableLoaderState =
        bincode::deserialize(header).map_err(|_| error(CoordinatorError::InvalidProgramData))?;
    match state {
        UpgradeableLoaderState::ProgramData {
            upgrade_authority_address: None,
            ..
        } => Ok(()),
        UpgradeableLoaderState::ProgramData { .. } => {
            Err(error(CoordinatorError::CoreProgramNotImmutable))
        }
        _ => Err(error(CoordinatorError::InvalidProgramData)),
    }
}

fn initial_state(
    authority: &Pubkey,
    bump: u8,
    args: &InitializeProtocolArgs,
) -> Result<ProtocolState, RuntimeError> {
    let error = RuntimeError::Coordinator;
    if authority == &Pubkey::default() || args.treasury == [0; 32] {
        return Err(error(CoordinatorError::InvalidProtocolConfig));
    }
    if args.authorized_trader == [0; 32] {
        return Err(error(CoordinatorError::InvalidAuthorizedTrader));
    }
    if args.min_base_price == 0 || args.max_base_price < args.min_base_price {
        return Err(error(CoordinatorError::InvalidBasePriceBounds));
    }
    if !(10..=2_000).contains(&args.max_swap_fee_bps) || !args.max_swap_fee_bps.is_multiple_of(10) {
        return Err(error(CoordinatorError::InvalidMaximumSwapFee));
    }
    if args.allowed_token_programs & !3 != 0 {
        return Err(error(CoordinatorError::InvalidTokenProgramPolicy));
    }
    let state = ProtocolState {
        account_version: 1,
        bump,
        globally_paused: false,
        allowed_token_programs: args.allowed_token_programs,
        allowed_extension_count: args.allowed_extension_count,
        authority: authority.to_bytes(),
        pending_authority: [0; 32],
        treasury: args.treasury,
        authorized_trader: args.authorized_trader,
        authority_transfer_nonce: 0,
        authority_proposed_at: 0,
        authority_expires_at: 0,
        sovereign_counter: 0,
        creation_fee_lamports: args.creation_fee_lamports,
        min_base_price: args.min_base_price,
        max_base_price: args.max_base_price,
        max_swap_fee_bps: args.max_swap_fee_bps,
        token_policy_version: 1,
        allowed_extension_ids: args.allowed_extension_ids,
        protocol_event_sequence: 0,
    };
    state
        .validate_encoding()
        .map_err(|_| error(CoordinatorError::InvalidExtensionPolicy))?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use solana_account_info::AccountInfo;
    use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
    use sovereign_protocol_abi::{instructions::CoordinatorInstruction, pda::CoordinatorPda};

    fn with_accounts(
        test: impl FnOnce(&mut [AccountInfo<'_>], &crate::dispatch::ProgramIds, &Pubkey, &[u8]),
    ) {
        let ids = crate::dispatch::ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        let genesis = Pubkey::new_from_array([2; 32]);
        let loader = solana_sdk_ids::bpf_loader_upgradeable::ID;
        let system = solana_system_interface::program::ID;
        let protocol = CoordinatorPda::ProtocolState
            .derive(&ids.coordinator.to_bytes())
            .unwrap();
        let event = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .unwrap();
        let coordinator_data = get_program_data_address(&ids.coordinator);
        let engine_data = get_program_data_address(&ids.engine);
        let mut immutable = bincode::serialize(&UpgradeableLoaderState::ProgramData {
            slot: 777,
            upgrade_authority_address: None,
        })
        .unwrap();
        immutable.resize(
            UpgradeableLoaderState::size_of_programdata_metadata() + 8,
            0xa5,
        );
        let mut storage = alloc::vec![
            (
                Pubkey::new_from_array([1; 32]),
                system,
                true,
                true,
                false,
                1_000_000,
                Vec::new()
            ),
            (genesis, system, true, false, false, 1, Vec::new()),
            (
                Pubkey::new_from_array(protocol.address),
                system,
                false,
                true,
                false,
                333,
                Vec::new()
            ),
            (
                coordinator_data,
                loader,
                false,
                false,
                false,
                1,
                immutable.clone()
            ),
            (
                ids.engine,
                loader,
                false,
                false,
                true,
                1,
                bincode::serialize(&UpgradeableLoaderState::Program {
                    programdata_address: engine_data
                })
                .unwrap()
            ),
            (engine_data, loader, false, false, false, 1, immutable),
            (loader, system, false, false, true, 1, Vec::new()),
            (system, loader, false, false, true, 1, Vec::new()),
            (
                Pubkey::new_from_array(event.address),
                system,
                false,
                false,
                false,
                1,
                Vec::new()
            ),
            (
                ids.coordinator,
                loader,
                false,
                false,
                true,
                1,
                bincode::serialize(&UpgradeableLoaderState::Program {
                    programdata_address: coordinator_data
                })
                .unwrap()
            ),
        ];
        let mut infos: Vec<_> = storage
            .iter_mut()
            .map(
                |(key, owner, signer, writable, executable, balance, data)| {
                    AccountInfo::new(
                        key,
                        *signer,
                        *writable,
                        balance,
                        data,
                        owner,
                        *executable,
                        0,
                    )
                },
            )
            .collect();
        let wire = CoordinatorInstruction::InitializeProtocol { args: args() }
            .encode()
            .unwrap();
        test(&mut infos, &ids, &genesis, &wire);
    }

    fn snapshot(infos: &[AccountInfo<'_>]) -> Vec<(u64, Vec<u8>)> {
        infos
            .iter()
            .map(|account| {
                (
                    account.lamports(),
                    account.try_borrow_data().unwrap().to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn initialization_allocates_commits_and_emits_or_propagates_failure() {
        use solana_program_error::ProgramError;
        use solana_system_interface::{instruction as system, instruction::SystemInstruction};
        use sovereign_protocol_abi::events::ProtocolInitialized;
        for case in [
            "fresh",
            "prefunded",
            "funded",
            "surplus",
            "rent_free",
            "fund_fail",
            "allocate_fail",
            "assign_fail",
            "emit_fail",
            "noop_fund",
            "noop_allocate",
            "noop_assign",
            "dirty_allocate",
            "insufficient",
            "context",
            "borrow",
        ] {
            with_accounts(|original, ids, genesis, wire| {
                let mut storage: Vec<_> = original
                    .iter()
                    .map(|account| {
                        (
                            *account.key,
                            *account.owner,
                            account.is_signer,
                            account.is_writable,
                            account.executable,
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                let rent = if case == "rent_free" {
                    solana_sysvar::rent::Rent::free()
                } else {
                    solana_sysvar::rent::Rent::default()
                };
                let minimum = rent.minimum_balance(ProtocolState::LEN).max(1);
                let initial = match case {
                    "prefunded" => 333,
                    "funded" => minimum,
                    "surplus" => minimum + 77,
                    _ => 0,
                };
                storage[0].5 = if case == "insufficient" {
                    0
                } else {
                    10_000_000
                };
                storage[2].5 = initial;
                let address = *original[2].key;
                let coordinator = ids.coordinator;
                let mut allocated_data = alloc::vec![0; ProtocolState::LEN];
                let mut allocated_balance = 0;
                let allocated = AccountInfo::new(
                    &address,
                    false,
                    true,
                    &mut allocated_balance,
                    &mut allocated_data,
                    &coordinator,
                    false,
                    0,
                );
                let mut infos: Vec<_> = storage
                    .iter_mut()
                    .map(
                        |(key, owner, signer, writable, executable, balance, data)| {
                            AccountInfo::new(
                                key,
                                *signer,
                                *writable,
                                balance,
                                data,
                                owner,
                                *executable,
                                0,
                            )
                        },
                    )
                    .collect();
                let before = snapshot(&infos);
                let mut calls = Vec::new();
                let borrowed = if case == "borrow" {
                    Some(allocated.try_borrow_data().unwrap())
                } else {
                    None
                };
                let clock = solana_sysvar::clock::Clock {
                    slot: 777,
                    unix_timestamp: -30,
                    ..Default::default()
                };
                let mut expected = initial_state(
                    genesis,
                    CoordinatorPda::ProtocolState
                        .derive(&coordinator.to_bytes())
                        .unwrap()
                        .bump,
                    &args(),
                )
                .unwrap();
                expected.protocol_event_sequence = 1;
                let expected_bytes = sovereign_protocol_abi::encode_account(&expected).unwrap();
                let result = initialize_protocol_with(
                    &coordinator,
                    ids,
                    genesis,
                    &mut infos,
                    wire,
                    || {
                        if case == "context" {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok((rent.clone(), clock.clone()))
                        }
                    },
                    |instruction, accounts, seeds| {
                        if instruction.program_id == coordinator {
                            calls.push("emit");
                            assert_eq!(&**accounts[2].try_borrow_data().unwrap(), expected_bytes);
                            assert_eq!(
                                instruction.accounts,
                                alloc::vec![solana_instruction::AccountMeta::new_readonly(
                                    *accounts[8].key,
                                    true
                                )]
                            );
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                *accounts[8].key
                            );
                            let event = ProtocolInitialized::decode_cpi(&instruction.data).unwrap();
                            assert_eq!(event.header.protocol_state, address.to_bytes());
                            assert_eq!(
                                (
                                    event.header.sequence,
                                    event.header.slot,
                                    event.header.unix_timestamp
                                ),
                                (1, 777, -30)
                            );
                            macro_rules! same_fields { ($($field:ident),* $(,)?) => { $(assert_eq!(event.$field, expected.$field);)* }; }
                            same_fields!(
                                authority,
                                treasury,
                                authorized_trader,
                                creation_fee_lamports,
                                min_base_price,
                                max_base_price,
                                max_swap_fee_bps,
                                globally_paused,
                                allowed_token_programs,
                                allowed_extension_count,
                                allowed_extension_ids,
                                token_policy_version
                            );
                            let mut authority = accounts[8].clone();
                            assert!(process_initialized_event_cpi(
                                &coordinator,
                                &coordinator,
                                core::slice::from_ref(&authority),
                                &instruction.data
                            )
                            .is_err());
                            authority.is_signer = true;
                            crate::dispatch::process_coordinator(
                                &coordinator,
                                ids,
                                &[authority],
                                &instruction.data,
                            )
                            .unwrap();
                            return if case == "emit_fail" {
                                Err(ProgramError::Custom(4321))
                            } else {
                                Ok(())
                            };
                        }
                        assert_eq!(instruction.program_id, solana_system_interface::program::ID);
                        match bincode::deserialize::<SystemInstruction>(&instruction.data).unwrap()
                        {
                            SystemInstruction::Transfer { lamports } => {
                                calls.push("fund");
                                assert!(seeds.is_empty());
                                assert_eq!(lamports, minimum.saturating_sub(initial));
                                assert_eq!(
                                    instruction,
                                    &system::transfer(accounts[0].key, &address, lamports)
                                );
                                if case == "fund_fail" {
                                    return Err(ProgramError::Custom(4321));
                                }
                                if case != "noop_fund" {
                                    **accounts[0].try_borrow_mut_lamports()? -= lamports;
                                    **accounts[2].try_borrow_mut_lamports()? += lamports;
                                }
                            }
                            SystemInstruction::Allocate { space } => {
                                calls.push("allocate");
                                assert_eq!(
                                    instruction,
                                    &system::allocate(&address, ProtocolState::LEN as u64)
                                );
                                assert_eq!(space, ProtocolState::LEN as u64);
                                assert_eq!(
                                    Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                    address
                                );
                                if case == "allocate_fail" {
                                    return Err(ProgramError::Custom(4321));
                                }
                                if case != "noop_allocate" {
                                    accounts[2].data = allocated.data.clone();
                                }
                                if case == "dirty_allocate" {
                                    accounts[2].try_borrow_mut_data()?[0] = 1;
                                }
                            }
                            SystemInstruction::Assign { owner } => {
                                calls.push("assign");
                                assert_eq!(instruction, &system::assign(&address, &coordinator));
                                assert_eq!(owner, coordinator);
                                assert_eq!(
                                    Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                    address
                                );
                                if case == "assign_fail" {
                                    return Err(ProgramError::Custom(4321));
                                }
                                if case != "noop_assign" {
                                    accounts[2].owner = &coordinator;
                                }
                            }
                            _ => panic!("unexpected System instruction"),
                        }
                        Ok(())
                    },
                );
                drop(borrowed);
                if ["fresh", "prefunded", "funded", "surplus", "rent_free"].contains(&case) {
                    let event = result.unwrap();
                    assert_eq!(event.header.event_version, 1);
                    assert_eq!(
                        calls,
                        if initial < minimum {
                            alloc::vec!["fund", "allocate", "assign", "emit"]
                        } else {
                            alloc::vec!["allocate", "assign", "emit"]
                        }
                    );
                    assert_eq!(infos[2].lamports(), initial.max(minimum));
                    assert_eq!(
                        infos[0].lamports(),
                        10_000_000 - minimum.saturating_sub(initial)
                    );
                    assert_eq!(infos[2].owner, &coordinator);
                    assert_eq!(&**infos[2].try_borrow_data().unwrap(), expected_bytes);
                    assert_eq!(
                        initialize_protocol_with(
                            &coordinator,
                            ids,
                            genesis,
                            &mut infos,
                            wire,
                            || panic!("repeat initialization must fail before sysvars"),
                            |_, _, _| panic!("repeat initialization must not invoke")
                        ),
                        Err(RuntimeError::Program(
                            ProgramError::AccountAlreadyInitialized
                        ))
                    );
                } else {
                    let expected_error = match case {
                        "context" => RuntimeError::Program(ProgramError::UnsupportedSysvar),
                        "insufficient" => RuntimeError::Program(ProgramError::InsufficientFunds),
                        "borrow" => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                        "noop_fund" | "noop_assign" => {
                            RuntimeError::Coordinator(CoordinatorError::InvalidAccountRelationship)
                        }
                        "noop_allocate" | "dirty_allocate" => {
                            RuntimeError::Program(ProgramError::InvalidAccountData)
                        }
                        _ => RuntimeError::Program(ProgramError::Custom(4321)),
                    };
                    assert_eq!(result, Err(expected_error), "{case}");
                    if case == "context" || case == "insufficient" {
                        assert!(calls.is_empty());
                        assert_eq!(snapshot(&infos), before);
                    }
                    if case == "emit_fail" {
                        assert_eq!(&**infos[2].try_borrow_data().unwrap(), expected_bytes);
                    } else {
                        assert!(!calls.contains(&"emit"));
                    }
                }
                for (index, account) in infos
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != 0 && *index != 2)
                {
                    assert_eq!(account.lamports(), before[index].0);
                    assert_eq!(&**account.try_borrow_data().unwrap(), before[index].1);
                }
            });
        }
    }

    #[test]
    fn configured_dispatch_authenticates_before_sysvars_or_mutation() {
        use crate::program_boundary;
        use solana_program_error::ProgramError;
        with_accounts(|infos, ids, genesis, wire| {
            let before = snapshot(infos);
            assert_eq!(
                program_boundary::process_coordinator(&ids.coordinator, ids, infos, wire),
                Err(ProgramError::InvalidInstructionData)
            );
            assert_eq!(
                program_boundary::process_coordinator_with_genesis(
                    &ids.coordinator,
                    ids,
                    genesis,
                    infos,
                    wire
                ),
                Err(ProgramError::UnsupportedSysvar)
            );
            assert_eq!(
                program_boundary::process_coordinator_with_genesis(
                    &ids.coordinator,
                    ids,
                    &Pubkey::new_from_array([99; 32]),
                    infos,
                    wire
                ),
                Err(ProgramError::Custom(
                    CoordinatorError::UnauthorizedAuthority.code()
                ))
            );
            assert_eq!(
                program_boundary::process_coordinator_with_genesis(
                    &ids.coordinator,
                    ids,
                    &Pubkey::default(),
                    infos,
                    wire
                ),
                Err(ProgramError::Custom(
                    CoordinatorError::InvalidProtocolConfig.code()
                ))
            );
            assert_eq!(
                program_boundary::process_coordinator_with_genesis(
                    &ids.engine,
                    ids,
                    genesis,
                    infos,
                    wire
                ),
                Err(ProgramError::IncorrectProgramId)
            );
            assert_eq!(snapshot(infos), before);
        });
    }

    #[test]
    fn initialization_preflight_authenticates_both_immutable_cores_without_mutation() {
        with_accounts(|infos, ids, genesis, wire| {
            let before = snapshot(infos);
            let prepared =
                prepare_protocol_initialization(&ids.coordinator, ids, genesis, infos, wire)
                    .unwrap();
            let protocol = CoordinatorPda::ProtocolState
                .derive(&ids.coordinator.to_bytes())
                .unwrap();
            assert_eq!(prepared.address().to_bytes(), protocol.address);
            assert_eq!(
                prepared.state(),
                &initial_state(genesis, protocol.bump, &args()).unwrap()
            );
            assert_eq!(snapshot(infos), before);
            assert_eq!(
                prepare_protocol_initialization(&ids.coordinator, ids, genesis, infos, wire)
                    .unwrap(),
                prepared
            );
            assert_eq!(snapshot(infos), before);
        });
    }

    #[test]
    fn initialization_rejects_racing_authorities_bad_accounts_and_existing_state() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "race",
            "genesis_zero",
            "executing",
            "count",
            "trailing",
            "payer_owner",
            "authority_unsigned",
            "payer_unsigned",
            "state_key",
            "state_owner",
            "state_data",
            "state_readonly",
            "engine",
            "loader",
            "system",
            "event",
            "coordinator",
            "loader_nonexecutable",
            "event_signer",
            "extra_writable",
            "borrow",
        ] {
            with_accounts(|infos, ids, genesis, wire| {
                let mut changed = wire.to_vec();
                match case {
                    "race" => infos[1].key = &WRONG,
                    "payer_owner" => infos[0].owner = &WRONG,
                    "authority_unsigned" => infos[1].is_signer = false,
                    "payer_unsigned" => infos[0].is_signer = false,
                    "state_key" => infos[2].key = &WRONG,
                    "state_owner" => infos[2].owner = &WRONG,
                    "state_data" => infos[2].data = infos[3].data.clone(),
                    "state_readonly" => infos[2].is_writable = false,
                    "engine" => infos[4].key = &WRONG,
                    "loader" => infos[6].key = &WRONG,
                    "system" => infos[7].key = &WRONG,
                    "event" => infos[8].key = &WRONG,
                    "coordinator" => infos[9].key = &WRONG,
                    "loader_nonexecutable" => infos[6].executable = false,
                    "event_signer" => infos[8].is_signer = true,
                    "extra_writable" => infos[3].is_writable = true,
                    "trailing" => changed.push(0),
                    _ => (),
                }
                let before = snapshot(infos);
                let borrowed = if case == "borrow" || case == "race" {
                    Some(infos[3].try_borrow_mut_data().unwrap())
                } else {
                    None
                };
                let result = prepare_protocol_initialization(
                    if case == "executing" {
                        &WRONG
                    } else {
                        &ids.coordinator
                    },
                    ids,
                    if case == "genesis_zero" {
                        &solana_system_interface::program::ID
                    } else {
                        genesis
                    },
                    if case == "count" { &infos[..9] } else { infos },
                    &changed,
                );
                assert!(result.is_err(), "{case}");
                match case {
                    "race" => assert_eq!(
                        result,
                        Err(RuntimeError::Coordinator(
                            CoordinatorError::UnauthorizedAuthority
                        ))
                    ),
                    "state_owner" | "state_data" => assert_eq!(
                        result,
                        Err(RuntimeError::Program(
                            solana_program_error::ProgramError::AccountAlreadyInitialized
                        ))
                    ),
                    "borrow" => assert_eq!(
                        result,
                        Err(RuntimeError::Program(
                            solana_program_error::ProgramError::AccountBorrowFailed
                        ))
                    ),
                    "executing" => assert_eq!(result, Err(RuntimeError::WrongProgram)),
                    _ => (),
                }
                drop(borrowed);
                assert_eq!(snapshot(infos), before, "{case}");
            });
        }
    }

    #[test]
    fn initialization_rejects_mutable_or_malformed_loader_state_for_either_core() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for (program_index, data_index) in [(9, 3), (4, 5)] {
            for case in [
                "mutable",
                "zero_authority",
                "owner",
                "data_owner",
                "data_key",
                "link",
                "program_variant",
                "data_variant",
                "short_program",
                "short_data",
                "executable_data",
                "nonexecutable_program",
                "option_tag",
            ] {
                with_accounts(|infos, ids, genesis, wire| {
                    match case {
                        "mutable" | "zero_authority" => {
                            let header = bincode::serialize(&UpgradeableLoaderState::ProgramData {
                                slot: 1,
                                upgrade_authority_address: Some(if case == "mutable" {
                                    *genesis
                                } else {
                                    Pubkey::default()
                                }),
                            })
                            .unwrap();
                            infos[data_index].try_borrow_mut_data().unwrap()[..header.len()]
                                .copy_from_slice(&header);
                        }
                        "owner" => infos[program_index].owner = &WRONG,
                        "data_owner" => infos[data_index].owner = &WRONG,
                        "data_key" => infos[data_index].key = &WRONG,
                        "link" => infos[program_index]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(
                                &bincode::serialize(&UpgradeableLoaderState::Program {
                                    programdata_address: WRONG,
                                })
                                .unwrap(),
                            ),
                        "program_variant" => infos[program_index].try_borrow_mut_data().unwrap()
                            [..4]
                            .copy_from_slice(&0_u32.to_le_bytes()),
                        "data_variant" => infos[data_index].try_borrow_mut_data().unwrap()[..4]
                            .copy_from_slice(&0_u32.to_le_bytes()),
                        "short_program" => infos[program_index].data = infos[0].data.clone(),
                        "short_data" => infos[data_index].data = infos[0].data.clone(),
                        "executable_data" => infos[data_index].executable = true,
                        "nonexecutable_program" => infos[program_index].executable = false,
                        "option_tag" => infos[data_index].try_borrow_mut_data().unwrap()[12] = 2,
                        _ => unreachable!(),
                    }
                    let before = snapshot(infos);
                    let result = prepare_protocol_initialization(
                        &ids.coordinator,
                        ids,
                        genesis,
                        infos,
                        wire,
                    );
                    assert!(result.is_err(), "program={program_index}, {case}");
                    if case == "mutable" || case == "zero_authority" {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Coordinator(
                                CoordinatorError::CoreProgramNotImmutable
                            ))
                        );
                    }
                    if case == "owner" {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Coordinator(
                                CoordinatorError::UnsupportedLoader
                            ))
                        );
                    }
                    assert_eq!(snapshot(infos), before);
                });
            }
        }
    }

    fn args() -> InitializeProtocolArgs {
        InitializeProtocolArgs {
            treasury: [3; 32],
            authorized_trader: [4; 32],
            creation_fee_lamports: 0,
            min_base_price: 1,
            max_base_price: u64::MAX,
            max_swap_fee_bps: 50,
            allowed_token_programs: 3,
            allowed_extension_count: 0,
            allowed_extension_ids: [0; 32],
        }
    }

    #[test]
    fn initial_state_validates_policy_and_encodes_empty_counters() {
        let authority = Pubkey::new_from_array([2; 32]);
        for fee in [10, 50, 2_000] {
            for programs in 0..=3 {
                let mut args = args();
                args.max_swap_fee_bps = fee;
                args.allowed_token_programs = programs;
                let state = initial_state(&authority, 254, &args).unwrap();
                assert_eq!(state.authority, authority.to_bytes());
                assert_eq!(state.bump, 254);
                assert_eq!(state.pending_authority, [0; 32]);
                assert_eq!(
                    (
                        state.authority_transfer_nonce,
                        state.authority_proposed_at,
                        state.authority_expires_at
                    ),
                    (0, 0, 0)
                );
                assert_eq!(
                    (
                        state.sovereign_counter,
                        state.protocol_event_sequence,
                        state.token_policy_version
                    ),
                    (0, 0, 1)
                );
                assert!(!state.globally_paused);
                assert_eq!(state.creation_fee_lamports, 0);
                assert_eq!(
                    sovereign_protocol_abi::encode_account(&state)
                        .unwrap()
                        .len(),
                    ProtocolState::LEN
                );
            }
        }
        for (case, expected) in [
            ("treasury", CoordinatorError::InvalidProtocolConfig),
            ("trader", CoordinatorError::InvalidAuthorizedTrader),
            ("zero_price", CoordinatorError::InvalidBasePriceBounds),
            ("bounds", CoordinatorError::InvalidBasePriceBounds),
            ("zero_fee", CoordinatorError::InvalidMaximumSwapFee),
            ("fee_step", CoordinatorError::InvalidMaximumSwapFee),
            ("fee_max", CoordinatorError::InvalidMaximumSwapFee),
            ("programs", CoordinatorError::InvalidTokenProgramPolicy),
            ("count", CoordinatorError::InvalidExtensionPolicy),
            ("order", CoordinatorError::InvalidExtensionPolicy),
            ("duplicate", CoordinatorError::InvalidExtensionPolicy),
            ("padding", CoordinatorError::InvalidExtensionPolicy),
        ] {
            let mut args = args();
            match case {
                "treasury" => args.treasury = [0; 32],
                "trader" => args.authorized_trader = [0; 32],
                "zero_price" => args.min_base_price = 0,
                "bounds" => args.max_base_price = 0,
                "zero_fee" => args.max_swap_fee_bps = 0,
                "fee_step" => args.max_swap_fee_bps = 51,
                "fee_max" => args.max_swap_fee_bps = 2_010,
                "programs" => args.allowed_token_programs = 4,
                "count" => args.allowed_extension_count = 33,
                "order" | "duplicate" => {
                    args.allowed_extension_count = 2;
                    args.allowed_extension_ids[0] = 2;
                    args.allowed_extension_ids[1] = if case == "order" { 1 } else { 2 };
                }
                "padding" => args.allowed_extension_ids[31] = 1,
                _ => unreachable!(),
            }
            assert_eq!(
                initial_state(&authority, 254, &args),
                Err(RuntimeError::Coordinator(expected)),
                "{case}"
            );
        }
    }
}
