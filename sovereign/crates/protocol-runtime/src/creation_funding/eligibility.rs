//! V3 creation stages and executor with separately gated fixture and production dispatch.

use super::*;
use crate::{
    account_snapshot::DataReadLock,
    approval::Expected,
    creation::eligibility::{prepare_eligibility_creation, PreparedEligibilityCreation},
};
use sovereign_protocol_abi::accounts::{EngineOwnershipV1, SovereignOwnershipV1, SovereignV3};

macro_rules! trace_eligibility_phase {
    ($phase:expr) => {
        #[cfg(feature = "creation-heap-trace")]
        {
            solana_program::log::sol_log_64(0x56335048, $phase, 0, 0, 0);
            solana_program::log::sol_log_compute_units();
        }
    };
}

#[cfg(test)]
pub(crate) mod tests;

mod allocation;
pub use allocation::AllocatedEligibilityCreation;
mod engine;
pub use engine::{InvokedEligibilityEngineCreation, PreparedEligibilityEngineCreation};
mod commit;
pub use commit::{CommittedEligibilityCreation, OwnedEligibilityCreation};
mod event;
#[cfg(feature = "production-creation")]
pub use event::process_production_event_cpi;
pub use event::{process_event_cpi, CompletedEligibilityCreation};
mod execution;
pub use execution::execute_eligibility_creation_checked;
#[cfg(feature = "production-creation")]
pub use execution::execute_production_eligibility_creation_checked;

const TARGET_ROLES: [usize; 8] = [3, 4, 5, 6, 7, 8, 16, 17];

struct EligibilityDataLocks<'a> {
    mint: DataReadLock<'a>,
    verifier: Option<DataReadLock<'a>>,
}

impl<'a> EligibilityDataLocks<'a> {
    fn from_accounts(accounts: &'a [AccountInfo<'_>]) -> Result<Self, RuntimeError> {
        Self::new(
            accounts.get(9).ok_or(RuntimeError::AccountRelationship)?,
            accounts.get(25),
        )
    }

    fn new(
        mint: &'a AccountInfo<'_>,
        verifier: Option<&'a AccountInfo<'_>>,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            mint: DataReadLock::new(mint)?,
            verifier: verifier.map(DataReadLock::new).transpose()?,
        })
    }

    fn verify(
        &self,
        expected: &[Expected],
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        if ![19, 26].contains(&accounts.len())
            || accounts[9].is_writable
            || accounts[9].is_signer
            || self.verifier.is_some() != (accounts.len() == 26)
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if let Some(verifier) = &self.verifier {
            if accounts[25].is_writable || accounts[25].is_signer {
                return Err(RuntimeError::AccountRelationship);
            }
            Expected::verify_with_locked_data(
                expected,
                accounts,
                &[(9, &self.mint), (25, verifier)],
            )
        } else {
            Expected::verify_with_locked_data(expected, accounts, &[(9, &self.mint)])
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "A V3 funding quote does not transfer funds or authorize a later stale-plan commit"]
pub struct EligibilityCreationFundingPlan {
    creation: alloc::boxed::Box<PreparedEligibilityCreation>,
    budget: FundingBudget,
}

impl EligibilityCreationFundingPlan {
    pub fn creation(&self) -> &PreparedEligibilityCreation {
        &self.creation
    }
    pub fn accounts(&self) -> &[CreationAccountFunding] {
        &self.budget.targets
    }
    pub fn account_roles(&self) -> &[usize; 8] {
        &TARGET_ROLES
    }
    pub fn creator_balance_before(&self) -> u64 {
        self.budget.creator_balance_before
    }
    pub fn treasury_balance_before(&self) -> u64 {
        self.budget.treasury_balance_before
    }
    pub fn creator_balance_after(&self) -> u64 {
        self.budget.creator_balance_after
    }
    pub fn treasury_balance_after(&self) -> u64 {
        self.budget.treasury_balance_after
    }
    pub fn total_rent_top_up(&self) -> u64 {
        self.budget.total_rent_top_up
    }
    pub fn required_creator_balance(&self) -> u64 {
        self.budget.required_creator_balance
    }
    pub fn transfer_instructions(&self) -> Vec<Instruction> {
        funding_transfer_instructions(
            self.creation.creator(),
            &Pubkey::new_from_array(self.creation.token().protocol().treasury),
            self.creation.token().protocol().creation_fee_lamports,
            &self.budget.targets,
        )
    }
}

struct FundingContext {
    plan: EligibilityCreationFundingPlan,
    expected: Vec<Expected>,
    verifier_program_digest: Option<CreationDataDigest>,
    ids: ProgramIds,
    rent: Rent,
}

impl FundingContext {
    fn verify_locked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        locked: Option<&EligibilityDataLocks<'_>>,
    ) -> Result<(), RuntimeError> {
        if executing_program != &self.ids.coordinator
            || ids.coordinator != self.ids.coordinator
            || ids.engine != self.ids.engine
        {
            return Err(RuntimeError::WrongProgram);
        }
        verify_funding_accounts_locked(
            &self.expected,
            self.verifier_program_digest.as_ref(),
            accounts,
            locked,
        )
    }

    fn verify(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.verify_locked(executing_program, ids, accounts, None)
    }
}

