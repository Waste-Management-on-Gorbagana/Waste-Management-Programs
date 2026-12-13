use alloc::{boxed::Box, vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{EngineState, GorVault, Lifecycle, VaultState},
    business_settlement as abi, encode_account,
    events::{BusinessSovereignDrainedV1, SovereignEventHeader},
    pda::{associated_token_address, CoordinatorPda},
    AccountLayout,
};

use super::{plan_drain, DrainAccounting, PhysicalVaultBalances};
use crate::{
    coordinator_sell::{update_expected_token, ExpectedAccount},
    dispatch::ProgramIds,
    fee_policy::LoadedFeePolicyVaults,
    sovereign_account::FinancialSovereign,
    RuntimeError,
};

struct Prepared {
    loaded: Box<LoadedFeePolicyVaults>,
    amounts: DrainAccounting,
    destination_after: u64,
    authority_after: u64,
}

fn invalid() -> RuntimeError {
    RuntimeError::AccountRelationship
}

fn overflow() -> RuntimeError {
    RuntimeError::Program(ProgramError::ArithmeticOverflow)
}

fn closed_floor(
    floor: &mut FinancialSovereign,
    prepared: &Prepared,
    destination: &Pubkey,
    timestamp: i64,
) {
    let a = prepared.amounts;
    floor.lifecycle = Lifecycle::Closed;
    floor.closed_at = timestamp;
    floor.creator_token_recipient = destination.to_bytes();
    floor.gross_tokens_returned = a.tokens_returned;
    floor.net_tokens_returned = a.tokens_returned;
    floor.total_principal_gor_returned = a.principal_returned;
    floor.total_creator_fees_returned = a.creator_fees_returned;
    floor.total_surplus_gor_returned = a.gor_surplus;
    floor.pre_close_outstanding_settled_tokens = a.pre_close_outstanding_tokens;
    floor.final_creator_fees_accrued = a.final_creator_fees_accrued;
    floor.final_creator_fees_claimed = a.final_creator_fees_claimed;
    floor.highest_allocated_page_at_close = prepared.loaded.accounts.pool.highest_allocated_page;
    floor.remaining_bin_arrays = prepared.loaded.accounts.pool.open_bin_array_count;
    floor.remaining_vaults = 2;
}

#[inline(never)]
fn load_vaults(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    rent: &Rent,
) -> Result<Box<LoadedFeePolicyVaults>, RuntimeError> {
    Ok(Box::new(
        crate::fee_policy::load_fee_policy_vaults_with_rent(
            &c[1],
            &c[2],
            &c[3],
            &c[4],
            &c[5],
            ids,
            || Ok(rent.clone()),
        )?,
    ))
}

