use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_engine_math::{bin_capacity, CORE_BINS, EXTENSION_BINS, TOTAL_BINS};
use sovereign_protocol_abi::{
    account_metas::MetaError,
    accounts::{
        Bin, BinArray, EnginePoolV2, EngineState, GorVault, Lifecycle, ProtocolState, VaultState,
    },
    errors::{CoordinatorError, EngineError},
    events::{BinArrayAllocated, SovereignEventHeader},
    instructions::{CoordinatorInstruction, EngineInstruction},
    pda::{CoordinatorPda, EnginePda},
    return_data::{encode_engine_return, AllocateBinPage, EngineStateSnapshot},
    AccountLayout,
};

use crate::{
    account_snapshot::Snapshot, dispatch::ProgramIds, sovereign_account::FinancialSovereign,
    RuntimeError,
};

pub fn execute_coordinator_allocate_bin_page(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    execute_coordinator_allocate_bin_page_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        crate::sysvars::read_clock,
        crate::cpi::invoke_engine_checked,
        |instruction, infos, seeds| {
            solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_coordinator_allocate_bin_page_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_clock: impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    invoke_engine: impl FnOnce(
        &Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
        &crate::cpi::ExpectedEngineReturn,
    ) -> Result<AllocateBinPage, RuntimeError>,
    emit_event: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    let prepared =
        prepare_coordinator_allocation(executing_program, ids, accounts, data, read_rent()?)?;
    let clock = read_clock()?;
    let inner_accounts = [
        accounts[2].clone(),
        accounts[3].clone(),
        accounts[0].clone(),
        accounts[4].clone(),
        accounts[5].clone(),
        accounts[6].clone(),
        accounts[8].clone(),
        accounts[7].clone(),
    ];
    let sovereign_id = prepared.sovereign_id.to_le_bytes();
    let signer_seeds = [
        b"sovereign".as_slice(),
        &sovereign_id,
        &prepared.sovereign_bump,
    ];
    let returned = invoke_engine(
        &prepared.instruction,
        &inner_accounts,
        &[&signer_seeds],
        &crate::cpi::ExpectedEngineReturn {
            engine_program: ids.engine,
            sovereign: *accounts[2].key,
            engine_pool: *accounts[3].key,
        },
    )?;
    if returned != prepared.expected_return {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::EngineStateMismatch,
        ));
    }

    let event = BinArrayAllocated {
        header: SovereignEventHeader {
            event_version: BinArrayAllocated::VERSION,
            sovereign_id: prepared.sovereign_id,
            sovereign: accounts[2].key.to_bytes(),
            engine_pool: accounts[3].key.to_bytes(),
            sequence: prepared.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        caller: accounts[0].key.to_bytes(),
        rent_payer: accounts[0].key.to_bytes(),
        bin_array: accounts[4].key.to_bytes(),
        page_index: prepared.page_index,
        first_bin_index: prepared.first_bin_index,
        last_bin_index: prepared.last_bin_index,
        rent_funded: prepared.rent_funded,
        previous_highest_allocated_page: prepared.previous_highest_page,
        new_highest_allocated_page: prepared.page_index,
        previous_open_bin_array_count: prepared.previous_open_count,
        new_open_bin_array_count: prepared.expected_return.new_open_count,
    };
    let event_data = event.encode_cpi().map_err(RuntimeError::Abi)?;
    let event_instruction = Instruction {
        program_id: ids.coordinator,
        accounts: alloc::vec![AccountMeta::new_readonly(*accounts[9].key, true,)],
        data: event_data,
    };
    let event_bump = [prepared.event_authority_bump];
    let event_seeds: &[&[u8]] = &[b"__event_authority", &event_bump];
    let event_accounts = [accounts[9].clone(), accounts[10].clone()];

    if accounts[2]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .len()
        != prepared.sovereign_data.len()
        || accounts[2]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .as_ref()
            != prepared.sovereign_before_data.as_slice()
        || accounts[3]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .as_ref()
            != prepared.pool_data.as_slice()
        || accounts[4].owner != &ids.engine
        || accounts[4].try_lamports().map_err(RuntimeError::Program)?
            != prepared.page_lamports_after
        || accounts[4]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .as_ref()
            != prepared.page_data.as_slice()
        || accounts[0].try_lamports().map_err(RuntimeError::Program)?
            != prepared.payer_lamports_after
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::EngineStateMismatch,
        ));
    }
    accounts[2]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&prepared.sovereign_data);
    for (account, expected) in accounts.iter().zip(&prepared.expected_snapshots) {
        if !expected.matches(account)? {
            return Err(RuntimeError::Coordinator(
                CoordinatorError::EngineStateMismatch,
            ));
        }
    }
    emit_event(&event_instruction, &event_accounts, &[event_seeds])?;
    for (account, expected) in accounts.iter().zip(&prepared.expected_snapshots) {
        if !expected.matches(account)? {
            return Err(RuntimeError::Coordinator(
                CoordinatorError::EngineStateMismatch,
            ));
        }
    }
    Ok(())
}

