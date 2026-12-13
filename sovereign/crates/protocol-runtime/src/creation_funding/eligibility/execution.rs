use super::*;
use solana_sysvar::clock::Clock;

#[cfg(test)]
mod tests;

pub fn execute_eligibility_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<CompletedEligibilityCreation, RuntimeError> {
    execute_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        (
            crate::sysvars::read_rent,
            || crate::sysvars::read_clock().map(|clock| clock.epoch),
            crate::sysvars::read_clock,
        ),
        (
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds, engine| {
                crate::cpi::invoke_fee_policy_initialization_with(
                    &mut crate::cpi::SolanaCpi,
                    instruction,
                    infos,
                    seeds,
                    engine,
                )
            },
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
            },
        ),
    )
}

#[cfg(feature = "production-creation")]
pub fn execute_production_eligibility_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<CompletedEligibilityCreation, RuntimeError> {
    if ![19, 26].contains(&accounts.len()) {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    execute_with_mode(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        true,
        (
            crate::sysvars::read_rent,
            || crate::sysvars::read_clock().map(|clock| clock.epoch),
            crate::sysvars::read_clock,
        ),
        (
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds, engine| {
                crate::cpi::invoke_fee_policy_initialization_with(
                    &mut crate::cpi::SolanaCpi,
                    instruction,
                    infos,
                    seeds,
                    engine,
                )
            },
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
            },
        ),
    )
}

#[inline(never)]
fn execute_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    sysvars: (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<u64, RuntimeError>,
        impl FnOnce() -> Result<Clock, RuntimeError>,
    ),
    cpis: (
        impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
) -> Result<CompletedEligibilityCreation, RuntimeError> {
    execute_with_mode(executing_program, ids, accounts, data, false, sysvars, cpis)
}

#[inline(never)]
fn execute_with_mode<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    production: bool,
    (read_rent, read_epoch, read_clock): (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<u64, RuntimeError>,
        impl FnOnce() -> Result<Clock, RuntimeError>,
    ),
    (invoke_transfer, mut invoke_system, invoke_engine, invoke_ownership, invoke_event): (
        impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
) -> Result<CompletedEligibilityCreation, RuntimeError> {
    let context = if production {
        #[cfg(feature = "production-creation")]
        {
            prepare_production_with(executing_program, ids, accounts, data, read_rent)?
        }
        #[cfg(not(feature = "production-creation"))]
        {
            return Err(RuntimeError::WrongProgram);
        }
    } else {
        prepare_with(executing_program, ids, accounts, data, read_rent)?
    };
    let mint = accounts
        .get(9)
        .ok_or(RuntimeError::AccountRelationship)?
        .clone();
    let verifier = accounts.get(25).cloned();
    // One uninterrupted borrow protects digest reuse across the atomic executor.
    // Returned receipts retain no lock and rehash on later public verification.
    let locked = EligibilityDataLocks::new(&mint, verifier.as_ref())?;
    let funded = fund_prepared_with(
        executing_program,
        ids,
        accounts,
        context,
        invoke_transfer,
        &locked,
    )?;
    let invoked = initialize_with(
        executing_program,
        ids,
        accounts,
        funded,
        read_epoch,
        (&mut invoke_system, invoke_engine),
        &locked,
    )?;
    finish_with(
        executing_program,
        ids,
        accounts,
        invoked,
        read_clock,
        (invoke_system, invoke_ownership, invoke_event),
        &locked,
    )
}

// Separate frames avoid retaining every large intermediate receipt on one SBF stack frame.
#[inline(never)]
fn finish_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    invoked: InvokedEligibilityEngineCreation,
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    (invoke_system, invoke_ownership, invoke_event): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
    locked: &EligibilityDataLocks<'_>,
) -> Result<CompletedEligibilityCreation, RuntimeError> {
    commit_and_own_with(
        executing_program,
        ids,
        accounts,
        invoked,
        read_clock,
        (invoke_system, invoke_ownership),
        locked,
    )?
    .complete_event_locked(executing_program, ids, accounts, invoke_event, locked)
}

#[inline(never)]
fn initialize_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    funded: FundedEligibilityCreation,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    (invoke_system, invoke_engine): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
    ),
    locked: &EligibilityDataLocks<'_>,
) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
    funded
        .allocate_coordinator_locked(executing_program, ids, accounts, invoke_system, locked)?
        .prepare_engine_locked(executing_program, ids, accounts, read_epoch, locked)?
        .invoke_engine_locked(executing_program, ids, accounts, invoke_engine, locked)
}

#[inline(never)]
fn commit_and_own_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    invoked: InvokedEligibilityEngineCreation,
    read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    (invoke_system, invoke_ownership): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
    ),
    locked: &EligibilityDataLocks<'_>,
) -> Result<OwnedEligibilityCreation, RuntimeError> {
    invoked
        .commit_locked(executing_program, ids, accounts, read_clock, locked)?
        .initialize_ownership_locked(
            executing_program,
            ids,
            accounts,
            invoke_system,
            invoke_ownership,
            locked,
        )
}