#[inline(never)]
fn prepare(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    engine: bool,
    rent: &Rent,
    clock: &Clock,
) -> Result<Box<Prepared>, RuntimeError> {
    if ids.coordinator != Pubkey::new_from_array([6; 32])
        || ids.engine != Pubkey::new_from_array([5; 32])
    {
        return Err(RuntimeError::WrongProgram);
    }
    let count = if engine {
        abi::ENGINE_DRAIN_ACCOUNT_COUNT
    } else {
        abi::DRAIN_ACCOUNT_COUNT
    };
    if c.len() != count {
        return Err(RuntimeError::Program(ProgramError::NotEnoughAccountKeys));
    }
    for (role, info) in c.iter().enumerate() {
        if info.is_writable != abi::drain_writable(role)
            || info.is_signer != (role == 0 || (engine && role == 1))
            || info.executable != matches!(role, 9 | 10 | 12)
            || c[..role].iter().any(|other| other.key == info.key)
        {
            return Err(invalid());
        }
    }
    if c[0].owner != &system_program::ID
        || !c[0].data_is_empty()
        || c[9].key != c[5].owner
        || c[10].key != &ids.engine
    {
        return Err(invalid());
    }
    if !engine {
        let event = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .map_err(RuntimeError::Pda)?;
        if c[11].key.to_bytes() != event.address || c[12].key != &ids.coordinator {
            return Err(invalid());
        }
    }
    let loaded = load_vaults(ids, c, rent)?;
    let floor = &loaded.accounts.sovereign;
    let pool = &loaded.accounts.pool;
    if floor.creator != c[0].key.to_bytes()
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
        || loaded.gor_vault.rent_refund_recipient != floor.creator
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || pool.open_bin_array_count != pool.highest_allocated_page + 1
        || pool.active_bin >= pool.total_bins
        || pool.active_bin / 128 > pool.highest_allocated_page
        || pool.open_vault_count != 2
        || floor.cumulative_cleanup_rent != 0
        || floor.closure_token_transfer_fee != 0
        || floor.vault_withheld_harvested_to_mint != 0
    {
        return Err(invalid());
    }
    if !engine {
        if !matches!(
            (floor.lifecycle, pool.pool_state),
            (Lifecycle::Open, EngineState::Trading) | (Lifecycle::Paused, EngineState::Paused)
        ) || floor.closed_at != 0
            || floor.creator_token_recipient != [0; 32]
            || floor.highest_allocated_page_at_close != 0
            || floor.remaining_bin_arrays != 0
            || floor.remaining_vaults != 0
            || [
                floor.gross_tokens_returned,
                floor.net_tokens_returned,
                floor.total_principal_gor_returned,
                floor.total_creator_fees_returned,
                floor.total_surplus_gor_returned,
                floor.pre_close_outstanding_settled_tokens,
                floor.final_creator_fees_accrued,
                floor.final_creator_fees_claimed,
            ]
            .iter()
            .any(|value| *value != 0)
        {
            return Err(invalid());
        }
    } else if floor.lifecycle != Lifecycle::Closed || floor.event_sequence == 0 {
        return Err(invalid());
    }
    crate::ownership::validate_unlocked_business_ownership(
        c[0].key, c[1].key, c[2].key, &c[7], &c[8], ids,
    )?;
    if crate::mint::load_mint(&c[5], c[5].key, c[9].key)?
        .transfer_fee_config
        .is_some()
    {
        return Err(RuntimeError::UnsupportedMintExtension);
    }
    if associated_token_address(&floor.creator, &floor.token_mint, &floor.token_program)
        .map_err(RuntimeError::Pda)?
        .address
        != c[6].key.to_bytes()
        || c[6].owner != c[9].key
        || c[6].lamports() < rent.minimum_balance(c[6].data_len())
    {
        return Err(invalid());
    }
    let destination = crate::token_vault::decode_vault(
        &c[6].try_borrow_data().map_err(RuntimeError::Program)?,
        c[9].key,
        c[5].key,
        c[0].key,
        false,
    )?;
    let amounts = plan_drain(
        pool,
        &loaded.gor_vault,
        PhysicalVaultBalances {
            spendable_tokens: loaded.token_balances.spendable_tokens,
            withheld_tokens: loaded.token_balances.withheld_tokens,
            gor_lamports: c[3].lamports(),
            gor_rent_minimum: rent.minimum_balance(GorVault::LEN),
        },
    )?;
    let destination_after = destination
        .spendable_tokens
        .checked_add(amounts.tokens_returned)
        .ok_or_else(overflow)?;
    let authority_after = c[0]
        .lamports()
        .checked_add(amounts.gor_returned)
        .ok_or_else(overflow)?;
    if destination.withheld_tokens != 0
        || (authority_after != 0 && authority_after < rent.minimum_balance(0))
    {
        return Err(invalid());
    }
    let prepared = Box::new(Prepared {
        loaded,
        amounts,
        destination_after,
        authority_after,
    });
    if engine {
        let mut expected = prepared.loaded.accounts.sovereign.clone();
        closed_floor(&mut expected, &prepared, c[6].key, clock.unix_timestamp);
        if expected != prepared.loaded.accounts.sovereign {
            return Err(invalid());
        }
    }
    Ok(prepared)
}

