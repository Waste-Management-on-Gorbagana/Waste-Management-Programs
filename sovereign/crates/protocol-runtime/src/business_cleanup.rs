use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use sovereign_protocol_abi::{
    accounts::{EnginePoolV2, EngineState, Lifecycle, SovereignName},
    business_cleanup as abi, decode_bin_array_view, encode_account,
    pda::{associated_token_address, CoordinatorPda, EnginePda},
    AccountLayout, AccountView,
};

use crate::{
    account_close::{close_owned, closed},
    dispatch::ProgramIds,
    sovereign_account::{load as load_financial_sovereign, FinancialSovereign},
    RuntimeError,
};
#[cfg(test)]
use sovereign_protocol_abi::accounts::{EngineOwnershipV1, SovereignOwnershipV1, SovereignV2};

struct Checked {
    sovereign_id: u64,
    sovereign_bump: u8,
    pool_bump: u8,
    decimals: u8,
    tokens: u64,
    destination_tokens: u64,
    authority_lamports: u64,
    recovered_lamports: u64,
    destination_lamports: u64,
}

fn invalid() -> RuntimeError {
    RuntimeError::AccountRelationship
}

#[inline(never)]
fn load<T: AccountLayout>(account: &AccountInfo<'_>, owner: &Pubkey) -> Result<T, RuntimeError> {
    crate::decode_runtime_account(account, account.key, owner)
}

fn store<T: AccountLayout>(account: &AccountInfo<'_>, value: &T) -> Result<(), RuntimeError> {
    account
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&encode_account(value).map_err(RuntimeError::Abi)?);
    Ok(())
}