struct PreparedCoordinatorAllocation {
    instruction: Instruction,
    page_index: u32,
    first_bin_index: u32,
    last_bin_index: u32,
    previous_highest_page: u32,
    previous_open_count: u32,
    expected_return: AllocateBinPage,
    sovereign_id: u64,
    event_sequence: u64,
    sovereign_bump: [u8; 1],
    event_authority_bump: u8,
    rent_funded: u64,
    payer_lamports_after: u64,
    page_lamports_after: u64,
    pool_data: Vec<u8>,
    sovereign_before_data: Vec<u8>,
    sovereign_data: Vec<u8>,
    page_data: Vec<u8>,
    expected_snapshots: Vec<Snapshot>,
}

#[inline(never)]
fn decode_boxed_account<Account: AccountLayout>(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    expected_owner: &Pubkey,
) -> Result<Box<Account>, RuntimeError> {
    Ok(Box::new(crate::decode_runtime_account(
        account,
        expected_address,
        expected_owner,
    )?))
}

#[inline(never)]
fn load_boxed_fee_policy_accounts(
    sovereign: &AccountInfo<'_>,
    pool: &AccountInfo<'_>,
    ids: &ProgramIds,
) -> Result<Box<crate::fee_policy::LoadedFeePolicyAccounts>, RuntimeError> {
    Ok(Box::new(crate::fee_policy::load_fee_policy_accounts(
        sovereign,
        pool,
        &ids.engine,
        &ids.coordinator,
    )?))
}

