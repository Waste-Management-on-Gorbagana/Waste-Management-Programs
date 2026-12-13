#![deny(unsafe_code)]

use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(feature = "production-verifier")]
pub use sovereign_protocol_abi::dumpster::PRODUCTION_SCHEMA as SCHEMA;
#[cfg(not(feature = "production-verifier"))]
pub use sovereign_protocol_abi::dumpster::SCHEMA;
pub use sovereign_protocol_abi::dumpster::{FIXTURE_VERIFIER, PROOF_TYPE, VERSION};

pub fn policy_hash() -> [u8; 32] {
    let graduation = dumpster_graduation::policy_hash();
    #[cfg(feature = "production-verifier")]
    {
        sovereign_protocol_abi::dumpster::production_policy_hash(&graduation)
    }
    #[cfg(not(feature = "production-verifier"))]
    {
        sovereign_protocol_abi::dumpster::policy_hash(&graduation)
    }
}

#[cfg(not(feature = "no-entrypoint"))]
#[allow(unsafe_code)]
mod entrypoint {
    use super::process_instruction;
    solana_program_entrypoint::entrypoint!(process_instruction);
}

pub fn process_instruction(
    program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    #[cfg(any(feature = "test-only", feature = "production-verifier"))]
    {
        use solana_sysvar::Sysvar;
        let returned = verify(
            program,
            accounts,
            data,
            solana_sysvar::clock::Clock::get()?.slot,
        )?;
        solana_cpi::set_return_data(&returned);
        Ok(())
    }
    #[cfg(not(any(feature = "test-only", feature = "production-verifier")))]
    {
        let _ = (program, accounts, data);
        Err(ProgramError::InvalidInstructionData)
    }
}

#[cfg(any(feature = "test-only", feature = "production-verifier"))]
pub fn verify(
    program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    slot: u64,
) -> Result<Vec<u8>, ProgramError> {
    use sovereign_protocol_abi::{
        instructions::VerifierInstruction,
        return_data::{
            encode_verifier_return, VerifierProof, RETURN_ABI_VERSION, VERIFIER_RETURN_MAGIC,
        },
    };
    #[cfg(feature = "test-only")]
    let expected_program = FIXTURE_VERIFIER;
    #[cfg(feature = "production-verifier")]
    let expected_program = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    if *program != expected_program {
        return Err(ProgramError::IncorrectProgramId);
    }
    let VerifierInstruction::VerifyToken {
        launcher_program,
        verifier_version,
        approval_metadata_hash,
    } = VerifierInstruction::decode(data).map_err(|_| ProgramError::InvalidInstructionData)?;
    if launcher_program != dumpster_graduation::LAUNCHER.to_bytes()
        || verifier_version != VERSION
        || approval_metadata_hash != policy_hash()
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != 3 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    if accounts.iter().any(|account| account.is_writable) {
        return Err(ProgramError::InvalidAccountData);
    }
    let proof = dumpster_graduation::verify(&accounts[0], &accounts[1], &accounts[2])?;
    let proof_hash = solana_sha256_hasher::hashv(&[
        &VERIFIER_RETURN_MAGIC,
        &[RETURN_ABI_VERSION],
        program.as_ref(),
        &VERSION.to_le_bytes(),
        &PROOF_TYPE.to_le_bytes(),
        &policy_hash(),
        &proof.evidence_hash(),
    ])
    .to_bytes();
    encode_verifier_return(&VerifierProof {
        verified: true,
        mint: proof.mint().to_bytes(),
        launcher_program,
        verifier_program: program.to_bytes(),
        verifier_version,
        proof_type: PROOF_TYPE,
        canonical_origin_account: proof.curve().to_bytes(),
        proof_hash,
        verification_slot: slot,
    })
    .map_err(|_| ProgramError::InvalidInstructionData)
}
