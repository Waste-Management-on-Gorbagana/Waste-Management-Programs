use solana_program_error::ProgramError;
use sovereign_protocol_abi::accounts::{EnginePoolV2, EngineState, GorVault, VaultState};

use crate::RuntimeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalVaultBalances {
    pub spendable_tokens: u64,
    pub withheld_tokens: u64,
    pub gor_lamports: u64,
    pub gor_rent_minimum: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Authenticate accounts and reconcile transfers before committing closure"]
pub struct DrainAccounting {
    pub accounted_tokens: u64,
    pub token_surplus: u64,
    pub tokens_returned: u64,
    pub principal_returned: u64,
    pub creator_fees_returned: u64,
    pub gor_surplus: u64,
    pub gor_returned: u64,
    pub gor_rent_retained: u64,
    pub pre_close_outstanding_tokens: u64,
    pub final_creator_fees_accrued: u64,
    pub final_creator_fees_claimed: u64,
}

pub(crate) fn validate_live_accounting(
    pool: &EnginePoolV2,
    vault: &GorVault,
) -> Result<(), RuntimeError> {
    if !matches!(pool.pool_state, EngineState::Trading | EngineState::Paused)
        || vault.vault_state != VaultState::Active
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if pool.initial_spendable_inventory == 0
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
        || pool
            .cumulative_gross_buy_token_debits
            .checked_sub(pool.cumulative_net_sell_token_credits)
            != Some(pool.outstanding_settled_tokens)
        || pool
            .cumulative_creator_fees_accrued
            .checked_sub(pool.cumulative_creator_fees_claimed)
            != Some(pool.unclaimed_creator_fees)
        || vault.accounted_principal_gor != pool.principal_gor_reserve
        || vault.accounted_creator_fees != pool.unclaimed_creator_fees
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    Ok(())
}

/// Validates the post-drain accounting without applying the live inventory equation.
pub fn validate_drained_accounting(
    pool: &EnginePoolV2,
    vault: &GorVault,
    pre_close_outstanding_tokens: u64,
) -> Result<(), RuntimeError> {
    if pool.pool_state != EngineState::Unwound || vault.vault_state != VaultState::Drained {
        return Err(RuntimeError::AccountRelationship);
    }
    if pool.initial_spendable_inventory == 0
        || pre_close_outstanding_tokens > pool.initial_spendable_inventory
        || [
            pool.spendable_token_reserve,
            pool.principal_gor_reserve,
            pool.outstanding_settled_tokens,
            pool.unclaimed_creator_fees,
            vault.accounted_principal_gor,
            vault.accounted_creator_fees,
        ]
        .iter()
        .any(|amount| *amount != 0)
        || pool.cumulative_creator_fees_claimed != pool.cumulative_creator_fees_accrued
        || pool
            .cumulative_gross_buy_token_debits
            .checked_sub(pool.cumulative_net_sell_token_credits)
            != Some(pre_close_outstanding_tokens)
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    Ok(())
}

pub(crate) fn plan_drain_accounting(
    pool: &EnginePoolV2,
    vault: &GorVault,
    physical: PhysicalVaultBalances,
) -> Result<DrainAccounting, RuntimeError> {
    validate_live_accounting(pool, vault)?;
    let token_surplus = physical
        .spendable_tokens
        .checked_sub(pool.spendable_token_reserve)
        .ok_or(RuntimeError::TokenVaultInsolvent)?;
    let accounted_gor = pool
        .principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let gor_returned = physical
        .gor_lamports
        .checked_sub(physical.gor_rent_minimum)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    let gor_surplus = gor_returned
        .checked_sub(accounted_gor)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    Ok(DrainAccounting {
        accounted_tokens: pool.spendable_token_reserve,
        token_surplus,
        tokens_returned: physical.spendable_tokens,
        principal_returned: pool.principal_gor_reserve,
        creator_fees_returned: pool.unclaimed_creator_fees,
        gor_surplus,
        gor_returned,
        gor_rent_retained: physical.gor_rent_minimum,
        pre_close_outstanding_tokens: pool.outstanding_settled_tokens,
        final_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
        final_creator_fees_claimed: pool.cumulative_creator_fees_accrued,
    })
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
#[derive(Debug, PartialEq, Eq)]
#[must_use = "Authenticate owner and accounts, perform transfers and harvest, and reconcile all effects"]
pub struct OwnerDrainPlan {
    pub accounting: DrainAccounting,
    pub transfer: crate::transfer_fee::TokenTransferPlan,
    pub vault_withheld_to_harvest: u64,
    pub recipient_gor_after: u64,
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
/// Plans asset amounts only. The caller must authenticate ownership and destinations,
/// load the active fee from the canonical mint at execution, and reconcile the harvest.
pub fn plan_owner_drain(
    pool: &EnginePoolV2,
    vault: &GorVault,
    gor_lamports: u64,
    gor_rent_minimum: u64,
    recipient_lamports: u64,
    active_fee: &crate::transfer_fee::ActiveTransferFee,
    token_accounts: [crate::transfer_fee::TokenAccountSnapshot; 2],
) -> Result<OwnerDrainPlan, RuntimeError> {
    let [source, destination] = token_accounts;
    if source.address.to_bytes() != pool.token_vault {
        return Err(RuntimeError::AccountRelationship);
    }
    let accounting = plan_drain_accounting(
        pool,
        vault,
        PhysicalVaultBalances {
            spendable_tokens: source.balances.spendable_tokens,
            withheld_tokens: source.balances.withheld_tokens,
            gor_lamports,
            gor_rent_minimum,
        },
    )?;
    let transfer = active_fee.plan_transfer(accounting.tokens_returned, source, destination)?;
    let recipient_gor_after = recipient_lamports
        .checked_add(accounting.gor_returned)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    Ok(OwnerDrainPlan {
        accounting,
        transfer,
        vault_withheld_to_harvest: source.balances.withheld_tokens,
        recipient_gor_after,
    })
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerLateAssetsInputs {
    pub pre_close_outstanding_tokens: u64,
    pub physical: PhysicalVaultBalances,
    pub gor_recipient_lamports: u64,
    pub mint_withheld_amount: Option<u64>,
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
#[derive(Debug, PartialEq, Eq)]
#[must_use = "Authenticate destinations, execute transfers and harvest, and reconcile before closing accounts"]
pub struct OwnerLateAssetsPlan {
    pub transfer: crate::transfer_fee::TokenTransferPlan,
    pub vault_withheld_to_harvest: u64,
    pub mint_withheld_after: Option<u64>,
    pub late_gor: u64,
    pub gor_rent_retained: u64,
    pub gor_recipient_after: u64,
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
/// Plans late assets only; the caller must authenticate all accounts and rent
/// recipients, load the current mint and epoch, and reconcile every effect.
pub fn plan_owner_late_assets(
    pool: &EnginePoolV2,
    vault: &GorVault,
    inputs: OwnerLateAssetsInputs,
    active_fee: &crate::transfer_fee::ActiveTransferFee,
    token_accounts: [crate::transfer_fee::TokenAccountSnapshot; 2],
) -> Result<OwnerLateAssetsPlan, RuntimeError> {
    validate_drained_accounting(pool, vault, inputs.pre_close_outstanding_tokens)?;
    let [source, destination] = token_accounts;
    if pool.open_bin_array_count != 0
        || pool.open_vault_count != 2
        || source.address.to_bytes() != pool.token_vault
        || source.balances.spendable_tokens != inputs.physical.spendable_tokens
        || source.balances.withheld_tokens != inputs.physical.withheld_tokens
        || inputs.mint_withheld_amount.is_some() != active_fee.has_transfer_fee_config()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if inputs.mint_withheld_amount.is_none()
        && (source.balances.withheld_tokens != 0 || destination.balances.withheld_tokens != 0)
    {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    let mint_withheld_after = inputs
        .mint_withheld_amount
        .map(|amount| {
            amount
                .checked_add(source.balances.withheld_tokens)
                .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))
        })
        .transpose()?;
    let late_gor = inputs
        .physical
        .gor_lamports
        .checked_sub(inputs.physical.gor_rent_minimum)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    let gor_recipient_after = inputs
        .gor_recipient_lamports
        .checked_add(late_gor)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let transfer =
        active_fee.plan_transfer(source.balances.spendable_tokens, source, destination)?;
    Ok(OwnerLateAssetsPlan {
        transfer,
        vault_withheld_to_harvest: source.balances.withheld_tokens,
        mint_withheld_after,
        late_gor,
        gor_rent_retained: inputs.physical.gor_rent_minimum,
        gor_recipient_after,
    })
}