#[inline(never)]
fn prepare_coordinator_allocation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    rent: solana_sysvar::rent::Rent,
) -> Result<PreparedCoordinatorAllocation, RuntimeError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 11 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    let CoordinatorInstruction::AllocateBinPage { page_index } = instruction else {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidInstructionData,
        ));
    };
    let coordinator = ids.coordinator.to_bytes();
    let engine = ids.engine.to_bytes();
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let protocol = decode_boxed_account::<ProtocolState>(
        &accounts[1],
        &Pubkey::new_from_array(protocol_pda.address),
        &ids.coordinator,
    )?;
    protocol_pda
        .validate(&accounts[1].key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    let mut loaded = load_boxed_fee_policy_accounts(&accounts[2], &accounts[3], ids)?;
    let sovereign_pda = CoordinatorPda::Sovereign {
        sovereign_id: loaded.sovereign.sovereign_id,
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    sovereign_pda
        .validate(&accounts[2].key.to_bytes(), loaded.sovereign.bump)
        .map_err(RuntimeError::Pda)?;
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let page = EnginePda::BinArray {
        sovereign: &accounts[2].key.to_bytes(),
        page_index,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let expected_addresses = [
        accounts[0].key.to_bytes(),
        protocol_pda.address,
        accounts[2].key.to_bytes(),
        accounts[3].key.to_bytes(),
        page.address,
        loaded.pool.gor_vault,
        loaded.pool.token_vault,
        engine,
        solana_system_interface::program::ID.to_bytes(),
        event_authority.address,
        coordinator,
    ];
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected_addresses)?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused));
    }
    if loaded.sovereign.lifecycle == Lifecycle::Closed {
        return Err(RuntimeError::Coordinator(CoordinatorError::SovereignClosed));
    }
    validate_allocation_state(&loaded.sovereign, &loaded.pool).map_err(|error| match error {
        AllocationStateError::Closed => {
            RuntimeError::Coordinator(CoordinatorError::SovereignClosed)
        }
        AllocationStateError::Relationship => {
            RuntimeError::Coordinator(CoordinatorError::EngineStateMismatch)
        }
    })?;
    let initialized_bins = validate_page_index(&loaded.pool, page_index)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidBinPages))?;
    validate_uninitialized_payer(&accounts[0])?;
    validate_uninitialized_page(&accounts[4])?;
    let gor = decode_boxed_account::<GorVault>(
        &accounts[5],
        &Pubkey::new_from_array(loaded.pool.gor_vault),
        &ids.engine,
    )?;
    if gor.bump != loaded.pool.gor_vault_bump
        || gor.vault_state != VaultState::Active
        || gor.sovereign != accounts[2].key.to_bytes()
        || gor.engine_pool != accounts[3].key.to_bytes()
        || gor.rent_refund_recipient != loaded.pool.rent_refund_recipient
        || gor.accounted_principal_gor != loaded.pool.principal_gor_reserve
        || gor.accounted_creator_fees != loaded.pool.unclaimed_creator_fees
        || accounts[6].owner != &Pubkey::new_from_array(loaded.pool.token_program)
        || accounts[6].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let page_lamports_before = accounts[4].try_lamports().map_err(RuntimeError::Program)?;
    let rent_funded = rent
        .minimum_balance(BinArray::LEN)
        .max(1)
        .saturating_sub(page_lamports_before);
    let page_lamports_after = page_lamports_before
        .checked_add(rent_funded)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let payer_lamports_after = accounts[0]
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(rent_funded)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let bin_zero_capacity = loaded.pool.bin_zero_capacity;
    let previous_highest_page = loaded.pool.highest_allocated_page;
    let previous_open_count = loaded.pool.open_bin_array_count;
    loaded.pool.highest_allocated_page = page_index;
    loaded.pool.open_bin_array_count = previous_open_count
        .checked_add(1)
        .ok_or(RuntimeError::Engine(EngineError::PageCountOverflow))?;
    let pool_data =
        sovereign_protocol_abi::encode_account(&loaded.pool).map_err(RuntimeError::Abi)?;
    let page_state = build_page(
        accounts[2].key.to_bytes(),
        accounts[3].key.to_bytes(),
        accounts[0].key.to_bytes(),
        page_index,
        initialized_bins,
        page.bump,
        bin_zero_capacity,
    )?;
    let first_bin_index = page_index
        .checked_mul(128)
        .ok_or(RuntimeError::Engine(EngineError::ArithmeticOverflow))?;
    let last_bin_index = first_bin_index
        .checked_add(u32::from(initialized_bins) - 1)
        .ok_or(RuntimeError::Engine(EngineError::ArithmeticOverflow))?;
    let snapshot = engine_state_snapshot(
        &loaded.pool,
        &accounts[5],
        &accounts[6],
        accounts[3].key,
        rent,
    )?;
    let expected_return = allocation_return(
        page_index,
        initialized_bins,
        rent_funded,
        previous_highest_page,
        previous_open_count,
        snapshot,
    )?;
    loaded.sovereign.event_sequence =
        loaded
            .sovereign
            .event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::EventSequenceOverflow,
            ))?;
    let sovereign_data = loaded.sovereign.encode().map_err(RuntimeError::Abi)?;
    let page_data =
        sovereign_protocol_abi::encode_account(page_state.as_ref()).map_err(RuntimeError::Abi)?;
    let mut expected_snapshots = accounts
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    expected_snapshots[0].lamports = payer_lamports_after;
    expected_snapshots[2] = expected_snapshots[2].with_data(&sovereign_data);
    expected_snapshots[3] = expected_snapshots[3].with_data(&pool_data);
    expected_snapshots[4] = expected_snapshots[4].with_data(&page_data);
    expected_snapshots[4].owner = ids.engine;
    expected_snapshots[4].lamports = page_lamports_after;
    let engine_instruction = EngineInstruction::AllocateBinPage { page_index };
    let engine_instruction = Instruction {
        program_id: ids.engine,
        accounts: alloc::vec![
            AccountMeta::new_readonly(*accounts[2].key, true),
            AccountMeta::new(*accounts[3].key, false),
            AccountMeta::new(*accounts[0].key, true),
            AccountMeta::new(*accounts[4].key, false),
            AccountMeta::new_readonly(*accounts[5].key, false),
            AccountMeta::new_readonly(*accounts[6].key, false),
            AccountMeta::new_readonly(*accounts[8].key, false),
        ],
        data: engine_instruction.encode().map_err(RuntimeError::Abi)?,
    };
    let sovereign_id = loaded.sovereign.sovereign_id;
    let event_sequence = loaded.sovereign.event_sequence;
    let sovereign_bump = [loaded.sovereign.bump];
    let sovereign_before_data = accounts[2]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    Ok(PreparedCoordinatorAllocation {
        instruction: engine_instruction,
        page_index,
        first_bin_index,
        last_bin_index,
        previous_highest_page,
        previous_open_count,
        expected_return,
        sovereign_id,
        event_sequence,
        sovereign_bump,
        event_authority_bump: event_authority.bump,
        rent_funded,
        payer_lamports_after,
        page_lamports_after,
        pool_data,
        sovereign_before_data,
        sovereign_data,
        page_data,
        expected_snapshots,
    })
}

