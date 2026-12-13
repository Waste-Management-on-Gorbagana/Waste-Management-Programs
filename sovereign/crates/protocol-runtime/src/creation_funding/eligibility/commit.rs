use super::*;
use alloc::boxed::Box;
use solana_instruction::AccountMeta;
use solana_sysvar::clock::Clock;
use sovereign_protocol_abi::{
    accounts::ProtocolState, creation_eligibility::FixedCreationEligibilityV1,
    instructions::EngineOwnershipInitializeInstruction, pda::OwnershipPda,
};

#[cfg(test)]
pub(super) mod tests;

impl InvokedEligibilityEngineCreation {
    pub fn commit_coordinator_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CommittedEligibilityCreation, RuntimeError> {
        self.commit_with(executing_program, ids, accounts, crate::sysvars::read_clock)
    }

    #[inline(never)]
    pub(super) fn commit_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
    ) -> Result<CommittedEligibilityCreation, RuntimeError> {
        let locked = EligibilityDataLocks::from_accounts(accounts)?;
        self.commit_locked(executing_program, ids, accounts, read_clock, &locked)
    }

    #[inline(never)]
    pub(super) fn commit_locked(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_clock: impl FnOnce() -> Result<Clock, RuntimeError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<CommittedEligibilityCreation, RuntimeError> {
        trace_eligibility_phase!(6);
        self.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        let clock = read_clock()?;
        self.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        let creation = self.creation();
        let (protocol, name) = creation_identity_records(creation)?;
        let sovereign = Box::new(initial_sovereign_record!(
            SovereignV3, creation, self.returned(), clock.unix_timestamp;
            eligibility: FixedCreationEligibilityV1::new(creation.token().snapshot().clone())
                .map_err(RuntimeError::Abi)?,
        ));
        let writes = [
            (
                1,
                sovereign_protocol_abi::encode_account(&protocol).map_err(RuntimeError::Abi)?,
            ),
            (
                3,
                sovereign_protocol_abi::encode_account(&*sovereign).map_err(RuntimeError::Abi)?,
            ),
            (
                4,
                sovereign_protocol_abi::encode_account(&name).map_err(RuntimeError::Abi)?,
            ),
        ];
        {
            let mut protocol_bytes = accounts[1]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            let mut sovereign_bytes = accounts[3]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            let mut name_bytes = accounts[4]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            if protocol_bytes.len() != writes[0].1.len()
                || sovereign_bytes.len() != writes[1].1.len()
                || name_bytes.len() != writes[2].1.len()
            {
                return Err(RuntimeError::AccountRelationship);
            }
            protocol_bytes.copy_from_slice(&writes[0].1);
            sovereign_bytes.copy_from_slice(&writes[1].1);
            name_bytes.copy_from_slice(&writes[2].1);
        }
        for (role, bytes) in writes {
            let expected = &mut self.allocated.funded.context.expected[role].state;
            *expected = expected.with_data(&bytes);
        }
        self.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        Ok(CommittedEligibilityCreation {
            invoked: self,
            sovereign,
            protocol,
            name,
            creation_slot: clock.slot,
        })
    }
}

#[must_use = "V3 state writes require paired ownership initialization and the creation event in the same atomic transaction"]
pub struct CommittedEligibilityCreation {
    invoked: InvokedEligibilityEngineCreation,
    sovereign: Box<SovereignV3>,
    protocol: ProtocolState,
    name: SovereignName,
    creation_slot: u64,
}

impl CommittedEligibilityCreation {
    pub fn sovereign(&self) -> &SovereignV3 {
        &self.sovereign
    }
    pub fn protocol(&self) -> &ProtocolState {
        &self.protocol
    }
    pub fn name(&self) -> &SovereignName {
        &self.name
    }
    pub fn creation_slot(&self) -> u64 {
        self.creation_slot
    }
    pub fn invoked(&self) -> &InvokedEligibilityEngineCreation {
        &self.invoked
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.invoked
            .verify_current_accounts(executing_program, ids, accounts)
    }

