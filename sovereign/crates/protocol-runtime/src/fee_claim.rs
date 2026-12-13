use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_system_interface::program as system_program;
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::accounts::{EnginePoolV2, EngineState, GorVault, VaultState};
use sovereign_protocol_abi::events::{OwnerFeesClaimedV1, SovereignEventHeader};
use sovereign_protocol_abi::instructions::{
    CoordinatorOwnerFeeClaimInstruction, EngineOwnerFeeClaimInstruction,
};
use sovereign_protocol_abi::pda::CoordinatorPda;
use sovereign_protocol_abi::return_data::{
    decode_engine_return, ClaimCreatorFees, EngineStateSnapshot, ReturnError, RuntimeReturn,
};
use sovereign_protocol_abi::AccountLayout;

use crate::{dispatch::ProgramIds, RuntimeError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Authenticate the owner and accounts and reconcile the transfer before committing a claim"]
pub struct FeeClaimPlan {
    pub amount: u64,
    pub vault_lamports_after: u64,
    pub recipient_lamports_after: u64,
    pub cumulative_claimed_after: u64,
}

pub fn plan_fee_claim(
    pool: &EnginePoolV2,
    vault: &GorVault,
    vault_lamports: u64,
    rent_minimum: u64,
    recipient_lamports: u64,
) -> Result<FeeClaimPlan, RuntimeError> {
    if !matches!(pool.pool_state, EngineState::Trading | EngineState::Paused)
        || vault.vault_state != VaultState::Active
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if vault.sovereign != pool.sovereign
        || vault.accounted_principal_gor != pool.principal_gor_reserve
        || vault.accounted_creator_fees != pool.unclaimed_creator_fees
        || pool
            .cumulative_creator_fees_accrued
            .checked_sub(pool.cumulative_creator_fees_claimed)
            != Some(pool.unclaimed_creator_fees)
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    let required = rent_minimum
        .checked_add(pool.principal_gor_reserve)
        .and_then(|amount| amount.checked_add(pool.unclaimed_creator_fees))
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    if vault_lamports < required {
        return Err(RuntimeError::GorVaultInsolvent);
    }
    let amount = pool.unclaimed_creator_fees;
    Ok(FeeClaimPlan {
        amount,
        vault_lamports_after: vault_lamports - amount,
        recipient_lamports_after: recipient_lamports
            .checked_add(amount)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?,
        cumulative_claimed_after: pool.cumulative_creator_fees_accrued,
    })
}

#[inline(never)]
fn load_claim_vaults(
    ids: &ProgramIds,
    accounts: [&AccountInfo<'_>; 5],
    rent: &Rent,
) -> Result<Box<crate::fee_policy::LoadedFeePolicyVaults>, RuntimeError> {
    Ok(Box::new(
        crate::fee_policy::load_fee_policy_vaults_with_rent(
            accounts[0],
            accounts[1],
            accounts[2],
            accounts[3],
            accounts[4],
            ids,
            || Ok(rent.clone()),
        )?,
    ))
}

#[inline(never)]
fn authenticate_owner(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    actor: &AccountInfo<'_>,
    accounts: [AccountInfo<'_>; 4],
) -> Result<u64, RuntimeError> {
    let ownership = Box::new(crate::ownership::load_ownership_accounts(
        executing_program,
        ids,
        &accounts,
    )?);
    ownership.authenticate_current_owner(actor, executing_program, ids, &accounts)?;
    Ok(ownership.coordinator().authority.ownership_revision)
}

pub fn execute_engine_owner_fee_claim(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<ClaimCreatorFees, RuntimeError> {
    execute_engine_owner_fee_claim_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        solana_cpi::set_return_data,
    )
}

#[inline(never)]
pub(crate) fn execute_engine_owner_fee_claim_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    publish: impl FnOnce(&[u8]),
) -> Result<ClaimCreatorFees, RuntimeError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = EngineOwnerFeeClaimInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    if accounts[4].owner != &system_program::ID || !accounts[4].data_is_empty() {
        return Err(RuntimeError::AccountRelationship);
    }
    let rent = read_rent()?;
    let mut vaults = load_claim_vaults(
        ids,
        [
            &accounts[0],
            &accounts[1],
            &accounts[2],
            &accounts[3],
            &accounts[5],
        ],
        &rent,
    )?;
    authenticate_owner(
        executing_program,
        ids,
        &accounts[4],
        [
            accounts[0].clone(),
            accounts[1].clone(),
            accounts[6].clone(),
            accounts[7].clone(),
        ],
    )?;
    let vault_before = accounts[2].try_lamports().map_err(RuntimeError::Program)?;
    let recipient_before = accounts[4].try_lamports().map_err(RuntimeError::Program)?;
    let plan = plan_fee_claim(
        &vaults.accounts.pool,
        &vaults.gor_vault,
        vault_before,
        rent.minimum_balance(GorVault::LEN),
        recipient_before,
    )?;
    let before_pool =
        sovereign_protocol_abi::encode_account(&vaults.accounts.pool).map_err(RuntimeError::Abi)?;
    let before_vault =
        sovereign_protocol_abi::encode_account(&vaults.gor_vault).map_err(RuntimeError::Abi)?;
    let pool = &mut vaults.accounts.pool;
    pool.unclaimed_creator_fees = 0;
    pool.cumulative_creator_fees_claimed = plan.cumulative_claimed_after;
    vaults.gor_vault.accounted_creator_fees = 0;
    let after_pool = sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?;
    let after_vault =
        sovereign_protocol_abi::encode_account(&vaults.gor_vault).map_err(RuntimeError::Abi)?;
    let returned = claim_return(pool, vaults.token_balances, plan);
    let return_bytes = sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[0].key.to_bytes(),
        &accounts[1].key.to_bytes(),
        &returned,
    )
    .map_err(RuntimeError::Return)?;
    let mut pool_data = accounts[1]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    let mut vault_data = accounts[2]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    let mut vault_lamports = accounts[2]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    let mut recipient_lamports = accounts[4]
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    if &**pool_data != before_pool.as_slice()
        || &**vault_data != before_vault.as_slice()
        || pool_data.len() != after_pool.len()
        || vault_data.len() != after_vault.len()
        || **vault_lamports != vault_before
        || **recipient_lamports != recipient_before
    {
        return Err(RuntimeError::AccountRelationship);
    }
    pool_data.copy_from_slice(&after_pool);
    vault_data.copy_from_slice(&after_vault);
    **vault_lamports = plan.vault_lamports_after;
    **recipient_lamports = plan.recipient_lamports_after;
    publish(&return_bytes);
    Ok(returned)
}

