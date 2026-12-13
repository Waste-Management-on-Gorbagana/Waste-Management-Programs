//! Gated read-only Coordinator planning; no funding, commit or mutation dispatch.

use super::*;
use crate::{
    creation_approval::prepare_creation_terms,
    creation_eligibility::{load_creation_eligibility_v1, EligibleCreationTokenV1},
};
use sovereign_protocol_abi::{
    instructions::CoordinatorEligibilityCreateInstruction, pda::OwnershipPda,
};

#[cfg(test)]
pub(crate) mod tests;

pub type PreparedEligibilityCreation = PreparedSovereignCreation<EligibleCreationTokenV1>;

enum EligibilityMode {
    Fixture,
    #[cfg(feature = "production-eligibility")]
    Production,
}

pub fn prepare_eligibility_creation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedEligibilityCreation, RuntimeError> {
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    prepare_eligibility_creation_with(
        executing_program,
        ids,
        accounts,
        data,
        EligibilityMode::Fixture,
    )
}

/// Read-only production planning; no production creation instruction is dispatched.
#[cfg(feature = "production-eligibility")]
pub fn prepare_production_eligibility_creation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedEligibilityCreation, RuntimeError> {
    crate::creation_eligibility::validate_production_ids(ids)?;
    prepare_eligibility_creation_with(
        executing_program,
        ids,
        accounts,
        data,
        EligibilityMode::Production,
    )
}

fn prepare_eligibility_creation_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    mode: EligibilityMode,
) -> Result<PreparedEligibilityCreation, RuntimeError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = CoordinatorEligibilityCreateInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    let CoordinatorEligibilityCreateInstruction::CreateSovereignEligibilityV1 { source, ref args } =
        instruction;
    if accounts.len() != instruction.account_schema().declared.len() {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let mut eligibility_accounts = alloc::vec![
        accounts[1].clone(),
        accounts[9].clone(),
        accounts[11].clone(),
        accounts[18].clone(),
    ];
    eligibility_accounts.extend_from_slice(&accounts[19..]);
    let token = Box::new(match mode {
        EligibilityMode::Fixture => {
            load_creation_eligibility_v1(ids, &eligibility_accounts, source)?
        }
        #[cfg(feature = "production-eligibility")]
        EligibilityMode::Production => {
            crate::creation_eligibility::load_production_creation_eligibility_v1(
                ids,
                &eligibility_accounts,
                source,
            )?
        }
    });
    let terms = prepare_creation_terms(token.protocol(), args)?;
    let creator = accounts[0].key.to_bytes();
    let addresses = derive_creation_addresses(ids, &creator, &terms)?;
    let coordinator = ids.coordinator.to_bytes();
    let engine = ids.engine.to_bytes();
    let event = CoordinatorPda::EventAuthority
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let ownership = [
        OwnershipPda::Coordinator {
            sovereign: &addresses.sovereign.address,
        }
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?,
        OwnershipPda::Engine {
            engine_pool: &addresses.engine_pool.address,
        }
        .derive(&engine)
        .map_err(RuntimeError::Pda)?,
    ];
    let mut expected = alloc::vec![
        creator,
        accounts[1].key.to_bytes(),
        token.protocol().treasury,
        addresses.sovereign.address,
        addresses.name.address,
        addresses.engine_pool.address,
        addresses.page_zero.address,
        addresses.gor_vault.address,
        addresses.token_vault.address,
        token.snapshot().mint,
        accounts[10].key.to_bytes(),
        token.snapshot().token_program,
        engine,
        solana_system_interface::program::ID.to_bytes(),
        event.address,
        coordinator,
        ownership[0].address,
        ownership[1].address,
    ];
    expected.extend(accounts[18..].iter().map(|account| account.key.to_bytes()));
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)?;
    validate_creation_creator(&accounts[0])?;
    for role in (3..9).chain([16, 17]) {
        validate_creation_target(&accounts[role], role == 4)?;
    }
    let source = prepare_creation_source(
        &accounts[10],
        &accounts[9],
        accounts[0].key,
        accounts[11].key,
        terms.requested_inventory(),
    )?;
    Ok(PreparedSovereignCreation {
        token,
        terms,
        addresses,
        source,
        creator: *accounts[0].key,
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
    })
}
