use super::{plan_late_assets, snapshot::Snapshot, PhysicalVaultBalances};
use crate::{
    account_close,
    coordinator_sell::{update_expected_token, ExpectedAccount},
    dispatch::ProgramIds,
    fee_policy::LoadedFeePolicyAccounts,
    RuntimeError,
};
use alloc::{boxed::Box, vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{GorVault, Lifecycle, SovereignName},
    business_settlement as abi, encode_account,
    events::{BusinessSovereignFinalizedV1, SovereignEventHeader},
    pda::{associated_token_address, CoordinatorPda},
    AccountLayout,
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
    pool_bump: u8,
    decimals: u8,
    tokens: u64,
    late_gor: u64,
    pool_closing: Vec<u8>,
    after_transfer: Vec<Snapshot>,
    after_token_close: Vec<Snapshot>,
    after_engine: Vec<Snapshot>,
    after_final: Vec<Snapshot>,
    event: Vec<u8>,
}

#[inline(never)]
fn load_accounts(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
) -> Result<Box<LoadedFeePolicyAccounts>, RuntimeError> {
    Ok(Box::new(crate::fee_policy::load_fee_policy_accounts(
        &c[1],
        &c[3],
        &ids.engine,
        &ids.coordinator,
    )?))
}

fn token_snapshot(info: &AccountInfo<'_>, amount: u64) -> Result<Snapshot, RuntimeError> {
    let mut state = ExpectedAccount {
        data: Some(
            info.try_borrow_data()
                .map_err(RuntimeError::Program)?
                .to_vec(),
        ),
        lamports: info.lamports(),
        owner: *info.owner,
        executable: info.executable,
    };
    update_expected_token(&mut state, info.owner, amount, 0, false)?;
    Ok(Snapshot::read(info)?.with_data(state.data.as_ref().ok_or_else(invalid)?))
}

