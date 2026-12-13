use super::*;
use sovereign_protocol_abi::return_data::{InitializePoolInventoryFeePolicyV1, RuntimeReturn};

#[cfg(test)]
pub(super) mod tests;

impl AllocatedEligibilityCreation {
    pub fn prepare_engine_initialization_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<PreparedEligibilityEngineCreation, RuntimeError> {
        self.prepare_engine_with(executing_program, ids, accounts, || {
            crate::sysvars::read_clock().map(|clock| clock.epoch)
        })
    }

    #[inline(never)]
    pub(super) fn prepare_engine_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    ) -> Result<PreparedEligibilityEngineCreation, RuntimeError> {
        let locked = EligibilityDataLocks::from_accounts(accounts)?;
        self.prepare_engine_locked(executing_program, ids, accounts, read_epoch, &locked)
    }

    #[inline(never)]
    pub(super) fn prepare_engine_locked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<PreparedEligibilityEngineCreation, RuntimeError> {
        let verify = || {
            self.funded
                .context
                .verify_locked(executing_program, ids, accounts, Some(locked))
        };
        verify()?;
        let model = prepare_fee_policy_engine_model(
            self.funded.plan().creation(),
            &self.funded.plan().accounts()[2..6],
            (accounts, [5, 6, 7, 8, 9, 10]),
            self.funded.rent(),
            read_epoch,
            verify,
        )?;
        Ok(PreparedEligibilityEngineCreation {
            allocated: self,
            model,
        })
    }

    pub fn invoke_engine_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
        self.prepare_engine_initialization_checked(executing_program, ids, accounts)?
            .invoke_engine_checked(executing_program, ids, accounts)
    }
}

#[must_use = "Planning is not execution: invoke the Engine and reconcile its immediate runtime return and all accounts"]
pub struct PreparedEligibilityEngineCreation {
    allocated: AllocatedEligibilityCreation,
    model: FeePolicyEngineModel,
}

const _: () = {
    assert!(core::mem::size_of::<PreparedEligibilityEngineCreation>() <= 768);
    assert!(core::mem::size_of::<InvokedEligibilityEngineCreation>() <= 768);
};

impl PreparedEligibilityEngineCreation {
    pub fn engine_instruction(&self) -> Result<Instruction, RuntimeError> {
        fee_policy_creation_engine_instruction(
            self.allocated.funded.plan().creation(),
            self.model.returned.transfer_fee,
        )
    }

    pub fn expected_return(&self) -> &InitializePoolInventoryFeePolicyV1 {
        &self.model.returned
    }

    pub fn state(&self) -> &crate::creation::InitialFeePolicyEngineState {
        &self.model.state
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.allocated
            .verify_current_accounts(executing_program, ids, accounts)
    }

    pub fn invoke_engine_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
        self.invoke_engine_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            |instruction, infos, seeds, engine| {
                crate::cpi::invoke_fee_policy_initialization_with(
                    &mut crate::cpi::SolanaCpi,
                    instruction,
                    infos,
                    seeds,
                    engine,
                )
            },
        )
    }

    #[inline(never)]
    pub(super) fn invoke_engine_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
    ) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
        let mint = accounts
            .get(9)
            .ok_or(RuntimeError::AccountRelationship)?
            .clone();
        let verifier = accounts.get(25).cloned();
        let locked = EligibilityDataLocks::new(&mint, verifier.as_ref())?;
        self.invoke_engine_locked(executing_program, ids, accounts, invoke, &locked)
    }

    #[inline(never)]
    pub(super) fn invoke_engine_locked<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
        self.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        let instruction = self.engine_instruction()?;
        let creation = self.allocated.funded.plan().creation();
        let id = creation.terms().sovereign_id().to_le_bytes();
        let bump = [creation.addresses().sovereign.bump];
        let seeds: &[&[u8]] = &[b"sovereign", &id, &bump];
        let roles = [3, 5, 0, 9, 10, 8, 7, 6, 11, 13, 12];
        let mut inner = roles.map(|role| accounts[role].clone());
        let returned = invoke(&instruction, &mut inner, &[seeds], &ids.engine)?;
        for (role, account) in roles.into_iter().zip(inner) {
            accounts[role] = account;
        }
        let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
        let view = returned
            .as_ref()
            .zip(producer.as_ref())
            .map(|((_, data), program)| RuntimeReturn { program, data });
        self.reconcile(executing_program, ids, accounts, view, locked)
    }

    fn reconcile(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        runtime_return: Option<RuntimeReturn<'_>>,
        locked: &EligibilityDataLocks<'_>,
    ) -> Result<InvokedEligibilityEngineCreation, RuntimeError> {
        trace_eligibility_phase!(1);
        let creation = self.allocated.funded.plan().creation();
        let addresses = creation.addresses();
        let returned = sovereign_protocol_abi::return_data::decode_engine_return::<
            InitializePoolInventoryFeePolicyV1,
        >(
            runtime_return,
            &self.allocated.funded.context.ids.engine.to_bytes(),
            &addresses.sovereign.address,
            &addresses.engine_pool.address,
        )
        .map_err(RuntimeError::Return)?;
        if returned != self.model.returned {
            return Err(RuntimeError::Return(
                sovereign_protocol_abi::return_data::ReturnError::SnapshotMismatch,
            ));
        }
        let page = accounts.get(6).ok_or(RuntimeError::AccountRelationship)?;
        trace_eligibility_phase!(2);
        verify_creation_page(
            page,
            &Pubkey::new_from_array(addresses.page_zero.address),
            &self.allocated.funded.context.ids.engine,
            self.model.state.page_zero(),
        )?;
        trace_eligibility_phase!(3);
        for (role, change) in &self.model.expected.accounts {
            let expected = &mut self.allocated.funded.context.expected[*role].state;
            expected.owner = change.owner;
            expected.lamports = change.lamports;
            *expected = match &change.data {
                Some(bytes) => expected.with_data(bytes),
                // Every page field/bin byte was compared above; retain its validated digest.
                None if *role == 6 => {
                    expected.with_data(&page.try_borrow_data().map_err(RuntimeError::Program)?)
                }
                None => return Err(RuntimeError::AccountRelationship),
            };
        }
        trace_eligibility_phase!(4);
        self.allocated.funded.context.verify_locked(
            executing_program,
            ids,
            accounts,
            Some(locked),
        )?;
        trace_eligibility_phase!(5);
        Ok(InvokedEligibilityEngineCreation {
            allocated: self.allocated,
            state: self.model.state,
            returned: self.model.returned,
        })
    }
}

#[must_use = "Verified Engine initialization still requires atomic ownership initialization, V3/name/protocol writes and creation events"]
pub struct InvokedEligibilityEngineCreation {
    pub(super) allocated: AllocatedEligibilityCreation,
    state: alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>,
    returned: InitializePoolInventoryFeePolicyV1,
}

impl InvokedEligibilityEngineCreation {
    pub fn creation(&self) -> &PreparedEligibilityCreation {
        self.allocated.funded.plan().creation()
    }

    pub fn rent(&self) -> &Rent {
        self.allocated.funded.rent()
    }

    pub fn state(&self) -> &crate::creation::InitialFeePolicyEngineState {
        &self.state
    }

    pub fn returned(&self) -> &InitializePoolInventoryFeePolicyV1 {
        &self.returned
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.allocated
            .verify_current_accounts(executing_program, ids, accounts)
    }
}
