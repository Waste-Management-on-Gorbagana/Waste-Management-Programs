use alloc::{vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::clock::Clock;
use sovereign_protocol_abi::{
    accounts::{GorVault, Lifecycle},
    decode_bin_array_view, encode_account,
    events::{OwnerSovereignPageClosedV1, SovereignEventHeader},
    instructions::{CoordinatorOwnerPageCloseInstruction, EngineOwnerPageCloseInstruction},
    pda::{associated_token_address, CoordinatorPda, EnginePda},
    return_data::{
        decode_engine_return, CloseBinArray, EngineStateSnapshot, ReturnError, RuntimeReturn,
    },
    AccountView,
};

use crate::{account_snapshot::Snapshot, dispatch::ProgramIds, RuntimeError};

#[must_use = "A page preflight does not close an account or emit an event"]
pub struct PreparedOwnerPageClose {
    pub page_index: u32,
    pub rent_recovered: u64,
    pub previous_open_count: u32,
    pub remaining_open_count: u32,
    pub engine_return: CloseBinArray,
    pub sovereign_after: Vec<u8>,
    pub pool_after: Vec<u8>,
    sovereign_id: u64,
    sovereign_bump: u8,
    preimage: Vec<(Pubkey, bool, bool, Snapshot)>,
}

impl PreparedOwnerPageClose {
    pub fn verify_preimage(&self, accounts: &[AccountInfo<'_>]) -> Result<(), RuntimeError> {
        if self.preimage.len() != accounts.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        for (account, (key, signer, writable, snapshot)) in accounts.iter().zip(&self.preimage) {
            if account.key != key
                || account.is_signer != *signer
                || account.is_writable != *writable
                || !snapshot.matches(account)?
            {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        Ok(())
    }

    fn expected_engine_effects(&self) -> Result<Vec<(Pubkey, bool, bool, Snapshot)>, RuntimeError> {
        let mut expected = self.preimage.clone();
        expected[2].3 = expected[2].3.with_data(&self.pool_after);
        expected[3].3 = expected[3].3.with_data(&[]);
        expected[3].3.owner = system_program::ID;
        expected[3].3.lamports = 0;
        let recipient = expected[4].0;
        let recipient_after = expected[4]
            .3
            .lamports
            .checked_add(self.rent_recovered)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
        for (key, _, _, snapshot) in &mut expected {
            if *key == recipient {
                snapshot.lamports = recipient_after;
            }
        }
        Ok(expected)
    }
}

fn verify_effects(
    accounts: &[AccountInfo<'_>],
    expected: &[(Pubkey, bool, bool, Snapshot)],
) -> Result<(), RuntimeError> {
    if accounts.len() != expected.len() {
        return Err(RuntimeError::AccountRelationship);
    }
    for (account, (key, signer, writable, snapshot)) in accounts.iter().zip(expected) {
        if account.key != key
            || account.is_signer != *signer
            || account.is_writable != *writable
            || !snapshot.matches(account)?
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if !crate::account_close::closed(&accounts[3]) {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

/// Prepares permissionless, disposable-fixture cleanup of one drained page.
pub fn prepare_owner_page_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedOwnerPageClose, RuntimeError> {
    prepare(executing_program, ids, accounts, data, false)
}

#[inline(never)]
fn prepare(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    engine: bool,
) -> Result<PreparedOwnerPageClose, RuntimeError> {
    #[cfg(feature = "production-lifecycle")]
    crate::creation_eligibility::validate_production_ids(ids)?;
    #[cfg(not(feature = "production-lifecycle"))]
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    let page_index = if engine {
        if executing_program != &ids.engine {
            return Err(RuntimeError::WrongProgram);
        }
        let instruction =
            EngineOwnerPageCloseInstruction::decode(data).map_err(RuntimeError::Abi)?;
        let addresses: Vec<_> = accounts
            .iter()
            .map(|account| account.key.to_bytes())
            .collect();
        crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
        let EngineOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index } = instruction;
        page_index
    } else {
        if executing_program != &ids.coordinator {
            return Err(RuntimeError::WrongProgram);
        }
        let instruction =
            CoordinatorOwnerPageCloseInstruction::decode(data).map_err(RuntimeError::Abi)?;
        let addresses: Vec<_> = accounts
            .iter()
            .map(|account| account.key.to_bytes())
            .collect();
        crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
        let CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index } = instruction;
        page_index
    };
    if accounts[10].key != &ids.engine {
        return Err(RuntimeError::AccountRelationship);
    }
    if !engine {
        let event = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .map_err(RuntimeError::Pda)?;
        if accounts[11].key.to_bytes() != event.address || accounts[12].key != &ids.coordinator {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let ownership_accounts = [
        accounts[1].clone(),
        accounts[2].clone(),
        accounts[8].clone(),
        accounts[9].clone(),
    ];
    let ownership = crate::fee_policy::load_boxed_ownership_accounts(
        executing_program,
        ids,
        &ownership_accounts,
    )?;
    let current_owner = ownership.coordinator().authority.current_owner;
    if ownership.coordinator().authority.permanently_locked {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut loaded = crate::fee_policy::load_boxed_fee_policy_accounts(
        &accounts[1],
        &accounts[2],
        &ids.engine,
        &ids.coordinator,
        false,
    )?;
    let floor = &mut loaded.sovereign;
    let pool = &mut loaded.pool;
    let gor: GorVault = crate::decode_runtime_account(
        &accounts[5],
        &Pubkey::new_from_array(pool.gor_vault),
        &ids.engine,
    )?;
    if gor.bump != pool.gor_vault_bump
        || gor.sovereign != accounts[1].key.to_bytes()
        || gor.engine_pool != accounts[2].key.to_bytes()
        || floor.lifecycle != Lifecycle::Closed
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.event_sequence == 0
        || floor.remaining_vaults != 2
        || pool.open_vault_count != 2
        || floor.remaining_bin_arrays == 0
        || floor.remaining_bin_arrays != pool.open_bin_array_count
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || floor.highest_allocated_page_at_close != pool.highest_allocated_page
        || pool.open_bin_array_count > pool.highest_allocated_page + 1
        || page_index > pool.highest_allocated_page
        || floor
            .gross_tokens_returned
            .checked_sub(floor.closure_token_transfer_fee)
            != Some(floor.net_tokens_returned)
        || floor.final_creator_fees_accrued != pool.cumulative_creator_fees_accrued
        || floor.final_creator_fees_claimed != pool.cumulative_creator_fees_claimed
        || floor.creator_token_recipient
            != associated_token_address(&current_owner, &floor.token_mint, &floor.token_program)
                .map_err(RuntimeError::Pda)?
                .address
    {
        return Err(RuntimeError::AccountRelationship);
    }
    crate::closure_accounting::validate_drained_accounting(
        pool,
        &gor,
        floor.pre_close_outstanding_settled_tokens,
    )?;
    let token_program = Pubkey::new_from_array(pool.token_program);
    let mint_key = Pubkey::new_from_array(pool.token_mint);
    let mint = crate::mint::load_mint(&accounts[7], &mint_key, &token_program)?;
    if accounts[6].key.to_bytes() != pool.token_vault
        || accounts[6].owner != &token_program
        || mint.base.decimals != pool.token_decimals
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let token_balances = crate::token_vault::decode_vault(
        &accounts[6]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?,
        &token_program,
        &mint_key,
        accounts[2].key,
        mint.transfer_fee_config.is_some(),
    )?;
    let canonical = EnginePda::BinArray {
        sovereign: &accounts[1].key.to_bytes(),
        page_index,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    {
        let bytes = accounts[3]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?;
        let address = accounts[3].key.to_bytes();
        let owner = accounts[3].owner.to_bytes();
        let page = decode_bin_array_view(
            AccountView {
                address: &address,
                owner: &owner,
                data: &bytes,
            },
            &canonical.address,
            &ids.engine.to_bytes(),
        )
        .map_err(RuntimeError::Abi)?;
        if page.bump != canonical.bump
            || page.page_index != page_index
            || u32::from(page.initialized_bins) != (pool.total_bins - page_index * 128).min(128)
            || page.sovereign != accounts[1].key.to_bytes()
            || page.engine_pool != accounts[2].key.to_bytes()
            || page.rent_refund_recipient != accounts[4].key.to_bytes()
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let rent_recovered = accounts[3].try_lamports().map_err(RuntimeError::Program)?;
    accounts[4]
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_add(rent_recovered)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let preimage = accounts
        .iter()
        .map(|account| {
            Ok((
                *account.key,
                account.is_signer,
                account.is_writable,
                Snapshot::read(account)?,
            ))
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    let previous_open_count = pool.open_bin_array_count;
    pool.open_bin_array_count -= 1;
    floor.remaining_bin_arrays -= 1;
    floor.event_sequence = floor
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    floor.cumulative_cleanup_rent = floor.cumulative_cleanup_rent.saturating_add(rent_recovered);
    let engine_return = CloseBinArray {
        page_index,
        rent_recovered,
        previous_open_count,
        new_open_count: pool.open_bin_array_count,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: pool.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: accounts[5].try_lamports().map_err(RuntimeError::Program)?,
            actual_spendable_token_vault_balance: token_balances.spendable_tokens,
            token_vault_withheld_amount: token_balances.withheld_tokens,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    };
    let prepared = PreparedOwnerPageClose {
        page_index,
        rent_recovered,
        previous_open_count,
        remaining_open_count: pool.open_bin_array_count,
        engine_return,
        sovereign_after: floor.encode().map_err(RuntimeError::Abi)?,
        pool_after: encode_account(pool).map_err(RuntimeError::Abi)?,
        sovereign_id: floor.sovereign_id,
        sovereign_bump: floor.bump,
        preimage,
    };
    prepared.verify_preimage(accounts)?;
    Ok(prepared)
}

/// Closes a drained page under the signed Sovereign authority.
/// The Coordinator must reconcile the effects and emit the cleanup event.
pub fn execute_engine_owner_page_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    execute_engine_owner_page_close_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::account_close::close_owned,
        solana_cpi::set_return_data,
    )
}

pub(crate) fn execute_engine_owner_page_close_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    close: impl FnOnce(&AccountInfo<'_>, &AccountInfo<'_>, &Pubkey) -> Result<(), RuntimeError>,
    publish: impl FnOnce(&[u8]),
) -> Result<(), RuntimeError> {
    let prepared = prepare(executing_program, ids, accounts, data, true)?;
    let expected = prepared.expected_engine_effects()?;
    let encoded = sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[1].key.to_bytes(),
        &accounts[2].key.to_bytes(),
        &prepared.engine_return,
    )
    .map_err(RuntimeError::Return)?;
    prepared.verify_preimage(accounts)?;
    {
        let mut pool_data = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if pool_data.len() != prepared.pool_after.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        pool_data.copy_from_slice(&prepared.pool_after);
    }
    close(&accounts[3], &accounts[4], &ids.engine)?;
    verify_effects(accounts, &expected)?;
    publish(&encoded);
    Ok(())
}

#[must_use = "The page close still requires an authenticated cleanup event"]
pub struct InvokedOwnerPageClose {
    engine_return: CloseBinArray,
    expected: Vec<(Pubkey, bool, bool, Snapshot)>,
    coordinator: Pubkey,
}

impl InvokedOwnerPageClose {
    pub fn engine_return(&self) -> &CloseBinArray {
        &self.engine_return
    }

    pub fn verify_accounts(&self, accounts: &[AccountInfo<'_>]) -> Result<(), RuntimeError> {
        verify_effects(accounts, &self.expected)
    }
}

/// Performs the disposable-fixture page close, without emitting its event.
/// This intermediate stage must not be used as an instruction dispatcher.
pub fn invoke_coordinator_owner_page_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InvokedOwnerPageClose, RuntimeError> {
    invoke_coordinator_owner_page_close_with(
        executing_program,
        ids,
        accounts,
        data,
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
pub(crate) fn invoke_coordinator_owner_page_close_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<InvokedOwnerPageClose, RuntimeError> {
    let prepared = prepare_owner_page_close(executing_program, ids, accounts, data)?;
    let mut expected = prepared.expected_engine_effects()?;
    let instruction = EngineOwnerPageCloseInstruction::CloseOwnerBinArrayV1 {
        page_index: prepared.page_index,
    };
    let metas = accounts[..11]
        .iter()
        .enumerate()
        .map(|(role, account)| AccountMeta {
            pubkey: *account.key,
            is_signer: role == 1 || account.is_signer,
            is_writable: role != 1 && account.is_writable,
        })
        .collect();
    let cpi = Instruction {
        program_id: ids.engine,
        accounts: metas,
        data: instruction.encode().map_err(RuntimeError::Abi)?,
    };
    let sovereign_id = prepared.sovereign_id.to_le_bytes();
    let bump = [prepared.sovereign_bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    prepared.verify_preimage(accounts)?;
    let returned = crate::cpi::invoke_owner_page_close_with(
        backend,
        &cpi,
        &accounts[..11],
        &[&seeds],
        &ids.engine,
    )?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let actual = decode_engine_return::<CloseBinArray>(
        view,
        &ids.engine.to_bytes(),
        &accounts[1].key.to_bytes(),
        &accounts[2].key.to_bytes(),
    )
    .map_err(RuntimeError::Return)?;
    if actual != prepared.engine_return {
        return Err(RuntimeError::Return(ReturnError::SnapshotMismatch));
    }
    verify_effects(accounts, &expected)?;
    {
        let mut floor = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if floor.len() != prepared.sovereign_after.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        floor.copy_from_slice(&prepared.sovereign_after);
    }
    expected[1].3 = expected[1].3.with_data(&prepared.sovereign_after);
    verify_effects(accounts, &expected)?;
    Ok(InvokedOwnerPageClose {
        engine_return: actual,
        expected,
        coordinator: ids.coordinator,
    })
}

/// Completes the internal page-close stage with an authenticated event.
pub fn complete_owner_page_close_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerPageClose,
) -> Result<OwnerSovereignPageClosedV1, RuntimeError> {
    complete_owner_page_close_event_with(
        executing_program,
        accounts,
        invoked,
        crate::sysvars::read_clock,
        &mut crate::cpi::SolanaCpi,
    )
}

/// Closes one page and emits its event in the disposable-ID fixture.
pub fn execute_coordinator_owner_page_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<OwnerSovereignPageClosedV1, RuntimeError> {
    execute_coordinator_owner_page_close_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_clock,
        &mut crate::cpi::SolanaCpi,
    )
}

pub(crate) fn execute_coordinator_owner_page_close_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerSovereignPageClosedV1, RuntimeError> {
    let invoked =
        invoke_coordinator_owner_page_close_with(executing_program, ids, accounts, data, backend)?;
    complete_owner_page_close_event_with(executing_program, accounts, invoked, read_clock, backend)
}

#[inline(never)]
pub(crate) fn complete_owner_page_close_event_with(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerPageClose,
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerSovereignPageClosedV1, RuntimeError> {
    if executing_program != &invoked.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    invoked.verify_accounts(accounts)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&invoked.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[11].key.to_bytes() != authority.address
        || accounts[12].key != &invoked.coordinator
        || !accounts[12].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let floor =
        crate::sovereign_account::load(&accounts[1], accounts[1].key, &invoked.coordinator)?;
    let clock = read_clock()?;
    let event = OwnerSovereignPageClosedV1 {
        header: SovereignEventHeader {
            event_version: OwnerSovereignPageClosedV1::VERSION,
            sovereign_id: floor.sovereign_id,
            sovereign: accounts[1].key.to_bytes(),
            engine_pool: accounts[2].key.to_bytes(),
            sequence: floor.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        caller: accounts[0].key.to_bytes(),
        bin_array: accounts[3].key.to_bytes(),
        page_index: invoked.engine_return.page_index,
        rent_refund_recipient: accounts[4].key.to_bytes(),
        recovered_lamports: invoked.engine_return.rent_recovered,
        previous_open_count: invoked.engine_return.previous_open_count,
        new_open_count: invoked.engine_return.new_open_count,
        highest_allocated_page: floor.highest_allocated_page_at_close,
        cumulative_cleanup_rent: floor.cumulative_cleanup_rent,
    };
    let instruction = Instruction {
        program_id: invoked.coordinator,
        accounts: vec![AccountMeta::new_readonly(*accounts[11].key, true)],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    backend
        .invoke_signed(
            &instruction,
            &[accounts[11].clone(), accounts[12].clone()],
            &[&[b"__event_authority", &[authority.bump]]],
        )
        .map_err(RuntimeError::Program)?;
    invoked.verify_accounts(accounts)?;
    Ok(event)
}

pub fn process_owner_page_close_event_cpi(
    executing_program: &Pubkey,
    coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        coordinator,
        accounts,
    )?;
    OwnerSovereignPageClosedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}