pub fn execute_engine_allocate_bin_page(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    execute_engine_allocate_bin_page_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        solana_cpi::invoke_signed,
        solana_cpi::set_return_data,
    )
}

pub(crate) fn execute_engine_allocate_bin_page_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    mut invoke_system: impl FnMut(
        &Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
    publish: impl FnOnce(&[u8]),
) -> Result<(), RuntimeError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 7 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let instruction = EngineInstruction::decode(data)
        .map_err(|_| RuntimeError::Program(ProgramError::InvalidInstructionData))?;
    let EngineInstruction::AllocateBinPage { page_index } = instruction else {
        return Err(RuntimeError::Program(ProgramError::InvalidInstructionData));
    };
    let mut loaded = load_boxed_fee_policy_accounts(&accounts[0], &accounts[1], ids)?;
    let engine = ids.engine.to_bytes();
    let page = EnginePda::BinArray {
        sovereign: &accounts[0].key.to_bytes(),
        page_index,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let expected_addresses = [
        accounts[0].key.to_bytes(),
        accounts[1].key.to_bytes(),
        accounts[2].key.to_bytes(),
        page.address,
        loaded.pool.gor_vault,
        loaded.pool.token_vault,
        solana_system_interface::program::ID.to_bytes(),
    ];
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected_addresses)?;
    validate_allocation_state(&loaded.sovereign, &loaded.pool).map_err(|error| match error {
        AllocationStateError::Closed => RuntimeError::Engine(EngineError::PoolUnwound),
        AllocationStateError::Relationship => RuntimeError::Engine(EngineError::AccountingMismatch),
    })?;
    let initialized_bins = validate_page_index(&loaded.pool, page_index)?;
    validate_uninitialized_payer(&accounts[2])?;
    validate_uninitialized_page(&accounts[3])?;
    let gor = decode_boxed_account::<GorVault>(
        &accounts[4],
        &Pubkey::new_from_array(loaded.pool.gor_vault),
        &ids.engine,
    )?;
    if gor.bump != loaded.pool.gor_vault_bump
        || gor.vault_state != VaultState::Active
        || gor.sovereign != accounts[0].key.to_bytes()
        || gor.engine_pool != accounts[1].key.to_bytes()
        || gor.rent_refund_recipient != loaded.pool.rent_refund_recipient
        || gor.accounted_principal_gor != loaded.pool.principal_gor_reserve
        || gor.accounted_creator_fees != loaded.pool.unclaimed_creator_fees
        || accounts[5].owner != &Pubkey::new_from_array(loaded.pool.token_program)
        || accounts[5].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let rent = read_rent()?;
    let page_lamports_before = accounts[3].try_lamports().map_err(RuntimeError::Program)?;
    let rent_funded = rent
        .minimum_balance(BinArray::LEN)
        .max(1)
        .saturating_sub(page_lamports_before);
    let page_lamports_after = page_lamports_before
        .checked_add(rent_funded)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let payer_lamports_before = accounts[2].try_lamports().map_err(RuntimeError::Program)?;
    let payer_lamports_after = payer_lamports_before
        .checked_sub(rent_funded)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let bin_zero_capacity = loaded.pool.bin_zero_capacity;
    let pool_sovereign = loaded.pool.sovereign;
    let previous_highest_page = loaded.pool.highest_allocated_page;
    let previous_open_count = loaded.pool.open_bin_array_count;
    loaded.pool.highest_allocated_page = page_index;
    loaded.pool.open_bin_array_count = previous_open_count
        .checked_add(1)
        .ok_or(RuntimeError::Engine(EngineError::PageCountOverflow))?;
    let pool_data =
        sovereign_protocol_abi::encode_account(&loaded.pool).map_err(RuntimeError::Abi)?;
    let page_state = build_page(
        accounts[0].key.to_bytes(),
        accounts[1].key.to_bytes(),
        accounts[2].key.to_bytes(),
        page_index,
        initialized_bins,
        page.bump,
        bin_zero_capacity,
    )?;
    let page_data =
        sovereign_protocol_abi::encode_account(page_state.as_ref()).map_err(RuntimeError::Abi)?;
    let snapshot = engine_state_snapshot(
        &loaded.pool,
        &accounts[4],
        &accounts[5],
        accounts[1].key,
        rent,
    )?;
    let result = allocation_return(
        page_index,
        initialized_bins,
        rent_funded,
        previous_highest_page,
        previous_open_count,
        snapshot,
    )?;
    let return_data = encode_engine_return(
        &accounts[0].key.to_bytes(),
        &accounts[1].key.to_bytes(),
        &result,
    )
    .map_err(RuntimeError::Return)?;
    let system_accounts = [
        accounts[2].clone(),
        accounts[3].clone(),
        accounts[6].clone(),
    ];
    if rent_funded != 0 {
        invoke_system(
            &solana_system_interface::instruction::transfer(
                accounts[2].key,
                accounts[3].key,
                rent_funded,
            ),
            &system_accounts,
            &[],
        )
        .map_err(RuntimeError::Program)?;
    }
    let page_index_bytes = page_index.to_le_bytes();
    let page_bump = [page.bump];
    let page_seeds: &[&[u8]] = &[b"bin_array", &pool_sovereign, &page_index_bytes, &page_bump];
    let allocation_accounts = [accounts[3].clone(), accounts[6].clone()];
    invoke_system(
        &solana_system_interface::instruction::allocate(accounts[3].key, BinArray::LEN as u64),
        &allocation_accounts,
        &[page_seeds],
    )
    .map_err(RuntimeError::Program)?;
    invoke_system(
        &solana_system_interface::instruction::assign(accounts[3].key, &ids.engine),
        &allocation_accounts,
        &[page_seeds],
    )
    .map_err(RuntimeError::Program)?;
    {
        let mut page_data_account = accounts[3]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if page_data_account.len() != page_data.len()
            || page_data_account.iter().any(|byte| *byte != 0)
        {
            return Err(RuntimeError::AccountRelationship);
        }
        page_data_account.copy_from_slice(&page_data);
    }
    {
        let mut pool_data_account = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if pool_data_account.len() != pool_data.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        pool_data_account.copy_from_slice(&pool_data);
    }
    if accounts[3].owner != &ids.engine
        || accounts[3].try_lamports().map_err(RuntimeError::Program)? != page_lamports_after
        || accounts[2].try_lamports().map_err(RuntimeError::Program)? != payer_lamports_after
        || accounts[3]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .as_ref()
            != page_data.as_slice()
        || accounts[1]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .as_ref()
            != pool_data.as_slice()
    {
        return Err(RuntimeError::Engine(EngineError::AccountingMismatch));
    }
    publish(&return_data);
    Ok(())
}