fn verify_funding_accounts(
    expected: &[Expected],
    verifier_program_digest: Option<&CreationDataDigest>,
    accounts: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    verify_funding_accounts_locked(expected, verifier_program_digest, accounts, None)
}

fn verify_funding_accounts_locked(
    expected: &[Expected],
    verifier_program_digest: Option<&CreationDataDigest>,
    accounts: &[AccountInfo<'_>],
    locked: Option<&EligibilityDataLocks<'_>>,
) -> Result<(), RuntimeError> {
    if let Some(locked) = locked {
        locked.verify(expected, accounts)?;
    } else {
        Expected::verify(expected, accounts)?;
    }
    // The executable verifier Program record also binds its immutable ProgramData address.
    if let Some(digest) = verifier_program_digest {
        if !digest.matches(
            &accounts[24]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?,
        ) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(())
}

pub fn prepare_eligibility_creation_funding(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<EligibilityCreationFundingPlan, RuntimeError> {
    Ok(prepare_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
    )?
    .plan)
}

/// Read-only production funding quote. It does not transfer funds or enable creation.
#[cfg(feature = "production-registry")]
pub fn prepare_production_eligibility_creation_funding(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<EligibilityCreationFundingPlan, RuntimeError> {
    Ok(prepare_production_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
    )?
    .plan)
}

#[inline(never)]
fn prepare_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
) -> Result<FundingContext, RuntimeError> {
    prepare_with_creation(
        executing_program,
        ids,
        accounts,
        data,
        read_rent,
        prepare_eligibility_creation,
    )
}

#[cfg(feature = "production-registry")]
#[inline(never)]
fn prepare_production_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
) -> Result<FundingContext, RuntimeError> {
    prepare_with_creation(
        executing_program,
        ids,
        accounts,
        data,
        read_rent,
        crate::creation::eligibility::prepare_production_eligibility_creation,
    )
}

#[inline(never)]
fn prepare_with_creation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    prepare: impl FnOnce(
        &Pubkey,
        &ProgramIds,
        &[AccountInfo<'_>],
        &[u8],
    ) -> Result<PreparedEligibilityCreation, RuntimeError>,
) -> Result<FundingContext, RuntimeError> {
    let creation = alloc::boxed::Box::new(prepare(executing_program, ids, accounts, data)?);
    let expected = Expected::read(accounts)?;
    let verifier_program_digest = if accounts.len() == 26 {
        Some(CreationDataDigest::read(&accounts[24])?)
    } else {
        None
    };
    let rent = read_rent()?;
    verify_funding_accounts(&expected, verifier_program_digest.as_ref(), accounts)?;
    let token_program = *accounts[11].key;
    let token_vault_len = creation_token_vault_len(
        &token_program,
        creation.token().mint().transfer_fee_config.is_some(),
    )?;
    let lengths = [
        SovereignV3::LEN,
        SovereignName::LEN,
        EnginePoolV2::LEN,
        BinArray::LEN,
        GorVault::LEN,
        token_vault_len,
        SovereignOwnershipV1::LEN,
        EngineOwnershipV1::LEN,
    ];
    let owners = [
        ids.coordinator,
        ids.coordinator,
        ids.engine,
        ids.engine,
        ids.engine,
        token_program,
        ids.coordinator,
        ids.engine,
    ];
    let budget = quote_creation_funding(
        accounts,
        &rent,
        creation.token().protocol().creation_fee_lamports,
        TARGET_ROLES
            .into_iter()
            .zip(owners)
            .zip(lengths)
            .map(|((role, owner), length)| (role, owner, length)),
    )?;
    Ok(FundingContext {
        plan: EligibilityCreationFundingPlan { creation, budget },
        expected,
        verifier_program_digest,
        ids: *ids,
        rent,
    })
}

