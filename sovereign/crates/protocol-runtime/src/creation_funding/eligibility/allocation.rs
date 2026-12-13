use super::*;

#[cfg(test)]
pub(super) mod tests;

#[must_use = "V3 allocation must be followed by Engine initialization, ownership, record writes and events in the same transaction"]
pub struct AllocatedEligibilityCreation {
    pub(super) funded: FundedEligibilityCreation,
}

impl AllocatedEligibilityCreation {
    pub fn funded(&self) -> &FundedEligibilityCreation {
        &self.funded
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.funded
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

impl FundedEligibilityCreation {
    pub fn allocate_coordinator_accounts_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<AllocatedEligibilityCreation, RuntimeError> {
        self.allocate_coordinator_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    #[inline(never)]
    pub(super) fn allocate_coordinator_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<AllocatedEligibilityCreation, RuntimeError> {
        let mint = accounts
            .get(9)
            .ok_or(RuntimeError::AccountRelationship)?
            .clone();
        let verifier = accounts.get(25).cloned();
        let locked = EligibilityDataLocks::new(&mint, verifier.as_ref())?;
        self.allocate_coordinator_locked(executing_program, ids, accounts, invoke, &locked)
    }

    #[inline(never)]
    pub(super) fn allocate_coordinator_locked<'info>(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        mut invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<AllocatedEligibilityCreation, RuntimeError> {
        self.context
            .verify_locked(executing_program, ids, accounts, Some(locked))?;
        let creation = &self.context.plan.creation;
        let sovereign_id = creation.terms().sovereign_id().to_le_bytes();
        let sovereign_bump = [creation.addresses().sovereign.bump];
        let name_bump = [creation.addresses().name.bump];
        let creator = *creation.creator();
        let name_hash = creation.terms().name().normalized_name_hash;
        let sovereign_seeds: &[&[u8]] = &[b"sovereign", &sovereign_id, &sovereign_bump];
        let name_seeds: &[&[u8]] = &[b"sovereign_name", creator.as_ref(), &name_hash, &name_bump];
        const ZEROED: &[u8] = &[0; SovereignV3::LEN];
        for (slot, seeds) in [sovereign_seeds, name_seeds].into_iter().enumerate() {
            let target = TARGET_ROLES[slot];
            let funding = self.context.plan.budget.targets[slot].clone();
            for allocate in [true, false] {
                let instruction = if allocate {
                    self.context.expected[target].state = self.context.expected[target]
                        .state
                        .with_data(&ZEROED[..funding.data_len]);
                    solana_system_interface::instruction::allocate(
                        &funding.address,
                        funding.data_len as u64,
                    )
                } else {
                    self.context.expected[target].state.owner = ids.coordinator;
                    solana_system_interface::instruction::assign(&funding.address, &ids.coordinator)
                };
                let mut infos = [accounts[target].clone(), accounts[13].clone()];
                invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
                accounts[target] = infos[0].clone();
                accounts[13] = infos[1].clone();
                self.context
                    .verify_locked(executing_program, ids, accounts, Some(locked))?;
            }
        }
        Ok(AllocatedEligibilityCreation { funded: self })
    }
}
