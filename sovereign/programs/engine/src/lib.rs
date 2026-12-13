#![deny(unsafe_code)]

use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use sovereign_protocol_runtime::{dispatch::ProgramIds, program_boundary};

const PROGRAM_IDS: Option<ProgramIds> = match (
    option_env!("SOVEREIGN_COORDINATOR_PROGRAM_ID"),
    option_env!("SOVEREIGN_ENGINE_PROGRAM_ID"),
) {
    (Some(coordinator), Some(engine)) => Some(ProgramIds {
        coordinator: Pubkey::from_str_const(coordinator),
        engine: Pubkey::from_str_const(engine),
    }),
    _ => None,
};

#[cfg(not(feature = "no-entrypoint"))]
#[allow(unsafe_code)]
mod entrypoint {
    #[cfg(all(feature = "creation-heap-trace", target_os = "solana"))]
    use super::heap_trace::process_instruction;
    #[cfg(not(all(feature = "creation-heap-trace", target_os = "solana")))]
    use super::process_instruction;
    solana_program_entrypoint::entrypoint!(process_instruction);
}

#[cfg(all(
    not(feature = "no-entrypoint"),
    feature = "creation-heap-trace",
    any(target_os = "solana", test)
))]
#[allow(unsafe_code, deprecated)]
#[path = "../../shared/heap_trace.rs"]
mod heap_trace;

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let ids = PROGRAM_IDS
        .as_ref()
        .ok_or(ProgramError::IncorrectProgramId)?;
    program_boundary::process_engine(program_id, ids, accounts, data)
}

#[cfg(test)]
#[path = "../../build.rs"]
mod build_config;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_rejects_unconfigured_or_wrong_program() {
        assert_eq!(
            process_instruction(&Pubkey::default(), &[], &[]),
            Err(ProgramError::IncorrectProgramId)
        );
        if let Some(ids) = PROGRAM_IDS {
            assert_eq!(
                process_instruction(&ids.engine, &[], &[]),
                Err(ProgramError::InvalidInstructionData)
            );
            assert_eq!(
                process_instruction(&ids.coordinator, &[], &[]),
                Err(ProgramError::IncorrectProgramId)
            );
        } else {
            assert_eq!(
                process_instruction(&Pubkey::new_from_array([5; 32]), &[], &[]),
                Err(ProgramError::IncorrectProgramId)
            );
        }
    }
}
