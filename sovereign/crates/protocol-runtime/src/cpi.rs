use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::instructions::{EngineInstruction, VerifierInstruction};
use sovereign_protocol_abi::return_data::{
    decode_engine_return, decode_verifier_return, EnginePayload, ExpectedVerifier, RuntimeReturn,
    VerifierProof,
};
use sovereign_protocol_abi::PubkeyBytes;

use crate::{decode_engine_instruction, RuntimeError};

const CPI_SENTINEL: &[u8] = b"SOVCPI\0\x01";

pub struct ExpectedEngineReturn {
    pub engine_program: Pubkey,
    pub sovereign: Pubkey,
    pub engine_pool: Pubkey,
}

pub struct VerifierIdentity {
    pub verifier_program: PubkeyBytes,
    pub mint: PubkeyBytes,
    pub launcher_program: PubkeyBytes,
    pub verifier_version: u32,
}

pub(crate) trait CpiBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError>;
    fn set_return_data(&mut self, data: &[u8]);
    fn invoke_signed(
        &mut self,
        instruction: &Instruction,
        accounts: &[AccountInfo<'_>],
        signer_seeds: &[&[&[u8]]],
    ) -> Result<(), ProgramError>;
    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)>;
}

pub(crate) struct SolanaCpi;

impl CpiBackend for SolanaCpi {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        crate::sysvars::read_clock().map(|clock| clock.slot)
    }

    fn set_return_data(&mut self, data: &[u8]) {
        solana_cpi::set_return_data(data);
    }

    fn invoke_signed(
        &mut self,
        instruction: &Instruction,
        accounts: &[AccountInfo<'_>],
        signer_seeds: &[&[&[u8]]],
    ) -> Result<(), ProgramError> {
        solana_cpi::invoke_signed(instruction, accounts, signer_seeds)
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        solana_cpi::get_return_data()
    }
}

fn validate_target(
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    expected_program: &Pubkey,
) -> Result<(), RuntimeError> {
    if instruction.program_id != *expected_program {
        return Err(RuntimeError::WrongProgram);
    }
    let mut matches = accounts
        .iter()
        .filter(|account| account.key == expected_program);
    let program = matches.next().ok_or(RuntimeError::WrongProgram)?;
    if !program.executable || matches.next().is_some() {
        return Err(RuntimeError::WrongProgram);
    }
    Ok(())
}

fn engine_operation(instruction: &EngineInstruction) -> u8 {
    match instruction {
        EngineInstruction::InitializePool { .. } => 1,
        EngineInstruction::SetPoolState { .. } => 2,
        EngineInstruction::SetSwapFee { .. } => 3,
        EngineInstruction::Buy { .. } => 4,
        EngineInstruction::Sell { .. } => 5,
        EngineInstruction::ClaimCreatorFees { .. } => 6,
        EngineInstruction::DrainPool { .. } => 7,
        EngineInstruction::AllocateBinPage { .. } => 8,
        EngineInstruction::CloseBinArray { .. } => 9,
        EngineInstruction::ClosePoolAndVaults { .. } => 10,
        EngineInstruction::SweepTokenSurplus { .. } => 11,
        EngineInstruction::ClaimAirdroppedRewards { .. } => 12,
    }
}

pub fn invoke_engine_checked<Payload: EnginePayload>(
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected: &ExpectedEngineReturn,
) -> Result<Payload, RuntimeError> {
    invoke_engine_with(
        &mut SolanaCpi,
        instruction,
        accounts,
        signer_seeds,
        expected,
    )
}

fn invoke_engine_with<Payload: EnginePayload>(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected: &ExpectedEngineReturn,
) -> Result<Payload, RuntimeError> {
    validate_target(instruction, accounts, &expected.engine_program)?;
    let decoded = decode_engine_instruction(
        &instruction.program_id,
        &expected.engine_program,
        &instruction.data,
    )?;
    if engine_operation(&decoded) != Payload::OPERATION {
        return Err(RuntimeError::OperationMismatch);
    }
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    let returned = backend.get_return_data();
    let returned_program = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(returned_program.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    decode_engine_return(
        view,
        &expected.engine_program.to_bytes(),
        &expected.sovereign.to_bytes(),
        &expected.engine_pool.to_bytes(),
    )
    .map_err(coordinator_engine_return_error)
}

pub(crate) fn invoke_fee_policy_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineFeePolicyInstruction::decode(&instruction.data)
        .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub(crate) fn invoke_owner_fee_claim_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineOwnerFeeClaimInstruction::decode(&instruction.data)
        .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub(crate) fn invoke_owner_drain_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineOwnerCloseInstruction::decode(&instruction.data)
        .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub(crate) fn invoke_owner_page_close_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineOwnerPageCloseInstruction::decode(
        &instruction.data,
    )
    .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub(crate) fn invoke_owner_final_cleanup_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineOwnerFinalCleanupInstruction::decode(
        &instruction.data,
    )
    .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

pub(crate) fn invoke_fee_policy_buy_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineFeePolicyBuyInstruction::decode(&instruction.data)
        .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

pub(crate) fn invoke_fee_policy_sell_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineFeePolicySellInstruction::decode(&instruction.data)
        .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

pub(crate) fn invoke_fee_policy_initialization_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    signer_seeds: &[&[&[u8]]],
    expected_engine: &Pubkey,
) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError> {
    validate_target(instruction, accounts, expected_engine)?;
    sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction::decode(
        &instruction.data,
    )
    .map_err(RuntimeError::Abi)?;
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, signer_seeds)
        .map_err(RuntimeError::Program)?;
    Ok(backend.get_return_data())
}

