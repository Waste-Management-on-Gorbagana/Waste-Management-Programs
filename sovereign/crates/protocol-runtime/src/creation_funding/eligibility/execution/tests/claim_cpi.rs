use super::*;
use alloc::vec::Vec;

pub(super) struct ClaimCpi {
    pub(super) ids: crate::dispatch::ProgramIds,
    pub(super) returned: Option<(Pubkey, Vec<u8>)>,
    pub(super) events: Vec<Vec<u8>>,
    pub(super) corrupt_return: bool,
}

impl crate::cpi::CpiBackend for ClaimCpi {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        panic!("claim CPI does not read the clock")
    }

    fn set_return_data(&mut self, data: &[u8]) {
        self.returned = Some((self.ids.coordinator, data.to_vec()));
    }

    fn invoke_signed(
        &mut self,
        instruction: &solana_instruction::Instruction,
        accounts: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> Result<(), solana_program_error::ProgramError> {
        if instruction.program_id == self.ids.engine {
            assert_eq!(accounts.len(), 9);
            assert_eq!(accounts[8].key, &self.ids.engine);
            assert_eq!(seeds.len(), 1);
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *accounts[0].key,
            );
            let mut callee = accounts[..8].to_vec();
            for (account, meta) in callee.iter_mut().zip(&instruction.accounts) {
                assert_eq!(account.key, &meta.pubkey);
                assert!(!meta.is_writable || account.is_writable);
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
            }
            let mut bytes = Vec::new();
            crate::fee_claim::execute_engine_owner_fee_claim_with(
                &self.ids.engine,
                &self.ids,
                &callee,
                &instruction.data,
                || Ok(solana_sysvar::rent::Rent::default()),
                |value| bytes.extend_from_slice(value),
            )
            .map_err(|_| solana_program_error::ProgramError::InvalidAccountData)?;
            if self.corrupt_return {
                bytes.pop();
            }
            self.returned = Some((self.ids.engine, bytes));
        } else {
            assert_eq!(instruction.program_id, self.ids.coordinator);
            assert_eq!(accounts.len(), 2);
            assert_eq!(seeds.len(), 1);
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *accounts[0].key,
            );
            let mut authority = accounts[0].clone();
            authority.is_signer = true;
            crate::fee_claim::process_owner_fee_claim_event_cpi(
                &self.ids.coordinator,
                &self.ids.coordinator,
                &[authority],
                &instruction.data,
            )
            .map_err(|_| solana_program_error::ProgramError::InvalidAccountData)?;
            self.events.push(instruction.data.clone());
        }
        Ok(())
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
}