fn token_balance(
    c: &[AccountInfo<'_>],
    role: usize,
    authority: &Pubkey,
) -> Result<u64, RuntimeError> {
    if c[role].owner != c[11].key || c[role].executable {
        return Err(invalid());
    }
    let balances = crate::token_vault::decode_vault(
        &c[role].try_borrow_data().map_err(RuntimeError::Program)?,
        c[11].key,
        c[7].key,
        authority,
        false,
    )?;
    if balances.withheld_tokens != 0 {
        return Err(invalid());
    }
    Ok(balances.spendable_tokens)
}

#[inline(never)]
fn validate_unused(
    floor: &FinancialSovereign,
    pool: &EnginePoolV2,
    engine: bool,
) -> Result<(), RuntimeError> {
    // Closed/Trading exists only inside this atomic, signed cleanup CPI.
    if floor.lifecycle
        != if engine {
            Lifecycle::Closed
        } else {
            Lifecycle::Open
        }
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.closed_at != 0
        || floor.creator_token_recipient != [0; 32]
        || floor.highest_allocated_page_at_close != 0
        || floor.remaining_bin_arrays != 0
        || floor.remaining_vaults != 0
        || pool.pool_state != EngineState::Trading
        || pool.initial_spendable_inventory == 0
        || pool.spendable_token_reserve != pool.initial_spendable_inventory
        || pool.active_bin != 0
        || pool.highest_allocated_page != 0
        || pool.open_bin_array_count != 1
        || pool.open_vault_count != 2
        || floor.fee_policy.revision != 0
        || [
            floor.event_sequence,
            floor.cumulative_cleanup_rent,
            floor.gross_tokens_returned,
            floor.closure_token_transfer_fee,
            floor.net_tokens_returned,
            floor.vault_withheld_harvested_to_mint,
            floor.total_principal_gor_returned,
            floor.total_creator_fees_returned,
            floor.total_surplus_gor_returned,
            floor.pre_close_outstanding_settled_tokens,
            floor.final_creator_fees_accrued,
            floor.final_creator_fees_claimed,
            pool.principal_gor_reserve,
            pool.outstanding_settled_tokens,
            pool.unclaimed_creator_fees,
            pool.cumulative_creator_fees_accrued,
            pool.cumulative_creator_fees_claimed,
            pool.cumulative_gross_buy_token_debits,
            pool.cumulative_net_sell_token_credits,
        ]
        .iter()
        .any(|value| *value != 0)
    {
        return Err(invalid());
    }
    Ok(())
}

#[inline(never)]
fn check_page(c: &[AccountInfo<'_>], ids: &ProgramIds, capacity: u64) -> Result<(), RuntimeError> {
    let canonical = EnginePda::BinArray {
        sovereign: &c[1].key.to_bytes(),
        page_index: 0,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let data = c[4].try_borrow_data().map_err(RuntimeError::Program)?;
    let address = c[4].key.to_bytes();
    let owner = c[4].owner.to_bytes();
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
        || page.page_index != 0
        || page.initialized_bins != 128
        || page.sovereign != c[1].key.to_bytes()
        || page.engine_pool != c[3].key.to_bytes()
        || page.rent_refund_recipient != c[0].key.to_bytes()
    {
        return Err(invalid());
    }
    for index in 0..128 {
        let bin = page.bin(index).ok_or_else(invalid)?;
        let expected = sovereign_engine_math::bin_capacity(capacity, index as u16)
            .map_err(RuntimeError::Math)?;
        if bin.original_capacity != expected
            || bin.tokens_remaining != expected
            || bin.gor_locked != 0
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[inline(never)]
fn check_ownership(c: &[AccountInfo<'_>], ids: &ProgramIds) -> Result<(), RuntimeError> {
    crate::ownership::validate_unlocked_business_ownership(
        c[0].key, c[1].key, c[3].key, &c[9], &c[10], ids,
    )
}

#[inline(never)]
fn preflight(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    engine: bool,
) -> Result<Checked, RuntimeError> {
    preflight_with_rent(ids, c, engine, crate::sysvars::read_rent)
}

#[inline(never)]
fn preflight_with_rent(
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    engine: bool,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<Checked, RuntimeError> {
    if ids.coordinator != Pubkey::new_from_array([6; 32])
        || ids.engine != Pubkey::new_from_array([5; 32])
    {
        return Err(RuntimeError::WrongProgram);
    }
    if c.len() != abi::ACCOUNT_COUNT {
        return Err(RuntimeError::Program(ProgramError::NotEnoughAccountKeys));
    }
    for (role, account) in c.iter().enumerate() {
        if account.is_writable != abi::writable(role)
            || account.is_signer != (role == 0 || (engine && role == 1))
            || account.executable != matches!(role, 11 | 12)
            || c[..role].iter().any(|previous| previous.key == account.key)
        {
            return Err(invalid());
        }
    }
    if c[0].owner != &system_program::ID
        || !c[0].data_is_empty()
        || c[12].key != &ids.engine
        || c[11].key != c[7].owner
    {
        return Err(invalid());
    }
    let loaded = crate::fee_policy::load_fee_policy_vaults_with_rent(
        &c[1], &c[3], &c[5], &c[6], &c[7], ids, read_rent,
    )?;
    let floor = &loaded.accounts.sovereign;
    let pool = &loaded.accounts.pool;
    validate_unused(floor, pool, engine)?;
    if floor.creator != c[0].key.to_bytes()
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
        || loaded.gor_vault.rent_refund_recipient != floor.creator
        || floor.sovereign_name != c[2].key.to_bytes()
        || associated_token_address(&floor.creator, &floor.token_mint, &floor.token_program)
            .map_err(RuntimeError::Pda)?
            .address
            != c[8].key.to_bytes()
    {
        return Err(invalid());
    }
    let name: SovereignName = load(&c[2], &ids.coordinator)?;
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
    check_ownership(c, ids)?;
    check_page(c, ids, pool.bin_zero_capacity)?;
    if crate::mint::load_mint(&c[7], c[7].key, c[11].key)?
        .transfer_fee_config
        .is_some()
    {
        return Err(invalid());
    }
    let roles = if engine {
        abi::ENGINE_CLOSED_ROLES.as_slice()
    } else {
        abi::CLOSED_ROLES.as_slice()
    };
    let recovered_lamports = roles.iter().try_fold(0u64, |sum, role| {
        sum.checked_add(c[*role].lamports())
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))
    })?;
    let destination_tokens = token_balance(c, 8, c[0].key)?;
    let tokens = token_balance(c, 6, c[3].key)?;
    destination_tokens
        .checked_add(tokens)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    c[0].lamports()
        .checked_add(recovered_lamports)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    Ok(Checked {
        sovereign_id: floor.sovereign_id,
        sovereign_bump: floor.bump,
        pool_bump: pool.bump,
        decimals: pool.token_decimals,
        tokens,
        destination_tokens,
        authority_lamports: c[0].lamports(),
        recovered_lamports,
        destination_lamports: c[8].lamports(),
    })
}

fn reconcile(c: &[AccountInfo<'_>], before: &Checked, roles: &[usize]) -> Result<(), RuntimeError> {
    if roles.iter().any(|role| !closed(&c[*role]))
        || c[0].lamports() != before.authority_lamports + before.recovered_lamports
        || c[8].lamports() != before.destination_lamports
        || token_balance(c, 8, c[0].key)? != before.destination_tokens + before.tokens
    {
        return Err(invalid());
    }
    Ok(())
}

#[inline(never)]
fn mark_floor_closed(c: &[AccountInfo<'_>], ids: &ProgramIds) -> Result<(), RuntimeError> {
    let mut floor = load_financial_sovereign(&c[1], c[1].key, &ids.coordinator)?;
    floor.lifecycle = Lifecycle::Closed;
    let bytes = floor.encode().map_err(RuntimeError::Abi)?;
    c[1].try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&bytes);
    Ok(())
}

#[inline(never)]
fn mark_pool_unwound(c: &[AccountInfo<'_>], ids: &ProgramIds) -> Result<(), RuntimeError> {
    let mut pool: EnginePoolV2 = load(&c[3], &ids.engine)?;
    pool.pool_state = EngineState::Unwound;
    store(&c[3], &pool)
}

pub fn coordinator(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    if program != &ids.coordinator
        || data.len() != abi::PAYLOAD_LEN
        || !data.starts_with(&abi::PREFIX)
    {
        return Err(RuntimeError::Program(ProgramError::InvalidInstructionData));
    }
    let before = preflight(ids, c, false)?;
    mark_floor_closed(c, ids)?;
    let metas = c
        .iter()
        .enumerate()
        .map(|(role, account)| AccountMeta {
            pubkey: *account.key,
            is_writable: abi::writable(role),
            is_signer: role == 0 || role == 1,
        })
        .collect();
    solana_cpi::invoke_signed(
        &Instruction {
            program_id: ids.engine,
            accounts: metas,
            data: abi::ENGINE_PREFIX.to_vec(),
        },
        c,
        &[&[
            b"sovereign",
            &before.sovereign_id.to_le_bytes(),
            &[before.sovereign_bump],
        ]],
    )
    .map_err(RuntimeError::Program)?;
    if abi::ENGINE_CLOSED_ROLES
        .iter()
        .any(|role| !closed(&c[*role]))
    {
        return Err(invalid());
    }
    for role in [9, 2, 1] {
        close_owned(&c[role], &c[0], &ids.coordinator)?;
    }
    reconcile(c, &before, &abi::CLOSED_ROLES)
}

pub fn engine(
    program: &Pubkey,
    ids: &ProgramIds,
    c: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    if program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let before = preflight(ids, c, true)?;
    mark_pool_unwound(c, ids)?;
    let bump = [before.pool_bump];
    let seeds: &[&[u8]] = &[b"engine_pool", c[1].key.as_ref(), &bump];
    let transfer = spl_token_2022::instruction::transfer_checked(
        c[11].key,
        c[6].key,
        c[7].key,
        c[8].key,
        c[3].key,
        &[],
        before.tokens,
        before.decimals,
    )
    .map_err(RuntimeError::Program)?;
    solana_cpi::invoke_signed(
        &transfer,
        &[
            c[6].clone(),
            c[7].clone(),
            c[8].clone(),
            c[3].clone(),
            c[11].clone(),
        ],
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    if token_balance(c, 6, c[3].key)? != 0
        || token_balance(c, 8, c[0].key)? != before.destination_tokens + before.tokens
    {
        return Err(invalid());
    }
    let close =
        spl_token_2022::instruction::close_account(c[11].key, c[6].key, c[0].key, c[3].key, &[])
            .map_err(RuntimeError::Program)?;
    solana_cpi::invoke_signed(
        &close,
        &[c[6].clone(), c[0].clone(), c[3].clone(), c[11].clone()],
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    if !closed(&c[6]) {
        return Err(invalid());
    }
    for role in [4, 5, 10, 3] {
        close_owned(&c[role], &c[0], &ids.engine)?;
    }
    reconcile(c, &before, &abi::ENGINE_CLOSED_ROLES)
}

#[cfg(test)]
pub(crate) fn assert_created_boundary(ids: &ProgramIds, created: &[AccountInfo<'_>]) {
    use alloc::{boxed::Box, vec::Vec};
    use solana_sysvar::rent::Rent;
    let mut c: Vec<_> = [0, 6, 7, 8, 9, 10, 11, 12, 13, 19, 20, 14, 15]
        .iter()
        .map(|role| created[*role].clone())
        .collect();
    for (role, account) in c.iter_mut().enumerate() {
        account.is_signer = role == 0;
        account.is_writable = abi::writable(role);
    }
    c[8].key = Box::leak(Box::new(Pubkey::new_from_array(
        associated_token_address(
            &c[0].key.to_bytes(),
            &c[7].key.to_bytes(),
            &c[11].key.to_bytes(),
        )
        .unwrap()
        .address,
    )));
    let check = |accounts: &[AccountInfo<'_>], engine| {
        preflight_with_rent(ids, accounts, engine, || Ok(Rent::default()))
    };
    if crate::mint::load_mint(&c[7], c[7].key, c[11].key)
        .unwrap()
        .transfer_fee_config
        .is_some()
    {
        assert!(check(&c, false).is_err());
        return;
    }
    check(&c, false).unwrap();
    for role in 0..c.len() {
        let mut changed = c.clone();
        changed[role].is_writable = !changed[role].is_writable;
        assert!(check(&changed, false).is_err(), "writable {role}");
        changed = c.clone();
        changed[role].is_signer = !changed[role].is_signer;
        assert!(check(&changed, false).is_err(), "signer {role}");
        changed = c.clone();
        changed[role].key = created[1].key;
        assert!(check(&changed, false).is_err(), "identity {role}");
    }
    let pool: EnginePoolV2 = load(&c[3], &ids.engine).unwrap();
    for case in 0..11 {
        let mut changed = pool.clone();
        match case {
            0 => changed.cumulative_gross_buy_token_debits = 1,
            1 => changed.cumulative_net_sell_token_credits = 1,
            2 => changed.cumulative_creator_fees_accrued = 1,
            3 => changed.cumulative_creator_fees_claimed = 1,
            4 => changed.principal_gor_reserve = 1,
            5 => changed.outstanding_settled_tokens = 1,
            6 => changed.highest_allocated_page = 1,
            7 => changed.open_bin_array_count = 2,
            8 => changed.open_vault_count = 1,
            9 => changed.pool_state = EngineState::Paused,
            _ => changed.rent_refund_recipient = [99; 32],
        }
        store(&c[3], &changed).unwrap();
        assert!(check(&c, false).is_err(), "pool case {case}");
    }
    store(&c[3], &pool).unwrap();
    let floor: SovereignV2 = load(&c[1], &ids.coordinator).unwrap();
    for case in 0..6 {
        let mut changed = floor.clone();
        match case {
            0 => changed.event_sequence = 1,
            1 => changed.creator_control_renounced = true,
            2 => changed.lifecycle = Lifecycle::Paused,
            3 => changed.lifecycle = Lifecycle::Closed,
            4 => changed.rent_refund_recipient = [99; 32],
            _ => changed.fee_policy.revision = 2,
        }
        store(&c[1], &changed).unwrap();
        assert!(check(&c, false).is_err(), "floor case {case}");
    }
    store(&c[1], &floor).unwrap();
    for offset in [8, 40, 72, 104, 108, 111, 112, 120, 128] {
        c[4].try_borrow_mut_data().unwrap()[offset] ^= 1;
        assert!(check(&c, false).is_err(), "page offset {offset}");
        c[4].try_borrow_mut_data().unwrap()[offset] ^= 1;
    }
    let coordinator: SovereignOwnershipV1 = load(&c[9], &ids.coordinator).unwrap();
    let engine: EngineOwnershipV1 = load(&c[10], &ids.engine).unwrap();
    let mut locked_coordinator = coordinator.clone();
    let mut locked_engine = engine.clone();
    locked_coordinator.authority.permanently_locked = true;
    locked_coordinator.authority.ownership_revision = 1;
    locked_coordinator.sale_nonce = 1;
    locked_engine.authority = locked_coordinator.authority.clone();
    store(&c[9], &locked_coordinator).unwrap();
    store(&c[10], &locked_engine).unwrap();
    assert!(check(&c, false).is_err());
    store(&c[9], &coordinator).unwrap();
    store(&c[10], &engine).unwrap();
    let before = check(&c, false).unwrap();
    **c[5].try_borrow_mut_lamports().unwrap() += 7;
    let token_bytes = c[6].try_borrow_data().unwrap().to_vec();
    c[6].try_borrow_mut_data().unwrap()[64..72]
        .copy_from_slice(&(before.tokens + 11).to_le_bytes());
    let donated = check(&c, false).unwrap();
    assert_eq!(donated.tokens, before.tokens + 11);
    assert_eq!(donated.recovered_lamports, before.recovered_lamports + 7);
    **c[5].try_borrow_mut_lamports().unwrap() -= 7;
    c[6].try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&token_bytes);
    assert!(check(&c, true).is_err());
    mark_floor_closed(&c, ids).unwrap();
    c[1].is_signer = true;
    assert!(check(&c, true).is_ok());
    store(&c[1], &floor).unwrap();

    #[cfg(feature = "creation-eligibility")]
    {
        let original = c[1].clone();
        for admin in [true, false] {
            if !admin && c[11].key != &spl_token_2022::ID {
                continue;
            }
            c[1] = crate::sovereign_account::tests::v3_fixture(&original, admin);
            c[1].is_signer = false;
            let evidence = c[1].try_borrow_data().unwrap()[384..804].to_vec();
            check(&c, false).unwrap();
            mark_floor_closed(&c, ids).unwrap();
            c[1].is_signer = true;
            check(&c, true).unwrap();
            assert_eq!(&c[1].try_borrow_data().unwrap()[384..804], evidence);
            assert_eq!(
                load_financial_sovereign(&c[1], c[1].key, &ids.coordinator)
                    .unwrap()
                    .lifecycle,
                Lifecycle::Closed
            );
        }
    }
}