    pub fn initialize_ownership_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<OwnedEligibilityCreation, RuntimeError> {
        self.initialize_ownership_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    #[inline(never)]
    pub(super) fn initialize_ownership_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        invoke_engine: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<OwnedEligibilityCreation, RuntimeError> {
        let mint = accounts
            .get(9)
            .ok_or(RuntimeError::AccountRelationship)?
            .clone();
        let verifier = accounts.get(25).cloned();
        let locked = EligibilityDataLocks::new(&mint, verifier.as_ref())?;
        self.initialize_ownership_locked(
            executing_program,
            ids,
            accounts,
            invoke_system,
            invoke_engine,
            &locked,
        )
    }

    #[inline(never)]
    pub(super) fn initialize_ownership_locked<'info>(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        mut invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        invoke_engine: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<OwnedEligibilityCreation, RuntimeError> {
        trace_eligibility_phase!(7);
        self.invoked.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        let sovereign = self.invoked.creation().addresses().sovereign.address;
        let pool = self.sovereign.engine_pool;
        let coordinator_pda = OwnershipPda::Coordinator {
            sovereign: &sovereign,
        }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
        let engine_pda = OwnershipPda::Engine { engine_pool: &pool }
            .derive(&ids.engine.to_bytes())
            .map_err(RuntimeError::Pda)?;
        coordinator_pda
            .validate(&accounts[16].key.to_bytes(), coordinator_pda.bump)
            .map_err(RuntimeError::Pda)?;
        engine_pda
            .validate(&accounts[17].key.to_bytes(), engine_pda.bump)
            .map_err(RuntimeError::Pda)?;
        let (coordinator, engine) = initial_ownership_records(
            sovereign,
            pool,
            self.sovereign.creator,
            coordinator_pda.bump,
            engine_pda.bump,
        );
        let mut coordinator_bytes = [0; SovereignOwnershipV1::LEN];
        let mut engine_bytes = [0; EngineOwnershipV1::LEN];
        sovereign_protocol_abi::encode_account_into(&coordinator, &mut coordinator_bytes)
            .map_err(RuntimeError::Abi)?;
        sovereign_protocol_abi::encode_account_into(&engine, &mut engine_bytes)
            .map_err(RuntimeError::Abi)?;
        for (role, length) in [(16, coordinator_bytes.len()), (17, engine_bytes.len())] {
            if accounts[role]
                .try_lamports()
                .map_err(RuntimeError::Program)?
                < self.invoked.rent().minimum_balance(length).max(1)
            {
                return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
            }
        }
        let bump = [coordinator_pda.bump];
        let seeds: &[&[u8]] = &[b"sovereign_ownership_v1", &sovereign, &bump];
        for allocate in [true, false] {
            let expected = &mut self.invoked.allocated.funded.context.expected[16].state;
            let instruction = if allocate {
                *expected = expected.with_data(&[0; SovereignOwnershipV1::LEN]);
                solana_system_interface::instruction::allocate(
                    accounts[16].key,
                    SovereignOwnershipV1::LEN as u64,
                )
            } else {
                expected.owner = ids.coordinator;
                solana_system_interface::instruction::assign(accounts[16].key, &ids.coordinator)
            };
            let mut infos = [accounts[16].clone(), accounts[13].clone()];
            invoke_system(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
            accounts[16] = infos[0].clone();
            accounts[13] = infos[1].clone();
            self.invoked.allocated.funded.context.verify_locked(
                executing_program,
                ids,
                accounts,
                Some(locked),
            )?;
        }
        let instruction = Instruction {
            program_id: ids.engine,
            accounts: alloc::vec![
                AccountMeta::new_readonly(*accounts[3].key, true),
                AccountMeta::new_readonly(*accounts[5].key, false),
                AccountMeta::new_readonly(*accounts[16].key, false),
                AccountMeta::new(*accounts[17].key, false),
                AccountMeta::new_readonly(*accounts[13].key, false),
            ],
            data: EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {}
                .encode()
                .map_err(RuntimeError::Abi)?,
        };
        let id = self.sovereign.sovereign_id.to_le_bytes();
        let bump = [self.sovereign.bump];
        let seeds: &[&[u8]] = &[b"sovereign", &id, &bump];
        let roles = [3, 5, 16, 17, 13, 12];
        let mut infos = roles.map(|role| accounts[role].clone());
        invoke_engine(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
        for (role, account) in roles.into_iter().zip(infos) {
            accounts[role] = account;
        }
        let expected = &mut self.invoked.allocated.funded.context.expected[17].state;
        expected.owner = ids.engine;
        *expected = expected.with_data(&engine_bytes);
        self.invoked.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        accounts[16]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?
            .copy_from_slice(&coordinator_bytes);
        let expected = &mut self.invoked.allocated.funded.context.expected[16].state;
        *expected = expected.with_data(&coordinator_bytes);
        self.invoked.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        Ok(OwnedEligibilityCreation {
            committed: self,
            coordinator,
            engine,
        })
    }
}

#[must_use = "Both ownership records and V3 state are installed; the distinct creation event is still required atomically"]
pub struct OwnedEligibilityCreation {
    committed: CommittedEligibilityCreation,
    coordinator: SovereignOwnershipV1,
    engine: EngineOwnershipV1,
}

impl OwnedEligibilityCreation {
    pub fn committed(&self) -> &CommittedEligibilityCreation {
        &self.committed
    }
    pub fn coordinator(&self) -> &SovereignOwnershipV1 {
        &self.coordinator
    }
    pub fn engine(&self) -> &EngineOwnershipV1 {
        &self.engine
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.committed
            .verify_current_accounts(executing_program, ids, accounts)
    }
}
