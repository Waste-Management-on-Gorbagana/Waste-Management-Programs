use super::*;
use alloc::boxed::Box;
use sovereign_protocol_abi::events::SovereignEligibilityCreatedV1;

impl OwnedEligibilityCreation {
    #[inline(never)]
    pub fn prepare_event_checked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<Box<SovereignEligibilityCreatedV1>, RuntimeError> {
        self.prepare_event_with(executing_program, ids, accounts, None)
    }

    #[inline(never)]
    fn prepare_event_with(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        locked: Option<&EligibilityDataLocks<'_>>,
    ) -> Result<Box<SovereignEligibilityCreatedV1>, RuntimeError> {
        self.committed()
            .invoked()
            .allocated
            .funded
            .context
            .verify_locked(executing_program, ids, accounts, locked)?;
        let committed = self.committed();
        let sovereign = committed.sovereign();
        Ok(Box::new(initial_creation_event!(
            SovereignEligibilityCreatedV1,
            sovereign, committed.invoked().state().pool(), committed.invoked().returned(),
            committed.protocol(), accounts[3].key.to_bytes(), committed.creation_slot();
            eligibility: sovereign.eligibility.clone(),
        )))
    }

    pub fn complete_event_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CompletedEligibilityCreation, RuntimeError> {
        self.complete_event_with(
            executing_program,
            ids,
            accounts,
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
            },
        )
    }

    #[inline(never)]
    pub(super) fn complete_event_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ) -> Result<CompletedEligibilityCreation, RuntimeError> {
        let locked = EligibilityDataLocks::from_accounts(accounts)?;
        self.complete_event_locked(executing_program, ids, accounts, invoke, &locked)
    }

    #[inline(never)]
    pub(super) fn complete_event_locked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<CompletedEligibilityCreation, RuntimeError> {
        trace_eligibility_phase!(8);
        let event = self.prepare_event_with(executing_program, ids, accounts, Some(locked))?;
        emit_creation_event_with(
            executing_program,
            (&accounts[14], &accounts[15]),
            event.encode_cpi().map_err(RuntimeError::Abi)?,
            invoke,
        )?;
        self.committed()
            .invoked()
            .allocated
            .funded
            .context
            .verify_locked(executing_program, ids, accounts, Some(locked))?;
        Ok(CompletedEligibilityCreation { owned: self, event })
    }
}

pub struct CompletedEligibilityCreation {
    owned: OwnedEligibilityCreation,
    event: Box<SovereignEligibilityCreatedV1>,
}

impl CompletedEligibilityCreation {
    pub fn owned(&self) -> &OwnedEligibilityCreation {
        &self.owned
    }
    pub fn event(&self) -> &SovereignEligibilityCreatedV1 {
        &self.event
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.owned
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

pub fn process_event_cpi(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    validate_creation_event_cpi(executing_program, ids, accounts, data)
}

#[cfg(feature = "production-creation")]
pub fn process_production_event_cpi(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::creation_eligibility::validate_production_ids(ids)?;
    validate_creation_event_cpi(executing_program, ids, accounts, data)
}

fn validate_creation_event_cpi(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        &ids.coordinator,
        accounts,
    )?;
    SovereignEligibilityCreatedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}