fn claim_return(
    pool: &EnginePoolV2,
    token_balances: crate::token_vault::TokenVaultBalances,
    plan: FeeClaimPlan,
) -> ClaimCreatorFees {
    ClaimCreatorFees {
        amount_claimed: plan.amount,
        unclaimed_before: plan.amount,
        unclaimed_after: 0,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: 0,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: plan.vault_lamports_after,
            actual_spendable_token_vault_balance: token_balances.spendable_tokens,
            token_vault_withheld_amount: token_balances.withheld_tokens,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    }
}

pub fn execute_coordinator_owner_fee_claim(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<OwnerFeesClaimedV1, RuntimeError> {
    execute_coordinator_owner_fee_claim_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
pub(crate) fn execute_coordinator_owner_fee_claim_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_sysvars: impl FnOnce() -> Result<(Rent, solana_sysvar::clock::Clock), RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerFeesClaimedV1, RuntimeError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction =
        CoordinatorOwnerFeeClaimInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    if accounts[0].owner != &system_program::ID
        || !accounts[0].data_is_empty()
        || accounts[5].key != &ids.engine
        || accounts[7].key != &ids.coordinator
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[6].key.to_bytes() != event_authority.address {
        return Err(RuntimeError::AccountRelationship);
    }
    let (rent, clock) = read_sysvars()?;
    let mut vaults = load_claim_vaults(
        ids,
        [
            &accounts[1],
            &accounts[2],
            &accounts[3],
            &accounts[4],
            &accounts[8],
        ],
        &rent,
    )?;
    let ownership_revision = authenticate_owner(
        executing_program,
        ids,
        &accounts[0],
        [
            accounts[1].clone(),
            accounts[2].clone(),
            accounts[9].clone(),
            accounts[10].clone(),
        ],
    )?;
    let plan = plan_fee_claim(
        &vaults.accounts.pool,
        &vaults.gor_vault,
        accounts[3].try_lamports().map_err(RuntimeError::Program)?,
        rent.minimum_balance(GorVault::LEN),
        accounts[0].try_lamports().map_err(RuntimeError::Program)?,
    )?;
    let mut expected = accounts
        .iter()
        .map(crate::account_snapshot::Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    let sovereign = &mut vaults.accounts.sovereign;
    sovereign.event_sequence =
        sovereign
            .event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
            ))?;
    let sovereign_after = sovereign.encode().map_err(RuntimeError::Abi)?;
    let pool = &mut vaults.accounts.pool;
    pool.unclaimed_creator_fees = 0;
    pool.cumulative_creator_fees_claimed = plan.cumulative_claimed_after;
    vaults.gor_vault.accounted_creator_fees = 0;
    expected[0].lamports = plan.recipient_lamports_after;
    expected[2] = expected[2]
        .with_data(&sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?);
    expected[3] = expected[3].with_data(
        &sovereign_protocol_abi::encode_account(&vaults.gor_vault).map_err(RuntimeError::Abi)?,
    );
    expected[3].lamports = plan.vault_lamports_after;
    let expected_return = claim_return(pool, vaults.token_balances, plan);
    let event = OwnerFeesClaimedV1 {
        header: SovereignEventHeader {
            event_version: OwnerFeesClaimedV1::VERSION,
            sovereign_id: sovereign.sovereign_id,
            sovereign: accounts[1].key.to_bytes(),
            engine_pool: accounts[2].key.to_bytes(),
            sequence: sovereign.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        current_owner: accounts[0].key.to_bytes(),
        ownership_revision,
        amount_claimed: plan.amount,
        unclaimed_before: plan.amount,
        unclaimed_after: 0,
        cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
        principal_gor_reserve: pool.principal_gor_reserve,
        actual_gor_vault_balance: plan.vault_lamports_after,
    };
    let event_data = event.encode_cpi().map_err(RuntimeError::Abi)?;
    let engine_instruction = EngineOwnerFeeClaimInstruction::ClaimOwnerFeesV1 {};
    let engine_indices = [1, 2, 3, 4, 0, 8, 9, 10];
    let engine_schema = engine_instruction.account_schema();
    let engine_metas = engine_indices
        .iter()
        .zip(engine_schema.declared)
        .map(|(index, spec)| solana_instruction::AccountMeta {
            pubkey: *accounts[*index].key,
            is_signer: spec.privileges.signer,
            is_writable: spec.privileges.writable,
        })
        .collect();
    let cpi = solana_instruction::Instruction {
        program_id: ids.engine,
        accounts: engine_metas,
        data: engine_instruction.encode().map_err(RuntimeError::Abi)?,
    };
    let inner: Vec<_> = engine_indices
        .iter()
        .map(|index| accounts[*index].clone())
        .chain(core::iter::once(accounts[5].clone()))
        .collect();
    let sovereign_id = sovereign.sovereign_id.to_le_bytes();
    let bump = [sovereign.bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    let returned =
        crate::cpi::invoke_owner_fee_claim_with(backend, &cpi, &inner, &[&seeds], &ids.engine)?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let actual = decode_engine_return::<ClaimCreatorFees>(
        view,
        &ids.engine.to_bytes(),
        &accounts[1].key.to_bytes(),
        &accounts[2].key.to_bytes(),
    )
    .map_err(RuntimeError::Return)?;
    if actual != expected_return {
        return Err(RuntimeError::Return(ReturnError::SnapshotMismatch));
    }
    for (account, snapshot) in accounts.iter().zip(&expected) {
        if !snapshot.matches(account)? {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    {
        let mut data = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if data.len() != sovereign_after.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        data.copy_from_slice(&sovereign_after);
    }
    expected[1] = expected[1].with_data(&sovereign_after);
    let event_instruction = solana_instruction::Instruction {
        program_id: ids.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[6].key,
            true
        )],
        data: event_data,
    };
    backend
        .invoke_signed(
            &event_instruction,
            &[accounts[6].clone(), accounts[7].clone()],
            &[&[b"__event_authority", &[event_authority.bump]]],
        )
        .map_err(RuntimeError::Program)?;
    for (account, snapshot) in accounts.iter().zip(&expected) {
        if !snapshot.matches(account)? {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(event)
}

pub fn process_owner_fee_claim_event_cpi(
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
    OwnerFeesClaimedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}