fn coordinator_engine_return_error(
    error: sovereign_protocol_abi::return_data::ReturnError,
) -> RuntimeError {
    use sovereign_protocol_abi::{errors::CoordinatorError, return_data::ReturnError};
    let code = match error {
        ReturnError::Missing => CoordinatorError::EngineReturnMissing,
        ReturnError::ProgramMismatch => CoordinatorError::EngineReturnProgramMismatch,
        ReturnError::LengthMismatch => CoordinatorError::EngineReturnLengthMismatch,
        ReturnError::MagicMismatch => CoordinatorError::EngineReturnMagicMismatch,
        ReturnError::VersionMismatch => CoordinatorError::EngineReturnVersionMismatch,
        ReturnError::OperationMismatch => CoordinatorError::EngineReturnOperationMismatch,
        ReturnError::IdentityMismatch => CoordinatorError::InvalidAccountRelationship,
        ReturnError::InvalidEncoding
        | ReturnError::InvalidTerminalState
        | ReturnError::SnapshotMismatch
        | ReturnError::VaultBalanceMismatch => CoordinatorError::EngineStateMismatch,
        ReturnError::ProofRejected | ReturnError::VerificationSlotMismatch => {
            return RuntimeError::Return(error)
        }
    };
    RuntimeError::Coordinator(code)
}

pub fn invoke_verifier_checked(
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    expected: &VerifierIdentity,
) -> Result<VerifierProof, RuntimeError> {
    invoke_verifier_with(&mut SolanaCpi, instruction, accounts, expected)
}