#[derive(Clone, Copy)]
enum AllocationStateError {
    Closed,
    Relationship,
}

fn validate_allocation_state(
    sovereign: &FinancialSovereign,
    pool: &EnginePoolV2,
) -> Result<(), AllocationStateError> {
    if sovereign.lifecycle == Lifecycle::Closed || pool.pool_state == EngineState::Unwound {
        return Err(AllocationStateError::Closed);
    }
    if !matches!(
        (sovereign.lifecycle, pool.pool_state),
        (Lifecycle::Open, EngineState::Trading) | (Lifecycle::Paused, EngineState::Paused)
    ) {
        return Err(AllocationStateError::Relationship);
    }
    if pool.core_bins != u32::from(CORE_BINS)
        || pool.extension_bins != u32::from(EXTENSION_BINS)
        || pool.total_bins != u32::from(TOTAL_BINS)
        || pool.bin_zero_capacity == 0
        || pool.active_bin >= pool.total_bins
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || pool.open_bin_array_count != pool.highest_allocated_page + 1
        || pool.open_vault_count != 2
        || pool.active_bin / 128 > pool.highest_allocated_page
    {
        return Err(AllocationStateError::Relationship);
    }
    Ok(())
}

fn validate_page_index(pool: &EnginePoolV2, page_index: u32) -> Result<u16, RuntimeError> {
    initialized_bins_for_page(pool.total_bins, pool.highest_allocated_page, page_index)
}

