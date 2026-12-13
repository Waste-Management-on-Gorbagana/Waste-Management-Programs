use sovereign_protocol_abi::accounts::{EnginePoolV2, GorVault};

use crate::RuntimeError;

pub mod drain;
pub mod finalize;
pub mod pages;
use crate::account_snapshot as snapshot;
pub use crate::closure_accounting::{
    validate_drained_accounting, DrainAccounting, PhysicalVaultBalances,
};

#[cfg(test)]
mod validator_fixture;

/// Plans the supported no-transfer-fee asset drain without mutating state or moving funds.
/// The caller must independently reject transfer-fee mints, even when withheld balance is zero.
pub fn plan_drain(
    pool: &EnginePoolV2,
    vault: &GorVault,
    physical: PhysicalVaultBalances,
) -> Result<DrainAccounting, RuntimeError> {
    crate::closure_accounting::validate_live_accounting(pool, vault)?;
    if physical.withheld_tokens != 0 {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    crate::closure_accounting::plan_drain_accounting(pool, vault, physical)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Reconcile late asset transfers separately from account-close rent and original drain totals"]
pub struct LateAssets {
    pub tokens: u64,
    pub gor: u64,
    pub gor_rent: u64,
}

pub fn plan_late_assets(
    pool: &EnginePoolV2,
    vault: &GorVault,
    pre_close_outstanding_tokens: u64,
    physical: PhysicalVaultBalances,
) -> Result<LateAssets, RuntimeError> {
    validate_drained_accounting(pool, vault, pre_close_outstanding_tokens)?;
    if physical.withheld_tokens != 0 {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    Ok(LateAssets {
        tokens: physical.spendable_tokens,
        gor: physical
            .gor_lamports
            .checked_sub(physical.gor_rent_minimum)
            .ok_or(RuntimeError::GorVaultInsolvent)?,
        gor_rent: physical.gor_rent_minimum,
    })
}

#[cfg(test)]
mod tests;