#[inline(never)]
fn expected_accounts(
    c: &[AccountInfo<'_>],
    prepared: &Prepared,
    next_floor: &FinancialSovereign,
) -> Result<Vec<ExpectedAccount>, RuntimeError> {
    let mut expected = c
        .iter()
        .map(|info| {
            Ok(ExpectedAccount {
                data: if info.executable {
                    None
                } else {
                    Some(
                        info.try_borrow_data()
                            .map_err(RuntimeError::Program)?
                            .to_vec(),
                    )
                },
                lamports: info.lamports(),
                owner: *info.owner,
                executable: info.executable,
            })
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    expected[0].lamports = prepared.authority_after;
    expected[1].data = Some(next_floor.encode().map_err(RuntimeError::Abi)?);
    let mut pool = prepared.loaded.accounts.pool.clone();
    pool.pool_state = EngineState::Unwound;
    pool.spendable_token_reserve = 0;
    pool.principal_gor_reserve = 0;
    pool.outstanding_settled_tokens = 0;
    pool.unclaimed_creator_fees = 0;
    pool.cumulative_creator_fees_claimed = pool.cumulative_creator_fees_accrued;
    let mut gor = prepared.loaded.gor_vault.clone();
    gor.vault_state = VaultState::Drained;
    gor.accounted_principal_gor = 0;
    gor.accounted_creator_fees = 0;
    super::validate_drained_accounting(&pool, &gor, prepared.amounts.pre_close_outstanding_tokens)?;
    expected[2].data = Some(encode_account(&pool).map_err(RuntimeError::Abi)?);
    expected[3].data = Some(encode_account(&gor).map_err(RuntimeError::Abi)?);
    expected[3].lamports = prepared.amounts.gor_rent_retained;
    update_expected_token(&mut expected[4], c[9].key, 0, 0, false)?;
    update_expected_token(
        &mut expected[6],
        c[9].key,
        prepared.destination_after,
        0,
        false,
    )?;
    Ok(expected)
}

fn store_expected(
    c: &[AccountInfo<'_>],
    expected: &[ExpectedAccount],
    role: usize,
) -> Result<(), RuntimeError> {
    let bytes = expected[role].data.as_ref().ok_or_else(invalid)?;
    let mut data = c[role]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    if data.len() != bytes.len() {
        return Err(invalid());
    }
    data.copy_from_slice(bytes);
    Ok(())
}

fn reconcile(c: &[AccountInfo<'_>], expected: &[ExpectedAccount]) -> Result<(), RuntimeError> {
    for (info, state) in c.iter().zip(expected) {
        if info.lamports() != state.lamports
            || info.owner != &state.owner
            || info.executable != state.executable
        {
            return Err(invalid());
        }
        if let Some(data) = &state.data {
            if info
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .as_ref()
                != data
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

pub fn engine(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    engine_with(
        program,
        ids,
        c,
        crate::sysvars::read_rent,
        crate::sysvars::read_clock,
        |ix, infos, seeds| {
            solana_cpi::invoke_signed(ix, infos, seeds).map_err(RuntimeError::Program)
        },
    )
}

fn engine_with<'info>(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'info>],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let prepared = prepare(ids, c, true, &read_rent()?, &read_clock()?)?;
    let expected = expected_accounts(c, &prepared, &prepared.loaded.accounts.sovereign)?;
    store_expected(c, &expected, 2)?;
    store_expected(c, &expected, 3)?;
    let bump = [prepared.loaded.accounts.pool.bump];
    if prepared.amounts.tokens_returned != 0 {
        let ix = spl_token_2022::instruction::transfer_checked(
            c[9].key,
            c[4].key,
            c[5].key,
            c[6].key,
            c[2].key,
            &[],
            prepared.amounts.tokens_returned,
            prepared.loaded.accounts.pool.token_decimals,
        )
        .map_err(RuntimeError::Program)?;
        invoke(
            &ix,
            &[
                c[4].clone(),
                c[5].clone(),
                c[6].clone(),
                c[2].clone(),
                c[9].clone(),
            ],
            &[&[b"engine_pool", c[1].key.as_ref(), &bump]],
        )?;
    }
    // Reconcile token CPI before assigning native balances, so unexpected CPI debits cannot be masked.
    for role in [0, 3] {
        let before = if role == 0 {
            prepared.authority_after - prepared.amounts.gor_returned
        } else {
            prepared.amounts.gor_rent_retained + prepared.amounts.gor_returned
        };
        if c[role].lamports() != before {
            return Err(invalid());
        }
    }
    **c[3]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = expected[3].lamports;
    **c[0]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = expected[0].lamports;
    reconcile(c, &expected)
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
        crate::sysvars::read_rent,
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
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.coordinator
        || data.len() != abi::DRAIN_PAYLOAD_LEN
        || !data.starts_with(&abi::DRAIN_PREFIX)
    {
        return Err(RuntimeError::Program(ProgramError::InvalidInstructionData));
    }
    let clock = read_clock()?;
    let prepared = prepare(ids, c, false, &read_rent()?, &clock)?;
    let mut floor = prepared.loaded.accounts.sovereign.clone();
    floor.event_sequence = floor.event_sequence.checked_add(1).ok_or_else(overflow)?;
    closed_floor(&mut floor, &prepared, c[6].key, clock.unix_timestamp);
    let event = make_event(c, &prepared, &floor, &clock)
        .encode_cpi()
        .map_err(RuntimeError::Abi)?;
    let expected = expected_accounts(c, &prepared, &floor)?;
    store_expected(c, &expected, 1)?;
    let metas = c[..abi::ENGINE_DRAIN_ACCOUNT_COUNT]
        .iter()
        .enumerate()
        .map(|(role, info)| AccountMeta {
            pubkey: *info.key,
            is_writable: abi::drain_writable(role),
            is_signer: role <= 1,
        })
        .collect();
    invoke(
        &Instruction {
            program_id: ids.engine,
            accounts: metas,
            data: abi::ENGINE_DRAIN_PREFIX.to_vec(),
        },
        &c[..abi::ENGINE_DRAIN_ACCOUNT_COUNT],
        &[&[
            b"sovereign",
            &floor.sovereign_id.to_le_bytes(),
            &[floor.bump],
        ]],
    )?;
    reconcile(c, &expected)?;
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    invoke(
        &Instruction {
            program_id: ids.coordinator,
            accounts: vec![AccountMeta::new_readonly(*c[11].key, true)],
            data: event,
        },
        &[c[11].clone(), c[12].clone()],
        &[&[b"__event_authority", &[event_authority.bump]]],
    )?;
    reconcile(c, &expected)
}

fn make_event(
    c: &[AccountInfo<'_>],
    prepared: &Prepared,
    floor: &FinancialSovereign,
    clock: &Clock,
) -> BusinessSovereignDrainedV1 {
    let a = prepared.amounts;
    BusinessSovereignDrainedV1 {
        header: SovereignEventHeader {
            event_version: BusinessSovereignDrainedV1::VERSION,
            sovereign_id: floor.sovereign_id,
            sovereign: c[1].key.to_bytes(),
            engine_pool: c[2].key.to_bytes(),
            sequence: floor.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        business_authority: floor.creator,
        token_mint: floor.token_mint,
        token_program: floor.token_program,
        token_recipient: c[6].key.to_bytes(),
        previous_lifecycle: prepared.loaded.accounts.sovereign.lifecycle,
        accounted_tokens: a.accounted_tokens,
        token_surplus: a.token_surplus,
        tokens_returned: a.tokens_returned,
        principal_returned: a.principal_returned,
        creator_fees_returned: a.creator_fees_returned,
        gor_surplus: a.gor_surplus,
        gor_returned: a.gor_returned,
        gor_rent_retained: a.gor_rent_retained,
        pre_close_outstanding_tokens: a.pre_close_outstanding_tokens,
        final_creator_fees_accrued: a.final_creator_fees_accrued,
        final_creator_fees_claimed: a.final_creator_fees_claimed,
        highest_allocated_page: floor.highest_allocated_page_at_close,
        remaining_bin_arrays: floor.remaining_bin_arrays,
        remaining_vaults: floor.remaining_vaults,
        remaining_state_accounts: 5,
    }
}

pub fn process_event(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(program, &ids.coordinator, c)?;
    BusinessSovereignDrainedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