#[must_use = "Funding must remain inside atomic V3 creation; allocation, Engine settlement, writes and events are still required"]
pub struct FundedEligibilityCreation {
    context: FundingContext,
}

impl FundedEligibilityCreation {
    pub fn plan(&self) -> &EligibilityCreationFundingPlan {
        &self.context.plan
    }
    pub fn rent(&self) -> &Rent {
        &self.context.rent
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.context.verify(executing_program, ids, accounts)
    }
}

pub fn fund_eligibility_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<FundedEligibilityCreation, RuntimeError> {
    fund_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

#[inline(never)]
fn fund_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<FundedEligibilityCreation, RuntimeError> {
    let context = prepare_with(executing_program, ids, accounts, data, read_rent)?;
    let mint = accounts[9].clone();
    let verifier = accounts.get(25).cloned();
    let locked = EligibilityDataLocks::new(&mint, verifier.as_ref())?;
    fund_prepared_with(executing_program, ids, accounts, context, invoke, &locked)
}

#[inline(never)]
fn fund_prepared_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    mut context: FundingContext,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
    locked: &EligibilityDataLocks<'_>,
) -> Result<FundedEligibilityCreation, RuntimeError> {
    context.verify_locked(executing_program, ids, accounts, Some(locked))?;
    let fee = context
        .plan
        .creation
        .token()
        .protocol()
        .creation_fee_lamports;
    let mut instruction = None;
    for (destination, amount) in core::iter::once((2, fee))
        .chain(
            TARGET_ROLES
                .into_iter()
                .zip(context.plan.budget.targets.iter().map(|t| t.top_up)),
        )
        .filter(|(_, amount)| *amount != 0)
    {
        if accounts[0].key != accounts[destination].key {
            for (account, expected) in accounts.iter().zip(&mut context.expected) {
                if account.key == accounts[0].key {
                    expected.state.lamports = expected
                        .state
                        .lamports
                        .checked_sub(amount)
                        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
                } else if account.key == accounts[destination].key {
                    expected.state.lamports = expected.state.lamports.checked_add(amount).ok_or(
                        RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow),
                    )?;
                }
            }
        }
        let transfer = funding_transfer_instruction(
            &mut instruction,
            accounts[0].key,
            accounts[destination].key,
            amount,
        )?;
        invoke(
            transfer,
            &[
                accounts[0].clone(),
                accounts[destination].clone(),
                accounts[13].clone(),
            ],
        )
        .map_err(RuntimeError::Program)?;
        context.verify_locked(executing_program, ids, accounts, Some(locked))?;
    }
    context.verify_locked(executing_program, ids, accounts, Some(locked))?;
    if accounts[0].try_lamports().map_err(RuntimeError::Program)?
        != context.plan.creator_balance_after()
        || accounts[2].try_lamports().map_err(RuntimeError::Program)?
            != context.plan.treasury_balance_after()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for (role, target) in TARGET_ROLES.into_iter().zip(context.plan.accounts()) {
        if accounts[role]
            .try_lamports()
            .map_err(RuntimeError::Program)?
            != target.balance_after
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(FundedEligibilityCreation { context })
}
