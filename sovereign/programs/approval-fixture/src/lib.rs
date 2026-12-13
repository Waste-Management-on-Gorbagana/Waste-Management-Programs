#![deny(unsafe_code)]

use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

pub const LAUNCHER: Pubkey = Pubkey::new_from_array([8; 32]);
pub const VERIFIER: Pubkey = Pubkey::new_from_array([9; 32]);
pub const VERSION: u32 = 1;
pub const ORIGIN_TAG: &[u8; 8] = b"SOVORIG1";
pub const SCHEMA_POLICY: &[u8] = b"SOVEREIGN-ISOLATED-APPROVAL-FIXTURE-V1\0schema:one-proof-account;origin=pda(launcher,[origin,mint]);owner=launcher;length=41;tag=SOVORIG1;mint=bytes8..40;terminal=byte40;readonly;non-signer;non-executable;distinct-from-mint\0policy:DirectOrigin;terminal=1;proof_type=1;no-migration;test-only-preloaded-origin;not-real-token-eligibility";

pub fn policy_hash() -> [u8; 32] {
    solana_sha256_hasher::hash(SCHEMA_POLICY).to_bytes()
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
    #[cfg(feature = "test-only")]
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
    #[cfg(not(feature = "test-only"))]
    {
        let _ = (program, accounts, data);
        Err(ProgramError::InvalidInstructionData)
    }
}

#[cfg(feature = "test-only")]
pub fn verify(
    program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    slot: u64,
) -> Result<Vec<u8>, ProgramError> {
    use sovereign_protocol_abi::{
        instructions::VerifierInstruction,
        pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        return_data::{
            encode_verifier_return, VerifierProof, RETURN_ABI_VERSION, VERIFIER_RETURN_MAGIC,
        },
    };
    if *program != VERIFIER {
        return Err(ProgramError::IncorrectProgramId);
    }
    let VerifierInstruction::VerifyToken {
        launcher_program,
        verifier_version,
        approval_metadata_hash,
    } = VerifierInstruction::decode(data).map_err(|_| ProgramError::InvalidInstructionData)?;
    if launcher_program != LAUNCHER.to_bytes()
        || verifier_version != VERSION
        || approval_metadata_hash != policy_hash()
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != 2 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    if accounts
        .iter()
        .any(|account| account.is_signer || account.is_writable || account.executable)
        || accounts[0].key == accounts[1].key
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if accounts[0].owner != &LEGACY_TOKEN_PROGRAM && accounts[0].owner != &TOKEN_2022_PROGRAM {
        return Err(ProgramError::IncorrectProgramId);
    }
    let origin = Pubkey::find_program_address(&[b"origin", accounts[0].key.as_ref()], &LAUNCHER).0;
    if accounts[1].key != &origin || accounts[1].owner != &LAUNCHER {
        return Err(ProgramError::InvalidSeeds);
    }
    let bytes = accounts[1].try_borrow_data()?;
    if bytes.len() != 41
        || &bytes[..8] != ORIGIN_TAG
        || &bytes[8..40] != accounts[0].key.as_ref()
        || bytes[40] != 1
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let proof_hash = solana_sha256_hasher::hashv(&[
        &VERIFIER_RETURN_MAGIC,
        &[RETURN_ABI_VERSION],
        LAUNCHER.as_ref(),
        VERIFIER.as_ref(),
        &VERSION.to_le_bytes(),
        accounts[0].key.as_ref(),
        &1u16.to_le_bytes(),
        origin.as_ref(),
        &policy_hash(),
        accounts[1].key.as_ref(),
        &bytes,
    ])
    .to_bytes();
    encode_verifier_return(&VerifierProof {
        verified: true,
        mint: accounts[0].key.to_bytes(),
        launcher_program,
        verifier_program: program.to_bytes(),
        verifier_version,
        proof_type: 1,
        canonical_origin_account: origin.to_bytes(),
        proof_hash,
        verification_slot: slot,
    })
    .map_err(|_| ProgramError::InvalidInstructionData)
}