pub(crate) fn invoke_verifier_with(
    backend: &mut impl CpiBackend,
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    expected: &VerifierIdentity,
) -> Result<VerifierProof, RuntimeError> {
    validate_target(
        instruction,
        accounts,
        &Pubkey::new_from_array(expected.verifier_program),
    )?;
    let VerifierInstruction::VerifyToken {
        launcher_program,
        verifier_version,
        ..
    } = VerifierInstruction::decode(&instruction.data).map_err(RuntimeError::Abi)?;
    if launcher_program != expected.launcher_program
        || verifier_version != expected.verifier_version
    {
        return Err(RuntimeError::WrongProgram);
    }
    let expected = ExpectedVerifier {
        verifier_program: expected.verifier_program,
        mint: expected.mint,
        launcher_program: expected.launcher_program,
        verifier_version: expected.verifier_version,
        current_slot: backend.current_slot()?,
    };
    backend.set_return_data(CPI_SENTINEL);
    backend
        .invoke_signed(instruction, accounts, &[])
        .map_err(RuntimeError::Program)?;
    let returned = backend.get_return_data();
    let returned_program = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(returned_program.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    decode_verifier_return(view, &expected).map_err(RuntimeError::Return)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_protocol_abi::return_data::{
        encode_verifier_return, ClaimCreatorFees, ReturnError,
    };

    enum Behavior {
        Replace(Pubkey, Vec<u8>),
        Retain,
        Clear,
        Fail,
        Custom(u32),
    }

    struct FakeCpi {
        behavior: Behavior,
        returned: Option<(Pubkey, Vec<u8>)>,
        calls: Vec<&'static str>,
        received_signer_seeds: bool,
        slot: Result<u64, RuntimeError>,
    }

    impl FakeCpi {
        fn new(behavior: Behavior) -> Self {
            Self {
                behavior,
                returned: Some((Pubkey::new_from_array([1; 32]), engine_response())),
                calls: Vec::new(),
                received_signer_seeds: false,
                slot: Ok(7),
            }
        }
    }

    impl CpiBackend for FakeCpi {
        fn current_slot(&mut self) -> Result<u64, RuntimeError> {
            self.calls.push("clock");
            self.slot.clone()
        }

        fn set_return_data(&mut self, data: &[u8]) {
            self.calls.push("sentinel");
            assert_eq!(data, CPI_SENTINEL);
            self.returned = Some((Pubkey::new_from_array([9; 32]), data.to_vec()));
        }

        fn invoke_signed(
            &mut self,
            _: &Instruction,
            _: &[AccountInfo<'_>],
            signer_seeds: &[&[&[u8]]],
        ) -> Result<(), ProgramError> {
            self.calls.push("invoke");
            self.received_signer_seeds = !signer_seeds.is_empty();
            match &self.behavior {
                Behavior::Replace(program, data) => self.returned = Some((*program, data.clone())),
                Behavior::Retain => {}
                Behavior::Clear => self.returned = None,
                Behavior::Fail => return Err(ProgramError::InvalidArgument),
                Behavior::Custom(code) => return Err(ProgramError::Custom(*code)),
            }
            Ok(())
        }

        fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
            self.calls.push("read");
            self.returned.clone()
        }
    }

    fn engine_response() -> Vec<u8> {
        let mut data = b"SOVENG4\0\x01\x06\x6e\x00".to_vec();
        data.extend_from_slice(&[2; 32]);
        data.extend_from_slice(&[3; 32]);
        data.resize(186, 0);
        data[76] = 7;
        data
    }

    fn expected_engine() -> ExpectedEngineReturn {
        ExpectedEngineReturn {
            engine_program: Pubkey::new_from_array([1; 32]),
            sovereign: Pubkey::new_from_array([2; 32]),
            engine_pool: Pubkey::new_from_array([3; 32]),
        }
    }

    #[test]
    fn fee_policy_initialization_cpi_captures_immediately_and_preserves_errors() {
        let expected = expected_engine();
        let instruction = Instruction {
            program_id: expected.engine_program, accounts: Vec::new(),
            data: sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
                sovereign_id: 1, base_price: 2, requested_inventory: 3, min_initial_inventory_received: 1,
                transfer_fee_quote: sovereign_protocol_abi::instructions::TransferFeeQuote { epoch: 0, basis_points: 0, maximum_fee: 0 },
            }.encode().unwrap(),
        };
        let owner = Pubkey::default();
        let mut balance = 1;
        let mut bytes = [];
        let target = AccountInfo::new(
            &expected.engine_program,
            false,
            false,
            &mut balance,
            &mut bytes,
            &owner,
            true,
            0,
        );
        for behavior in [
            Behavior::Replace(expected.engine_program, alloc::vec![42]),
            Behavior::Retain,
            Behavior::Clear,
            Behavior::Custom(987),
        ] {
            let mut backend = FakeCpi::new(behavior);
            let result = invoke_fee_policy_initialization_with(
                &mut backend,
                &instruction,
                core::slice::from_ref(&target),
                &[&[b"sovereign", &[255]]],
                &expected.engine_program,
            );
            assert!(backend.received_signer_seeds);
            match backend.behavior {
                Behavior::Custom(code) => {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(code)))
                    );
                    assert_eq!(backend.calls, ["sentinel", "invoke"]);
                }
                _ => {
                    assert_eq!(result, Ok(backend.returned.clone()));
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                }
            }
        }
        for mode in [
            "program",
            "missing",
            "duplicate",
            "not_executable",
            "frozen",
            "trailing",
            "short",
        ] {
            let mut instruction = instruction.clone();
            let mut accounts = alloc::vec![target.clone()];
            match mode {
                "program" => instruction.program_id = owner,
                "missing" => accounts.clear(),
                "duplicate" => accounts.push(target.clone()),
                "not_executable" => accounts[0].executable = false,
                "frozen" => {
                    instruction.data = EngineInstruction::InitializePool {
                        sovereign_id: 1,
                        base_price: 2,
                        requested_inventory: 3,
                        min_initial_inventory_received: 1,
                        creator_swap_fee_bps: 10,
                    }
                    .encode()
                    .unwrap()
                }
                "trailing" => instruction.data.push(0),
                "short" => {
                    instruction.data.pop();
                }
                _ => unreachable!(),
            }
            let mut backend = FakeCpi::new(Behavior::Retain);
            assert!(
                invoke_fee_policy_initialization_with(
                    &mut backend,
                    &instruction,
                    &accounts,
                    &[],
                    &expected.engine_program
                )
                .is_err(),
                "{mode}"
            );
            assert!(backend.calls.is_empty());
        }
    }

    #[test]
    fn engine_return_failures_use_coordinator_codes_without_remapping_cpi_errors() {
        use sovereign_protocol_abi::errors::CoordinatorError;
        let expected = expected_engine();
        let instruction = Instruction {
            program_id: expected.engine_program,
            accounts: Vec::new(),
            data: EngineInstruction::ClaimCreatorFees {}.encode().unwrap(),
        };
        let owner = Pubkey::default();
        let mut balance = 1;
        let mut bytes = [];
        let target = AccountInfo::new(
            &expected.engine_program,
            false,
            false,
            &mut balance,
            &mut bytes,
            &owner,
            true,
            0,
        );
        for (offset, value, code) in [
            (0, 0, 7004),
            (8, 2, 7005),
            (9, 5, 7006),
            (10, 0, 7007),
            (12, 0, 6103),
            (44, 0, 6103),
            (185, 255, 7008),
        ] {
            let mut response = engine_response();
            response[offset] = value;
            let mut backend = FakeCpi::new(Behavior::Replace(expected.engine_program, response));
            let error = invoke_engine_with::<ClaimCreatorFees>(
                &mut backend,
                &instruction,
                core::slice::from_ref(&target),
                &[],
                &expected,
            )
            .unwrap_err();
            assert_eq!(
                error,
                RuntimeError::Coordinator(CoordinatorError::try_from(code).unwrap())
            );
            assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
        }
        let mut trailing = engine_response();
        trailing.push(0);
        for (behavior, code) in [
            (Behavior::Clear, 7002),
            (Behavior::Retain, 7003),
            (Behavior::Replace(expected.engine_program, trailing), 7007),
        ] {
            let mut backend = FakeCpi::new(behavior);
            assert_eq!(
                invoke_engine_with::<ClaimCreatorFees>(
                    &mut backend,
                    &instruction,
                    core::slice::from_ref(&target),
                    &[],
                    &expected
                )
                .unwrap_err(),
                RuntimeError::Coordinator(CoordinatorError::try_from(code).unwrap())
            );
        }
        for code in [6000, 6501, 6704, u32::MAX] {
            let mut backend = FakeCpi::new(Behavior::Custom(code));
            assert_eq!(
                invoke_engine_with::<ClaimCreatorFees>(
                    &mut backend,
                    &instruction,
                    core::slice::from_ref(&target),
                    &[],
                    &expected
                )
                .unwrap_err(),
                RuntimeError::Program(ProgramError::Custom(code))
            );
            assert_eq!(backend.calls, ["sentinel", "invoke"]);
        }
    }

    #[test]
    fn engine_cpi_requires_fresh_expected_program_response_and_forwards_seeds() {
        let expected = expected_engine();
        let instruction = Instruction {
            program_id: expected.engine_program,
            accounts: Vec::new(),
            data: EngineInstruction::ClaimCreatorFees {}.encode().unwrap(),
        };
        let owner = Pubkey::default();
        let mut lamports = 0;
        let mut data = [];
        let target = AccountInfo::new(
            &expected.engine_program,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            true,
            0,
        );
        for (behavior, error) in [
            (
                Behavior::Retain,
                Some(RuntimeError::Coordinator(
                    sovereign_protocol_abi::errors::CoordinatorError::EngineReturnProgramMismatch,
                )),
            ),
            (
                Behavior::Clear,
                Some(RuntimeError::Coordinator(
                    sovereign_protocol_abi::errors::CoordinatorError::EngineReturnMissing,
                )),
            ),
            (
                Behavior::Replace(owner, engine_response()),
                Some(RuntimeError::Coordinator(
                    sovereign_protocol_abi::errors::CoordinatorError::EngineReturnProgramMismatch,
                )),
            ),
            (
                Behavior::Fail,
                Some(RuntimeError::Program(ProgramError::InvalidArgument)),
            ),
            (
                Behavior::Replace(expected.engine_program, engine_response()),
                None,
            ),
        ] {
            let mut backend = FakeCpi::new(behavior);
            let result = invoke_engine_with::<ClaimCreatorFees>(
                &mut backend,
                &instruction,
                core::slice::from_ref(&target),
                &[&[b"sovereign", &[255]]],
                &expected,
            );
            assert_eq!(result.as_ref().err(), error.as_ref());
            if let Ok(payload) = result {
                assert_eq!(payload.amount_claimed, 7);
            }
            assert!(backend.received_signer_seeds);
            if matches!(error, Some(RuntimeError::Program(_))) {
                assert_eq!(backend.calls, ["sentinel", "invoke"]);
            } else {
                assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
            }
        }
    }

    #[test]
    fn engine_cpi_rejects_wrong_target_and_operation_before_invoking() {
        let expected = expected_engine();
        let mut instruction = Instruction {
            program_id: Pubkey::default(),
            accounts: Vec::new(),
            data: Vec::new(),
        };
        let owner = Pubkey::default();
        let mut lamports = 0;
        let mut data = [];
        let mut target = AccountInfo::new(
            &expected.engine_program,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            true,
            0,
        );
        let mut backend = FakeCpi::new(Behavior::Retain);
        assert_eq!(
            invoke_engine_with::<ClaimCreatorFees>(
                &mut backend,
                &instruction,
                &[target.clone()],
                &[],
                &expected
            )
            .err(),
            Some(RuntimeError::WrongProgram)
        );
        instruction.program_id = expected.engine_program;
        assert_eq!(
            invoke_engine_with::<ClaimCreatorFees>(&mut backend, &instruction, &[], &[], &expected)
                .err(),
            Some(RuntimeError::WrongProgram)
        );
        target.executable = false;
        assert_eq!(
            invoke_engine_with::<ClaimCreatorFees>(
                &mut backend,
                &instruction,
                &[target.clone()],
                &[],
                &expected
            )
            .err(),
            Some(RuntimeError::WrongProgram)
        );
        target.executable = true;
        instruction.data = EngineInstruction::DrainPool {}.encode().unwrap();
        assert_eq!(
            invoke_engine_with::<ClaimCreatorFees>(
                &mut backend,
                &instruction,
                &[target.clone()],
                &[],
                &expected
            )
            .err(),
            Some(RuntimeError::OperationMismatch)
        );
        assert!(backend.calls.is_empty());
        instruction.data = EngineInstruction::ClaimCreatorFees {}.encode().unwrap();
        assert_eq!(
            invoke_engine_checked::<ClaimCreatorFees>(&instruction, &[target], &[], &expected)
                .err(),
            Some(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EngineReturnMissing
            ))
        );
    }

    #[test]
    fn verifier_cpi_uses_no_signer_seeds_and_checks_response_slot() {
        let program = Pubkey::new_from_array([1; 32]);
        let expected = VerifierIdentity {
            verifier_program: program.to_bytes(),
            mint: [2; 32],
            launcher_program: [3; 32],
            verifier_version: 1,
        };
        let instruction = Instruction {
            program_id: program,
            accounts: Vec::new(),
            data: VerifierInstruction::VerifyToken {
                launcher_program: expected.launcher_program,
                verifier_version: 1,
                approval_metadata_hash: [4; 32],
            }
            .encode()
            .unwrap(),
        };
        let owner = Pubkey::default();
        let mut lamports = 0;
        let mut data = [];
        let target = AccountInfo::new(
            &program,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            true,
            0,
        );
        let mut proof = VerifierProof {
            verified: true,
            mint: [2; 32],
            launcher_program: [3; 32],
            verifier_program: program.to_bytes(),
            verifier_version: 1,
            proof_type: 1,
            canonical_origin_account: [4; 32],
            proof_hash: [5; 32],
            verification_slot: 7,
        };
        for (runtime_slot, slot) in [
            (7, 6),
            (7, 7),
            (7, 8),
            (42, 7),
            (42, 42),
            (0, 0),
            (0, u64::MAX),
            (u64::MAX, u64::MAX),
            (u64::MAX, 0),
        ] {
            proof.verification_slot = slot;
            let mut backend = FakeCpi::new(Behavior::Replace(
                program,
                encode_verifier_return(&proof).unwrap(),
            ));
            backend.slot = Ok(runtime_slot);
            let result = invoke_verifier_with(
                &mut backend,
                &instruction,
                core::slice::from_ref(&target),
                &expected,
            );
            assert_eq!(result.is_ok(), slot == runtime_slot);
            if slot != runtime_slot {
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Return(ReturnError::VerificationSlotMismatch))
                );
            }
            assert!(!backend.received_signer_seeds);
            assert_eq!(backend.calls, ["clock", "sentinel", "invoke", "read"]);
        }
        let mut backend = FakeCpi::new(Behavior::Retain);
        backend.slot = Err(RuntimeError::Program(ProgramError::UnsupportedSysvar));
        assert_eq!(
            invoke_verifier_with(
                &mut backend,
                &instruction,
                core::slice::from_ref(&target),
                &expected
            )
            .err(),
            Some(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
        assert_eq!(backend.calls, ["clock"]);
        assert_eq!(
            invoke_verifier_checked(&instruction, core::slice::from_ref(&target), &expected).err(),
            Some(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
    }
}