fn initialized_bins_for_page(
    total_bins: u32,
    highest_allocated_page: u32,
    page_index: u32,
) -> Result<u16, RuntimeError> {
    let page_count = total_bins.div_ceil(128);
    if page_index >= page_count {
        return Err(RuntimeError::Engine(EngineError::InvalidPageIndex));
    }
    if page_index
        != highest_allocated_page
            .checked_add(1)
            .ok_or(RuntimeError::Engine(EngineError::PageCountOverflow))?
    {
        return Err(RuntimeError::Engine(EngineError::NonSequentialPage));
    }
    let first_bin = page_index
        .checked_mul(128)
        .ok_or(RuntimeError::Engine(EngineError::ArithmeticOverflow))?;
    Ok((total_bins - first_bin).min(128) as u16)
}

fn validate_uninitialized_payer(account: &AccountInfo<'_>) -> Result<(), RuntimeError> {
    if account.owner != &solana_system_interface::program::ID
        || account.executable
        || !account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

fn validate_uninitialized_page(account: &AccountInfo<'_>) -> Result<(), RuntimeError> {
    if account.owner != &solana_system_interface::program::ID
        || account.executable
        || !account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::Engine(EngineError::InvalidBinArray));
    }
    Ok(())
}

#[inline(never)]
fn build_page(
    sovereign: [u8; 32],
    engine_pool: [u8; 32],
    rent_refund_recipient: [u8; 32],
    page_index: u32,
    initialized_bins: u16,
    bump: u8,
    bin_zero_capacity: u64,
) -> Result<Box<BinArray>, RuntimeError> {
    let mut page = Box::new(BinArray {
        sovereign,
        engine_pool,
        rent_refund_recipient,
        page_index,
        initialized_bins,
        account_version: BinArray::VERSION,
        bump,
        bins: [Bin {
            original_capacity: 0,
            tokens_remaining: 0,
            gor_locked: 0,
        }; 128],
    });
    let first_bin = page_index
        .checked_mul(128)
        .ok_or(RuntimeError::Engine(EngineError::ArithmeticOverflow))?;
    for (offset, bin) in page
        .bins
        .iter_mut()
        .enumerate()
        .take(usize::from(initialized_bins))
    {
        let index = first_bin
            .checked_add(offset as u32)
            .ok_or(RuntimeError::Engine(EngineError::ArithmeticOverflow))?;
        let capacity = bin_capacity(bin_zero_capacity, index as u16).map_err(RuntimeError::Math)?;
        *bin = Bin {
            original_capacity: capacity,
            tokens_remaining: capacity,
            gor_locked: 0,
        };
    }
    Ok(page)
}

fn allocation_return(
    page_index: u32,
    initialized_bins: u16,
    rent_funded: u64,
    previous_highest_page: u32,
    previous_open_count: u32,
    snapshot: EngineStateSnapshot,
) -> Result<AllocateBinPage, RuntimeError> {
    let new_open_count = previous_open_count
        .checked_add(1)
        .ok_or(RuntimeError::Engine(EngineError::PageCountOverflow))?;
    Ok(AllocateBinPage {
        page_index,
        initialized_bins,
        rent_funded,
        previous_highest_page,
        new_highest_page: page_index,
        previous_open_count,
        new_open_count,
        snapshot,
    })
}

#[inline(never)]
fn engine_state_snapshot(
    pool: &EnginePoolV2,
    gor_vault: &AccountInfo<'_>,
    token_vault: &AccountInfo<'_>,
    engine_pool_address: &Pubkey,
    rent: solana_sysvar::rent::Rent,
) -> Result<EngineStateSnapshot, RuntimeError> {
    let gor_rent = rent.minimum_balance(GorVault::LEN);
    let actual_gor_vault_balance = gor_vault
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(gor_rent)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    let accounted_gor = pool
        .principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    if actual_gor_vault_balance < accounted_gor {
        return Err(RuntimeError::GorVaultInsolvent);
    }
    let token_data = token_vault
        .try_borrow_data()
        .map_err(RuntimeError::Program)?;
    if token_vault.try_lamports().map_err(RuntimeError::Program)?
        < rent.minimum_balance(token_data.len())
    {
        return Err(RuntimeError::TokenVaultInsolvent);
    }
    let token_balances = crate::token_vault::decode_vault_with_inferred_transfer_fee(
        &token_data,
        &Pubkey::new_from_array(pool.token_program),
        &Pubkey::new_from_array(pool.token_mint),
        engine_pool_address,
    )?;
    if token_balances.spendable_tokens < pool.spendable_token_reserve {
        return Err(RuntimeError::TokenVaultInsolvent);
    }
    Ok(EngineStateSnapshot {
        principal_gor_reserve: pool.principal_gor_reserve,
        spendable_token_reserve: pool.spendable_token_reserve,
        unclaimed_creator_fees: pool.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: pool.outstanding_settled_tokens,
        actual_gor_vault_balance,
        actual_spendable_token_vault_balance: token_balances.spendable_tokens,
        token_vault_withheld_amount: token_balances.withheld_tokens,
        active_bin: pool.active_bin,
        active_page: pool.active_bin / 128,
        open_bin_array_count: pool.open_bin_array_count,
        open_vault_count: pool.open_vault_count,
        pool_state: pool.pool_state,
    })
}