fn closed_snapshot(mut state: Snapshot) -> Snapshot {
    state = state.with_data(&[]);
    state.owner = system_program::ID;
    state.lamports = 0;
    state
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
        abi::ENGINE_FINALIZE_ACCOUNT_COUNT
    } else {
        abi::FINALIZE_ACCOUNT_COUNT
    };
    if c.len() != count {
        return Err(RuntimeError::Program(ProgramError::NotEnoughAccountKeys));
    }
    for (role, a) in c.iter().enumerate() {
        if a.is_writable != abi::finalize_writable(role)
            || a.is_signer != (role == 0 || (engine && role == 1))
            || a.executable != matches!(role, 10 | 11 | 13)
            || c[..role].iter().any(|other| other.key == a.key)
        {
            return Err(invalid());
        }
    }
    if c[0].owner != &system_program::ID
        || !c[0].data_is_empty()
        || c[11].key != &ids.engine
        || c[10].key != c[6].owner
    {
        return Err(invalid());
    }
    if !engine {
        let event = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .map_err(RuntimeError::Pda)?;
        if c[12].key.to_bytes() != event.address || c[13].key != &ids.coordinator {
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
    if floor.lifecycle != Lifecycle::Closed
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.event_sequence == 0
        || floor.remaining_bin_arrays != 0
        || pool.open_bin_array_count != 0
        || floor.remaining_vaults != 2
        || pool.open_vault_count != 2
        || floor.creator != c[0].key.to_bytes()
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
        || gor.rent_refund_recipient != floor.creator
        || gor.sovereign != c[1].key.to_bytes()
        || gor.engine_pool != c[3].key.to_bytes()
        || gor.bump != pool.gor_vault_bump
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || floor.highest_allocated_page_at_close != pool.highest_allocated_page
        || floor.gross_tokens_returned != floor.net_tokens_returned
        || floor.closure_token_transfer_fee != 0
        || floor.vault_withheld_harvested_to_mint != 0
        || floor.final_creator_fees_accrued != pool.cumulative_creator_fees_accrued
        || floor.final_creator_fees_claimed != pool.cumulative_creator_fees_claimed
        || floor.sovereign_name != c[2].key.to_bytes()
        || floor.token_mint != c[6].key.to_bytes()
        || floor.token_program != c[10].key.to_bytes()
        || pool.token_vault != c[5].key.to_bytes()
        || floor.creator_token_recipient != c[7].key.to_bytes()
        || associated_token_address(&floor.creator, &floor.token_mint, &floor.token_program)
            .map_err(RuntimeError::Pda)?
            .address
            != c[7].key.to_bytes()
    {
        return Err(invalid());
    }
    let name: SovereignName = crate::decode_runtime_account(&c[2], c[2].key, &ids.coordinator)?;
    CoordinatorPda::SovereignName {
        creator: &floor.creator,
        normalized_name_hash: &floor.normalized_name_hash,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?
    .validate(&c[2].key.to_bytes(), name.bump)
    .map_err(RuntimeError::Pda)?;
    if name.creator != floor.creator
        || name.sovereign != c[1].key.to_bytes()
        || name.normalized_name_hash != floor.normalized_name_hash
        || name.rent_refund_recipient != floor.creator
    {
        return Err(invalid());
    }
    crate::ownership::validate_unlocked_business_ownership(
        c[0].key, c[1].key, c[3].key, &c[8], &c[9], ids,
    )?;
    let mint = crate::mint::load_mint(&c[6], c[6].key, c[10].key)?;
    if mint.transfer_fee_config.is_some() {
        return Err(RuntimeError::UnsupportedMintExtension);
    }
    if mint.base.decimals != pool.token_decimals {
        return Err(invalid());
    }
    let balances = |role: usize, authority: &Pubkey| {
        if c[role].owner != c[10].key
            || c[role].lamports() < rent.minimum_balance(c[role].data_len())
        {
            return Err(invalid());
        }
        crate::token_vault::decode_vault(
            &c[role].try_borrow_data().map_err(RuntimeError::Program)?,
            c[10].key,
            c[6].key,
            authority,
            false,
        )
    };
    let source = balances(5, c[3].key)?;
    let destination = balances(7, c[0].key)?;
    if destination.withheld_tokens != 0 {
        return Err(invalid());
    }
    let late = plan_late_assets(
        pool,
        &gor,
        floor.pre_close_outstanding_settled_tokens,
        PhysicalVaultBalances {
            spendable_tokens: source.spendable_tokens,
            withheld_tokens: source.withheld_tokens,
            gor_lamports: c[4].lamports(),
            gor_rent_minimum: rent.minimum_balance(GorVault::LEN),
        },
    )?;
    let destination_after = destination
        .spendable_tokens
        .checked_add(late.tokens)
        .ok_or_else(overflow)?;
    let native = |roles: &[usize]| {
        roles.iter().try_fold(0u64, |sum, role| {
            sum.checked_add(c[*role].lamports()).ok_or_else(overflow)
        })
    };
    let engine_native = native(&abi::ENGINE_FINALIZE_CLOSED_ROLES)?;
    let total_native = native(&abi::FINALIZE_CLOSED_ROLES)?;
    let engine_after = c[0]
        .lamports()
        .checked_add(engine_native)
        .ok_or_else(overflow)?;
    let authority_after = c[0]
        .lamports()
        .checked_add(total_native)
        .ok_or_else(overflow)?;
    let sequence = floor.event_sequence.checked_add(1).ok_or_else(overflow)?;
    let terminal_rent = total_native.checked_sub(late.gor).ok_or_else(invalid)?;
    let mut after_transfer = c
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    after_transfer[5] = token_snapshot(&c[5], 0)?;
    after_transfer[7] = token_snapshot(&c[7], destination_after)?;
    pool.open_vault_count = 0;
    let pool_closing = encode_account(pool).map_err(RuntimeError::Abi)?;
    let mut after_token_close = after_transfer.clone();
    after_token_close[3] = after_token_close[3].with_data(&pool_closing);
    after_token_close[5] = closed_snapshot(after_token_close[5]);
    after_token_close[0].lamports = c[0]
        .lamports()
        .checked_add(c[5].lamports())
        .ok_or_else(overflow)?;
    let mut after_engine = after_transfer.clone();
    for role in abi::ENGINE_FINALIZE_CLOSED_ROLES {
        after_engine[role] = closed_snapshot(after_engine[role]);
    }
    after_engine[0].lamports = engine_after;
    let mut after_final = after_engine.clone();
    for role in abi::FINALIZE_CLOSED_ROLES {
        after_final[role] = closed_snapshot(after_final[role]);
    }
    after_final[0].lamports = authority_after;
    let event = BusinessSovereignFinalizedV1 {
        header: SovereignEventHeader {
            event_version: BusinessSovereignFinalizedV1::VERSION,
            sovereign_id: floor.sovereign_id,
            sovereign: c[1].key.to_bytes(),
            engine_pool: c[3].key.to_bytes(),
            sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        business_authority: floor.creator,
        token_mint: floor.token_mint,
        token_program: floor.token_program,
        token_recipient: floor.creator_token_recipient,
        pre_close_outstanding_tokens: floor.pre_close_outstanding_settled_tokens,
        original_tokens_returned: floor.net_tokens_returned,
        original_principal_returned: floor.total_principal_gor_returned,
        original_creator_fees_returned: floor.total_creator_fees_returned,
        original_gor_surplus: floor.total_surplus_gor_returned,
        final_creator_fees_accrued: floor.final_creator_fees_accrued,
        final_creator_fees_claimed: floor.final_creator_fees_claimed,
        late_tokens_returned: late.tokens,
        late_gor_returned: late.gor,
        native_returned: total_native,
        terminal_rent_recovered: terminal_rent,
        total_cleanup_rent: floor.cumulative_cleanup_rent.saturating_add(terminal_rent),
        highest_allocated_page: floor.highest_allocated_page_at_close,
        remaining_state_accounts: 0,
    }
    .encode_cpi()
    .map_err(RuntimeError::Abi)?;
    Ok(Box::new(Prepared {
        sovereign_id: floor.sovereign_id,
        sovereign_bump: floor.bump,
        pool_bump: pool.bump,
        decimals: pool.token_decimals,
        tokens: late.tokens,
        late_gor: late.gor,
        pool_closing,
        after_transfer,
        after_token_close,
        after_engine,
        after_final,
        event,
    }))
}

fn reconcile(c: &[AccountInfo<'_>], expected: &[Snapshot]) -> Result<(), RuntimeError> {
    if c.len() != expected.len() {
        return Err(invalid());
    }
    for (account, snapshot) in c.iter().zip(expected) {
        if !snapshot.matches(account)? {
            return Err(invalid());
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
        |ix, infos, seeds| {
            solana_cpi::invoke_signed(ix, infos, seeds).map_err(RuntimeError::Program)
        },
        account_close::close_owned,
    )
}

fn engine_with<'info>(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'info>],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    mut close: impl FnMut(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let p = prepare(ids, c, true, &read_rent()?, &Clock::default())?;
    let bump = [p.pool_bump];
    let seeds: &[&[u8]] = &[b"engine_pool", c[1].key.as_ref(), &bump];
    if p.tokens != 0 {
        let ix = spl_token_2022::instruction::transfer_checked(
            c[10].key,
            c[5].key,
            c[6].key,
            c[7].key,
            c[3].key,
            &[],
            p.tokens,
            p.decimals,
        )
        .map_err(RuntimeError::Program)?;
        invoke(
            &ix,
            &[
                c[5].clone(),
                c[6].clone(),
                c[7].clone(),
                c[3].clone(),
                c[10].clone(),
            ],
            &[seeds],
        )?;
    }
    reconcile(c, &p.after_transfer)?;
    c[3].try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&p.pool_closing);
    let ix =
        spl_token_2022::instruction::close_account(c[10].key, c[5].key, c[0].key, c[3].key, &[])
            .map_err(RuntimeError::Program)?;
    invoke(
        &ix,
        &[c[5].clone(), c[0].clone(), c[3].clone(), c[10].clone()],
        &[seeds],
    )?;
    reconcile(c, &p.after_token_close)?;
    // The SPL CPI includes the recipient but not GOR; move both native balances afterward.
    **c[4]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? -= p.late_gor;
    **c[0]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? += p.late_gor;
    for role in [4, 9, 3] {
        close(&c[role], &c[0], &ids.engine)?;
    }
    reconcile(c, &p.after_engine)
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
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        |ix, infos, seeds| {
            solana_cpi::invoke_signed(ix, infos, seeds).map_err(RuntimeError::Program)
        },
        account_close::close_owned,
    )
}

fn coordinator_with<'info>(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'info>],
    data: &[u8],
    read_context: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    mut close: impl FnMut(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if program != &ids.coordinator
        || data.len() != abi::FINALIZE_PAYLOAD_LEN
        || !data.starts_with(&abi::FINALIZE_PREFIX)
    {
        return Err(RuntimeError::Program(ProgramError::InvalidInstructionData));
    }
    let (rent, clock) = read_context()?;
    let p = prepare(ids, c, false, &rent, &clock)?;
    invoke(
        &Instruction {
            program_id: ids.engine,
            accounts: c[..abi::ENGINE_FINALIZE_ACCOUNT_COUNT]
                .iter()
                .enumerate()
                .map(|(role, a)| AccountMeta {
                    pubkey: *a.key,
                    is_writable: abi::finalize_writable(role),
                    is_signer: role <= 1,
                })
                .collect(),
            data: abi::ENGINE_FINALIZE_PREFIX.to_vec(),
        },
        &c[..abi::ENGINE_FINALIZE_ACCOUNT_COUNT],
        &[&[
            b"sovereign",
            &p.sovereign_id.to_le_bytes(),
            &[p.sovereign_bump],
        ]],
    )?;
    reconcile(c, &p.after_engine)?;
    for role in [8, 2, 1] {
        close(&c[role], &c[0], &ids.coordinator)?;
    }
    reconcile(c, &p.after_final)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    invoke(
        &Instruction {
            program_id: ids.coordinator,
            accounts: vec![AccountMeta::new_readonly(*c[12].key, true)],
            data: p.event.clone(),
        },
        &[c[12].clone(), c[13].clone()],
        &[&[b"__event_authority", &[event.bump]]],
    )?;
    reconcile(c, &p.after_final)
}

pub fn process_event(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(program, &ids.coordinator, c)?;
    BusinessSovereignFinalizedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[cfg(test)]
mod tests;
