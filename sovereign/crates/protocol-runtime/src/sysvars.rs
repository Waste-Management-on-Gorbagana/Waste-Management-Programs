use solana_sysvar::{clock::Clock, rent::Rent, Sysvar};

use crate::RuntimeError;

pub fn read_clock() -> Result<Clock, RuntimeError> {
    Clock::get().map_err(RuntimeError::Program)
}

pub fn read_rent() -> Result<Rent, RuntimeError> {
    Rent::get().map_err(RuntimeError::Program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_program_error::ProgramError;

    #[test]
    fn unavailable_sysvars_propagate_errors_without_default_values() {
        assert_eq!(
            read_clock(),
            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
        assert_eq!(
            read_rent(),
            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
    }
}