pub fn process_event_cpi(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        &ids.coordinator,
        accounts,
    )?;
    let event = BinArrayAllocated::decode_cpi(data).map_err(RuntimeError::Abi)?;
    let coordinator = ids.coordinator.to_bytes();
    let engine = ids.engine.to_bytes();
    let sovereign = CoordinatorPda::Sovereign {
        sovereign_id: event.header.sovereign_id,
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    let engine_pool = EnginePda::EnginePool {
        sovereign: &sovereign.address,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let page = EnginePda::BinArray {
        sovereign: &sovereign.address,
        page_index: event.page_index,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    if event.header.sequence == 0
        || event.caller != event.rent_payer
        || event.header.sovereign != sovereign.address
        || event.header.engine_pool != engine_pool.address
        || event.bin_array != page.address
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_index_validation_requires_next_page_and_bounds_partial_final_page() {
        assert_eq!(
            initialized_bins_for_page(u32::from(TOTAL_BINS), 0, 1),
            Ok(128)
        );
        assert_eq!(
            initialized_bins_for_page(u32::from(TOTAL_BINS), 0, 0),
            Err(RuntimeError::Engine(EngineError::NonSequentialPage))
        );
        assert_eq!(
            initialized_bins_for_page(u32::from(TOTAL_BINS), 0, 2),
            Err(RuntimeError::Engine(EngineError::NonSequentialPage))
        );
        assert_eq!(
            initialized_bins_for_page(u32::from(TOTAL_BINS), 47, 48),
            Ok(106)
        );
        assert_eq!(
            initialized_bins_for_page(u32::from(TOTAL_BINS), 47, 49),
            Err(RuntimeError::Engine(EngineError::InvalidPageIndex))
        );
    }

    #[test]
    fn allocated_page_populates_capacity_and_records_permissionless_payer() {
        let page =
            build_page([1; 32], [2; 32], [3; 32], 48, 106, 4, 500).expect("valid allocation state");
        assert_eq!(page.rent_refund_recipient, [3; 32]);
        assert_eq!(page.initialized_bins, 106);
        assert_eq!(
            page.bins[0].original_capacity,
            bin_capacity(500, 6_144).unwrap()
        );
        assert_eq!(
            page.bins[0].tokens_remaining,
            page.bins[0].original_capacity
        );
        assert_eq!(
            page.bins[105].original_capacity,
            bin_capacity(500, 6_249).unwrap()
        );
        assert_eq!(page.bins[106].original_capacity, 0);
        assert_eq!(page.bins[127].tokens_remaining, 0);
    }

    #[test]
    fn allocation_return_rejects_counter_overflow() {
        assert_eq!(
            allocation_return(
                1,
                128,
                10,
                0,
                u32::MAX,
                EngineStateSnapshot {
                    principal_gor_reserve: 0,
                    spendable_token_reserve: 0,
                    unclaimed_creator_fees: 0,
                    cumulative_creator_fees_accrued: 0,
                    cumulative_creator_fees_claimed: 0,
                    outstanding_settled_tokens: 0,
                    actual_gor_vault_balance: 0,
                    actual_spendable_token_vault_balance: 0,
                    token_vault_withheld_amount: 0,
                    active_bin: 0,
                    active_page: 0,
                    open_bin_array_count: 0,
                    open_vault_count: 0,
                    pool_state: sovereign_protocol_abi::accounts::EngineState::Trading,
                },
            ),
            Err(RuntimeError::Engine(EngineError::PageCountOverflow))
        );
    }
}
