use alloc::{boxed::Box, vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::clock::Clock;
use sovereign_protocol_abi::{
    accounts::{GorVault, Lifecycle},
    business_settlement as abi, decode_bin_array_view, encode_account,
    events::{BusinessSovereignPageClosedV1, SovereignEventHeader},
    pda::{associated_token_address, CoordinatorPda, EnginePda},
    AccountView,
};

use super::snapshot::Snapshot;
use crate::{
    account_close, dispatch::ProgramIds, fee_policy::LoadedFeePolicyAccounts, RuntimeError,
};

fn invalid() -> RuntimeError {
    RuntimeError::AccountRelationship
}

fn overflow() -> RuntimeError {
    RuntimeError::Program(ProgramError::ArithmeticOverflow)
}

struct Prepared {
    sovereign_id: u64,
    sovereign_bump: u8,
    floor_before: Snapshot,
    floor_after: Vec<u8>,
    pool_after: Vec<u8>,
    expected: Vec<Snapshot>,
    event: Vec<u8>,
}

fn page_index(data: &[u8], engine: bool) -> Result<u32, RuntimeError> {
    let prefix = if engine {
        abi::ENGINE_PAGE_PREFIX
    } else {
        abi::PAGE_PREFIX
    };
    if data.len() != abi::PAGE_PAYLOAD_LEN || !data.starts_with(&prefix) {
        return Err(RuntimeError::Program(ProgramError::InvalidInstructionData));
    }
    Ok(u32::from_le_bytes(data[8..12].try_into().unwrap()))
}

#[inline(never)]
fn load_accounts(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
) -> Result<Box<LoadedFeePolicyAccounts>, RuntimeError> {
    Ok(Box::new(crate::fee_policy::load_fee_policy_accounts(
        &c[0],
        &c[1],
        &ids.engine,
        &ids.coordinator,
    )?))
}

#[inline(never)]
fn prepare(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    index: u32,
    engine: bool,
    clock: &Clock,
) -> Result<Box<Prepared>, RuntimeError> {
    if ids.coordinator != Pubkey::new_from_array([6; 32])
        || ids.engine != Pubkey::new_from_array([5; 32])
    {
        return Err(RuntimeError::WrongProgram);
    }
    let count = if engine {
        abi::ENGINE_PAGE_ACCOUNT_COUNT
    } else {
        abi::PAGE_ACCOUNT_COUNT
    };
    if c.len() != count {
        return Err(RuntimeError::Program(ProgramError::NotEnoughAccountKeys));
    }
    for (role, account) in c.iter().enumerate() {
        if account.is_writable != abi::page_writable(role)
            || (role != 3 && account.is_signer != (engine && role == 0))
            || account.executable != matches!(role, 5 | 7)
            || c[..role].iter().any(|other| other.key == account.key)
        {
            return Err(invalid());
        }
    }
    if c[5].key != &ids.engine {
        return Err(invalid());
    }
    if !engine {
        let event = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .map_err(RuntimeError::Pda)?;
        if c[6].key.to_bytes() != event.address || c[7].key != &ids.coordinator {
            return Err(invalid());
        }
    }
    let mut loaded = load_accounts(ids, c)?;
    let LoadedFeePolicyAccounts {
        sovereign: floor,
        pool,
    } = loaded.as_mut();
    let gor: GorVault =
        crate::decode_runtime_account(&c[4], &Pubkey::new_from_array(pool.gor_vault), &ids.engine)?;
    if gor.bump != pool.gor_vault_bump
        || gor.sovereign != c[0].key.to_bytes()
        || gor.engine_pool != c[1].key.to_bytes()
        || gor.rent_refund_recipient != floor.creator
        || floor.lifecycle != Lifecycle::Closed
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.event_sequence == 0
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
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
        || index > pool.highest_allocated_page
        || floor.gross_tokens_returned != floor.net_tokens_returned
        || floor.closure_token_transfer_fee != 0
        || floor.vault_withheld_harvested_to_mint != 0
        || floor.final_creator_fees_accrued != pool.cumulative_creator_fees_accrued
        || floor.final_creator_fees_claimed != pool.cumulative_creator_fees_claimed
        || floor.creator_token_recipient
            != associated_token_address(&floor.creator, &floor.token_mint, &floor.token_program)
                .map_err(RuntimeError::Pda)?
                .address
    {
        return Err(invalid());
    }
    super::validate_drained_accounting(pool, &gor, floor.pre_close_outstanding_settled_tokens)?;
    let canonical = EnginePda::BinArray {
        sovereign: &c[0].key.to_bytes(),
        page_index: index,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    {
        let data = c[2].try_borrow_data().map_err(RuntimeError::Program)?;
        let address = c[2].key.to_bytes();
        let owner = c[2].owner.to_bytes();
        let page = decode_bin_array_view(
            AccountView {
                address: &address,
                owner: &owner,
                data: &data,
            },
            &canonical.address,
            &ids.engine.to_bytes(),
        )
        .map_err(RuntimeError::Abi)?;
        if page.bump != canonical.bump
            || page.page_index != index
            || u32::from(page.initialized_bins) != (pool.total_bins - index * 128).min(128)
            || page.sovereign != c[0].key.to_bytes()
            || page.engine_pool != c[1].key.to_bytes()
            || page.rent_refund_recipient != c[3].key.to_bytes()
        {
            return Err(invalid());
        }
        // Bin balances are historical after the authenticated drain, not live liabilities.
    }
    let recovered = c[2].lamports();
    let recipient_after = c[3]
        .lamports()
        .checked_add(recovered)
        .ok_or_else(overflow)?;
    let mut expected = c
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    let floor_before = expected[0];
    let previous_open_count = pool.open_bin_array_count;
    pool.open_bin_array_count -= 1;
    floor.remaining_bin_arrays -= 1;
    floor.event_sequence = floor.event_sequence.checked_add(1).ok_or_else(overflow)?;
    floor.cumulative_cleanup_rent = floor.cumulative_cleanup_rent.saturating_add(recovered);
    let floor_after = floor.encode().map_err(RuntimeError::Abi)?;
    let pool_after = encode_account(pool).map_err(RuntimeError::Abi)?;
    expected[0] = expected[0].with_data(&floor_after);
    expected[1] = expected[1].with_data(&pool_after);
    expected[2] = expected[2].with_data(&[]);
    expected[2].owner = system_program::ID;
    expected[2].lamports = 0;
    expected[3].lamports = recipient_after;
    let event = BusinessSovereignPageClosedV1 {
        header: SovereignEventHeader {
            event_version: BusinessSovereignPageClosedV1::VERSION,
            sovereign_id: floor.sovereign_id,
            sovereign: c[0].key.to_bytes(),
            engine_pool: c[1].key.to_bytes(),
            sequence: floor.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        bin_array: c[2].key.to_bytes(),
        page_index: index,
        rent_refund_recipient: c[3].key.to_bytes(),
        recovered_lamports: recovered,
        previous_open_count,
        new_open_count: pool.open_bin_array_count,
        highest_allocated_page: pool.highest_allocated_page,
        cumulative_cleanup_rent: floor.cumulative_cleanup_rent,
    }
    .encode_cpi()
    .map_err(RuntimeError::Abi)?;
    Ok(Box::new(Prepared {
        sovereign_id: floor.sovereign_id,
        sovereign_bump: floor.bump,
        floor_before,
        floor_after,
        pool_after,
        expected,
        event,
    }))
}

fn store(account: &AccountInfo<'_>, data: &[u8]) -> Result<(), RuntimeError> {
    let mut target = account
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    if target.len() != data.len() {
        return Err(invalid());
    }
    target.copy_from_slice(data);
    Ok(())
}

fn reconcile(c: &[AccountInfo<'_>], p: &Prepared, engine_phase: bool) -> Result<(), RuntimeError> {
    for (role, account) in c.iter().enumerate() {
        let state = if engine_phase && role == 0 {
            &p.floor_before
        } else {
            &p.expected[role]
        };
        if !state.matches(account)? {
            return Err(invalid());
        }
    }
    if !account_close::closed(&c[2]) {
        return Err(invalid());
    }
    Ok(())
}

pub fn engine(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    engine_with(program, ids, c, data, account_close::close_owned)
}

fn engine_with(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
    close: impl FnOnce(&AccountInfo<'_>, &AccountInfo<'_>, &Pubkey) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let p = prepare(ids, c, page_index(data, true)?, true, &Clock::default())?;
    store(&c[1], &p.pool_after)?;
    close(&c[2], &c[3], &ids.engine)?;
    reconcile(c, &p, true)
}

pub fn coordinator(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    coordinator_with(
        program,
        ids,
        c,
        data,
        crate::sysvars::read_clock,
        |ix, infos, seeds| {
            solana_cpi::invoke_signed(ix, infos, seeds).map_err(RuntimeError::Program)
        },
    )
}

fn coordinator_with<'info>(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'info>],
    data: &[u8],
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    let index = page_index(data, false)?;
    let p = prepare(ids, c, index, false, &read_clock()?)?;
    invoke(
        &Instruction {
            program_id: ids.engine,
            accounts: c[..abi::ENGINE_PAGE_ACCOUNT_COUNT]
                .iter()
                .enumerate()
                .map(|(role, a)| AccountMeta {
                    pubkey: *a.key,
                    is_writable: abi::page_writable(role),
                    is_signer: role == 0,
                })
                .collect(),
            data: [abi::ENGINE_PAGE_PREFIX.as_slice(), &index.to_le_bytes()].concat(),
        },
        &c[..abi::ENGINE_PAGE_ACCOUNT_COUNT],
        &[&[
            b"sovereign",
            &p.sovereign_id.to_le_bytes(),
            &[p.sovereign_bump],
        ]],
    )?;
    reconcile(c, &p, true)?;
    store(&c[0], &p.floor_after)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    invoke(
        &Instruction {
            program_id: ids.coordinator,
            accounts: vec![AccountMeta::new_readonly(*c[6].key, true)],
            data: p.event.clone(),
        },
        &[c[6].clone(), c[7].clone()],
        &[&[b"__event_authority", &[event.bump]]],
    )?;
    reconcile(c, &p, false)
}

pub fn process_event(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(program, &ids.coordinator, c)?;
    BusinessSovereignPageClosedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
