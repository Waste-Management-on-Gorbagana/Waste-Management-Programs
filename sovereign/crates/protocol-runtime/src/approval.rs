use alloc::{vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{ApprovedToken, LauncherVerifier, ProtocolState, VettedLauncher},
    encode_account,
    errors::CoordinatorError,
    events::{
        ApprovedTokenChanged, LauncherVerifierChanged, ProtocolEventHeader, VettedLauncherChanged,
    },
    instructions::{CoordinatorInstruction, VerifierInstruction},
    pda::{CanonicalPda, CoordinatorPda, TOKEN_2022_PROGRAM},
    primitives::OptionalPubkey,
    return_data::{ReturnError, VerifierProof},
    AccountLayout,
};

use crate::{
    account_snapshot::Snapshot, cpi::VerifierIdentity, dispatch::ProgramIds, RuntimeError,
};

fn error(error: CoordinatorError) -> RuntimeError {
    RuntimeError::Coordinator(error)
}

pub(crate) struct Expected {
    key: Pubkey,
    signer: bool,
    writable: bool,
    pub(crate) state: Snapshot,
}

impl Expected {
    pub(crate) fn read(accounts: &[AccountInfo<'_>]) -> Result<Vec<Self>, RuntimeError> {
        // Fallible collect grows repeatedly; the SBF bump allocator cannot reclaim that storage.
        let mut expected = Vec::with_capacity(accounts.len());
        for account in accounts {
            expected.push(Self {
                key: *account.key,
                signer: account.is_signer,
                writable: account.is_writable,
                state: Snapshot::read(account)?,
            });
        }
        Ok(expected)
    }

    pub(crate) fn verify(
        expected: &[Self],
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        Self::verify_by(expected, accounts, |_, state, account| {
            state.matches(account)
        })
    }

    #[cfg(feature = "creation-eligibility")]
    pub(crate) fn verify_with_locked_data(
        expected: &[Self],
        accounts: &[AccountInfo<'_>],
        locked: &[(usize, &crate::account_snapshot::DataReadLock<'_>)],
    ) -> Result<(), RuntimeError> {
        Self::verify_by(expected, accounts, |index, state, account| {
            if let Some((_, lock)) = locked.iter().find(|(role, _)| *role == index) {
                state.matches_locked(account, lock)
            } else {
                state.matches(account)
            }
        })
    }

    fn verify_by(
        expected: &[Self],
        accounts: &[AccountInfo<'_>],
        mut matches: impl FnMut(usize, &Snapshot, &AccountInfo<'_>) -> Result<bool, RuntimeError>,
    ) -> Result<(), RuntimeError> {
        if expected.len() != accounts.len() {
            return Err(error(CoordinatorError::InvalidAccountRelationship));
        }
        for (index, (expected, account)) in expected.iter().zip(accounts).enumerate() {
            if expected.key != *account.key
                || expected.signer != account.is_signer
                || expected.writable != account.is_writable
                || !matches(index, &expected.state, account)?
            {
                return Err(error(CoordinatorError::InvalidAccountRelationship));
            }
        }
        Ok(())
    }
}

pub(crate) struct Change {
    pub(crate) record_role: usize,
    pub(crate) create: bool,
    pub(crate) record: Vec<u8>,
    pub(crate) seeds: Vec<Vec<u8>>,
    pub(crate) event: Vec<u8>,
}

pub fn process(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    process_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        crate::cpi::invoke_verifier_checked,
    )
}

#[cfg(feature = "production-registry")]
pub fn process_production(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| error(CoordinatorError::InvalidInstructionData))?;
    validate_production_registry(ids, accounts, &instruction)?;
    process(executing_program, ids, accounts, data)
}

#[cfg(feature = "production-registry")]
fn validate_production_registry(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    instruction: &CoordinatorInstruction,
) -> Result<(), RuntimeError> {
    let verifier_id = crate::creation_eligibility::validate_production_ids(ids)?;
    let minimum = match instruction {
        CoordinatorInstruction::SetVettedLauncher { .. } => 8,
        CoordinatorInstruction::SetLauncherVerifier { .. }
        | CoordinatorInstruction::SetApprovedToken { .. } => 11,
        _ => return Err(RuntimeError::OperationMismatch),
    };
    if accounts.len() < minimum {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let launcher_id = dumpster_graduation::LAUNCHER.to_bytes();
    let mismatch = || error(CoordinatorError::ProofIdentityMismatch);
    match instruction {
        CoordinatorInstruction::SetVettedLauncher { .. } => {
            if accounts[3].key.to_bytes() != launcher_id {
                return Err(mismatch());
            }
        }
        CoordinatorInstruction::SetLauncherVerifier {
            verifier_version,
            active,
            approval_metadata_hash,
        } => {
            let launcher: VettedLauncher =
                crate::decode_runtime_account(&accounts[3], accounts[3].key, &ids.coordinator)?;
            if launcher.launcher_program != launcher_id
                || accounts[4].key != &verifier_id
                || *verifier_version != sovereign_protocol_abi::dumpster::VERSION
                || (*active
                    && *approval_metadata_hash
                        != sovereign_protocol_abi::dumpster::production_policy_hash(
                            &dumpster_graduation::policy_hash(),
                        ))
            {
                return Err(mismatch());
            }
        }
        CoordinatorInstruction::SetApprovedToken { activate, .. } => {
            let launcher: VettedLauncher =
                crate::decode_runtime_account(&accounts[4], accounts[4].key, &ids.coordinator)?;
            let verifier: LauncherVerifier =
                crate::decode_runtime_account(&accounts[5], accounts[5].key, &ids.coordinator)?;
            if launcher.launcher_program != launcher_id
                || verifier.launcher_program != launcher_id
                || verifier.verifier_program != verifier_id.to_bytes()
                || verifier.verifier_version != sovereign_protocol_abi::dumpster::VERSION
                || accounts[6].key != &verifier_id
                || (*activate
                    && verifier.approval_metadata_hash
                        != sovereign_protocol_abi::dumpster::production_policy_hash(
                            &dumpster_graduation::policy_hash(),
                        ))
            {
                return Err(mismatch());
            }
        }
        _ => return Err(RuntimeError::OperationMismatch),
    }
    Ok(())
}

fn process_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    read_context: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
    mut verify: impl FnMut(
        &Instruction,
        &[AccountInfo<'info>],
        &VerifierIdentity,
    ) -> Result<VerifierProof, RuntimeError>,
) -> Result<(), RuntimeError> {
    if executing_program != &ids.coordinator
        || ids.coordinator == ids.engine
        || ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
    {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| error(CoordinatorError::InvalidInstructionData))?;
    let (protocol_role, count) = match instruction {
        CoordinatorInstruction::SetVettedLauncher { .. } => (2, 8),
        CoordinatorInstruction::SetLauncherVerifier { .. } => (2, 11),
        CoordinatorInstruction::SetApprovedToken { .. } => (1, 11),
        _ => return Err(RuntimeError::OperationMismatch),
    };
    if accounts.len() < count
        || (accounts.len() != count
            && !matches!(
                instruction,
                CoordinatorInstruction::SetApprovedToken { activate: true, .. }
            ))
    {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let coordinator = ids.coordinator.to_bytes();
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let mut protocol: ProtocolState =
        load(&accounts[protocol_role], &protocol_pda, &ids.coordinator)?;
    check_bump(protocol.bump, &protocol_pda)?;
    if protocol_role == 2 && accounts[1].key.to_bytes() != protocol.authority {
        return Err(error(CoordinatorError::UnauthorizedAuthority));
    }
    if accounts[0].owner != &solana_system_interface::program::ID
        || !accounts[0]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(error(CoordinatorError::InvalidOwner));
    }
    let (rent, clock) = read_context()?;
    protocol.protocol_event_sequence = protocol
        .protocol_event_sequence
        .checked_add(1)
        .ok_or(error(CoordinatorError::EventSequenceOverflow))?;
    let header = ProtocolEventHeader {
        event_version: 1,
        protocol_state: protocol_pda.address,
        sequence: protocol.protocol_event_sequence,
        slot: clock.slot,
        unix_timestamp: clock.unix_timestamp,
    };
    let change = match instruction {
        CoordinatorInstruction::SetVettedLauncher {
            active,
            approval_metadata_hash,
        } => prepare_launcher(
            ids,
            accounts,
            &instruction,
            header,
            active,
            approval_metadata_hash,
        )?,
        CoordinatorInstruction::SetLauncherVerifier {
            verifier_version,
            active,
            approval_metadata_hash,
        } => prepare_verifier(
            ids,
            accounts,
            &instruction,
            header,
            verifier_version,
            active,
            approval_metadata_hash,
        )?,
        CoordinatorInstruction::SetApprovedToken {
            activate,
            expected_generation,
        } => prepare_token(
            ids,
            accounts,
            &instruction,
            &protocol,
            header,
            activate,
            expected_generation,
            &mut verify,
        )?,
        _ => return Err(RuntimeError::OperationMismatch),
    };
    commit_change(
        ids,
        accounts,
        protocol_role,
        &protocol,
        change,
        &rent,
        invoke,
    )
}

pub(crate) fn commit_change<'info>(
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    protocol_role: usize,
    protocol: &ProtocolState,
    change: Change,
    rent: &Rent,
    mut invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> Result<(), RuntimeError> {
    let coordinator = ids.coordinator.to_bytes();
    let protocol_bytes = encode_account(protocol).map_err(RuntimeError::Abi)?;
    let mut expected = Expected::read(accounts)?;
    let target = change.record_role;
    let address = *accounts[target].key;
    let seeds: Vec<&[u8]> = change.seeds.iter().map(Vec::as_slice).collect();
    if change.create {
        let top_up = rent
            .minimum_balance(change.record.len())
            .max(1)
            .saturating_sub(expected[target].state.lamports);
        let payer_balance = expected[0]
            .state
            .lamports
            .checked_sub(top_up)
            .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
        if top_up != 0 {
            let payer = *accounts[0].key;
            for account in &mut expected {
                if account.key == payer {
                    account.state.lamports = payer_balance;
                }
            }
            expected[target].state.lamports += top_up;
            invoke(
                &solana_system_interface::instruction::transfer(&payer, &address, top_up),
                accounts,
                &[],
            )
            .map_err(RuntimeError::Program)?;
            Expected::verify(&expected, accounts)?;
        }
        expected[target].state = expected[target]
            .state
            .with_data(&vec![0; change.record.len()]);
        invoke(
            &solana_system_interface::instruction::allocate(&address, change.record.len() as u64),
            accounts,
            &[&seeds],
        )
        .map_err(RuntimeError::Program)?;
        Expected::verify(&expected, accounts)?;
        expected[target].state.owner = ids.coordinator;
        invoke(
            &solana_system_interface::instruction::assign(&address, &ids.coordinator),
            accounts,
            &[&seeds],
        )
        .map_err(RuntimeError::Program)?;
        Expected::verify(&expected, accounts)?;
    }
    {
        let mut record = accounts[target]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        let mut state = accounts[protocol_role]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if record.len() != change.record.len() || state.len() != protocol_bytes.len() {
            return Err(error(CoordinatorError::InvalidAccountLength));
        }
        record.copy_from_slice(&change.record);
        state.copy_from_slice(&protocol_bytes);
    }
    expected[target].state = expected[target].state.with_data(&change.record);
    expected[protocol_role].state = expected[protocol_role].state.with_data(&protocol_bytes);
    let event = CoordinatorPda::EventAuthority
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    invoke(
        &Instruction {
            program_id: ids.coordinator,
            accounts: vec![AccountMeta::new_readonly(
                Pubkey::new_from_array(event.address),
                true,
            )],
            data: change.event,
        },
        accounts,
        &[&[b"__event_authority", &[event.bump]]],
    )
    .map_err(RuntimeError::Program)?;
    Expected::verify(&expected, accounts)
}

fn load<T: AccountLayout>(
    account: &AccountInfo<'_>,
    pda: &CanonicalPda,
    owner: &Pubkey,
) -> Result<T, RuntimeError> {
    crate::decode_runtime_account(account, &Pubkey::new_from_array(pda.address), owner)
}

fn check_bump(bump: u8, pda: &CanonicalPda) -> Result<(), RuntimeError> {
    if bump != pda.bump {
        return Err(error(CoordinatorError::InvalidPda));
    }
    Ok(())
}

fn absent(account: &AccountInfo<'_>) -> Result<bool, RuntimeError> {
    Ok(account.owner == &solana_system_interface::program::ID
        && !account.executable
        && account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty())
}

fn metas(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    instruction: &CoordinatorInstruction,
    mut expected: Vec<[u8; 32]>,
) -> Result<(), RuntimeError> {
    let count = instruction.account_schema().declared.len();
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    expected[count - 3] = solana_system_interface::program::ID.to_bytes();
    expected[count - 2] = event.address;
    expected[count - 1] = ids.coordinator.to_bytes();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)
}

fn addresses(accounts: &[AccountInfo<'_>]) -> Vec<[u8; 32]> {
    accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect()
}

#[inline(never)]
fn prepare_launcher(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    instruction: &CoordinatorInstruction,
    header: ProtocolEventHeader,
    active: bool,
    metadata: [u8; 32],
) -> Result<Change, RuntimeError> {
    let launcher = accounts[3].key.to_bytes();
    let pda = CoordinatorPda::VettedLauncher {
        launcher_program: &launcher,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let mut expected = addresses(accounts);
    expected[4] = pda.address;
    metas(ids, accounts, instruction, expected)?;
    let create = absent(&accounts[4])?;
    if create && !active {
        return Err(error(CoordinatorError::LauncherNotVetted));
    }
    let mut record = if create {
        VettedLauncher {
            account_version: 1,
            bump: pda.bump,
            active: false,
            launcher_program: launcher,
            approval_slot: 0,
            approval_timestamp: 0,
            approval_metadata_hash: [0; 32],
            rent_refund_recipient: accounts[0].key.to_bytes(),
        }
    } else {
        let record: VettedLauncher = load(&accounts[4], &pda, &ids.coordinator)?;
        check_bump(record.bump, &pda)?;
        if record.launcher_program != launcher {
            return Err(error(CoordinatorError::ProofIdentityMismatch));
        }
        record
    };
    let previous_active = record.active;
    record.active = active;
    record.approval_slot = header.slot;
    record.approval_timestamp = header.unix_timestamp;
    record.approval_metadata_hash = metadata;
    let event = VettedLauncherChanged {
        header,
        authority: accounts[1].key.to_bytes(),
        launcher_program: launcher,
        previous_active,
        new_active: active,
        approval_metadata_hash: metadata,
        rent_refund_recipient: record.rent_refund_recipient,
    }
    .encode_cpi()
    .map_err(RuntimeError::Abi)?;
    Ok(Change {
        record_role: 4,
        create,
        record: encode_account(&record).map_err(RuntimeError::Abi)?,
        seeds: vec![
            b"vetted_launcher".to_vec(),
            launcher.to_vec(),
            vec![pda.bump],
        ],
        event,
    })
}

#[inline(never)]
fn prepare_verifier(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    instruction: &CoordinatorInstruction,
    header: ProtocolEventHeader,
    version: u32,
    active: bool,
    metadata: [u8; 32],
) -> Result<Change, RuntimeError> {
    let launcher: VettedLauncher =
        crate::decode_runtime_account(&accounts[3], accounts[3].key, &ids.coordinator)?;
    let launcher_pda = CoordinatorPda::VettedLauncher {
        launcher_program: &launcher.launcher_program,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?;
    check_bump(launcher.bump, &launcher_pda)?;
    let verifier = accounts[4].key.to_bytes();
    let pda = CoordinatorPda::LauncherVerifier {
        launcher_program: &launcher.launcher_program,
        verifier_program: &verifier,
        verifier_version: version,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let program_data = solana_loader_v3_interface::get_program_data_address(accounts[4].key);
    let mut expected = addresses(accounts);
    expected[3] = launcher_pda.address;
    expected[5] = program_data.to_bytes();
    expected[6] = solana_sdk_ids::bpf_loader_upgradeable::ID.to_bytes();
    expected[7] = pda.address;
    metas(ids, accounts, instruction, expected)?;
    let create = absent(&accounts[7])?;
    let mut record = if create {
        if !active {
            return Err(error(CoordinatorError::VerifierNotRegistered));
        }
        if !launcher.active {
            return Err(error(CoordinatorError::LauncherInactive));
        }
        crate::initialization::validate_immutable_core(&accounts[4], &accounts[5]).map_err(
            |err| {
                if err == error(CoordinatorError::CoreProgramNotImmutable) {
                    error(CoordinatorError::VerifierNotImmutable)
                } else {
                    err
                }
            },
        )?;
        LauncherVerifier {
            account_version: 1,
            bump: pda.bump,
            active: true,
            supported_loader: 0,
            launcher_program: launcher.launcher_program,
            verifier_program: verifier,
            program_data_address: program_data.to_bytes(),
            verifier_version: version,
            registration_slot: header.slot,
            approval_metadata_hash: metadata,
            rent_refund_recipient: accounts[0].key.to_bytes(),
        }
    } else {
        let mut record: LauncherVerifier = load(&accounts[7], &pda, &ids.coordinator)?;
        check_bump(record.bump, &pda)?;
        if record.launcher_program != launcher.launcher_program
            || record.verifier_program != verifier
            || record.verifier_version != version
            || record.program_data_address != program_data.to_bytes()
            || record.supported_loader != 0
        {
            return Err(error(CoordinatorError::ProofIdentityMismatch));
        }
        if active {
            return Err(error(if record.active {
                CoordinatorError::VerifierVersionExists
            } else {
                CoordinatorError::VerifierReactivationForbidden
            }));
        }
        if !record.active {
            return Err(error(CoordinatorError::VerifierInactive));
        }
        record.active = false;
        record
    };
    record.active = active;
    let event = LauncherVerifierChanged {
        header,
        authority: accounts[1].key.to_bytes(),
        launcher_program: record.launcher_program,
        launcher_verifier: pda.address,
        verifier_program: verifier,
        verifier_version: version,
        supported_loader: record.supported_loader,
        program_data_address: record.program_data_address,
        registration_slot: record.registration_slot,
        previous_active: !create,
        new_active: active,
        approval_metadata_hash: record.approval_metadata_hash,
        rent_refund_recipient: record.rent_refund_recipient,
    }
    .encode_cpi()
    .map_err(RuntimeError::Abi)?;
    Ok(Change {
        record_role: 7,
        create,
        record: encode_account(&record).map_err(RuntimeError::Abi)?,
        seeds: vec![
            b"launcher_verifier".to_vec(),
            record.launcher_program.to_vec(),
            verifier.to_vec(),
            version.to_le_bytes().to_vec(),
            vec![pda.bump],
        ],
        event,
    })
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn prepare_token<'info>(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    instruction: &CoordinatorInstruction,
    protocol: &ProtocolState,
    header: ProtocolEventHeader,
    activate: bool,
    generation: u64,
    verify: &mut impl FnMut(
        &Instruction,
        &[AccountInfo<'info>],
        &VerifierIdentity,
    ) -> Result<VerifierProof, RuntimeError>,
) -> Result<Change, RuntimeError> {
    let mint = accounts[2].key.to_bytes();
    let pda = CoordinatorPda::ApprovedToken { mint: &mint }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let launcher: VettedLauncher =
        crate::decode_runtime_account(&accounts[4], accounts[4].key, &ids.coordinator)?;
    let verifier: LauncherVerifier =
        crate::decode_runtime_account(&accounts[5], accounts[5].key, &ids.coordinator)?;
    let launcher_pda = CoordinatorPda::VettedLauncher {
        launcher_program: &launcher.launcher_program,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let verifier_pda = CoordinatorPda::LauncherVerifier {
        launcher_program: &launcher.launcher_program,
        verifier_program: &verifier.verifier_program,
        verifier_version: verifier.verifier_version,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?;
    check_bump(launcher.bump, &launcher_pda)?;
    check_bump(verifier.bump, &verifier_pda)?;
    if verifier.launcher_program != launcher.launcher_program
        || verifier.supported_loader != 0
        || verifier.program_data_address
            != solana_loader_v3_interface::get_program_data_address(&Pubkey::new_from_array(
                verifier.verifier_program,
            ))
            .to_bytes()
    {
        return Err(error(CoordinatorError::ProofIdentityMismatch));
    }
    let mut expected = addresses(accounts);
    expected[4] = launcher_pda.address;
    expected[5] = verifier_pda.address;
    expected[6] = verifier.verifier_program;
    expected[7] = pda.address;
    metas(ids, accounts, instruction, expected)?;
    let create = absent(&accounts[7])?;
    let mut record = if create {
        if !activate {
            return Err(error(CoordinatorError::TokenNotApproved));
        }
        if generation != 0 {
            return Err(error(CoordinatorError::ApprovalGenerationMismatch));
        }
        let none = optional(None);
        ApprovedToken {
            account_version: 1,
            bump: pda.bump,
            active: false,
            token_decimals: 0,
            mint,
            token_program: accounts[3].key.to_bytes(),
            vetted_launcher: launcher_pda.address,
            launcher_program: launcher.launcher_program,
            launcher_verifier: verifier_pda.address,
            verifier_program: verifier.verifier_program,
            canonical_origin_account: [0; 32],
            rent_refund_recipient: accounts[0].key.to_bytes(),
            mint_authority: none,
            freeze_authority: none,
            transfer_fee_config_authority: none,
            withdraw_withheld_authority: none,
            verifier_version: verifier.verifier_version,
            approval_generation: 0,
            proof_type: 0,
            proof_hash: [0; 32],
            verification_slot: 0,
            approval_timestamp: 0,
            current_fee_epoch: 0,
            current_maximum_fee: 0,
            current_fee_bps: 0,
            next_fee_epoch: 0,
            next_maximum_fee: 0,
            next_fee_bps: 0,
            extension_snapshot_hash: [0; 32],
            token_policy_version: 0,
        }
    } else {
        let record: ApprovedToken = load(&accounts[7], &pda, &ids.coordinator)?;
        check_bump(record.bump, &pda)?;
        if accounts[0].key.to_bytes() != protocol.authority {
            return Err(error(CoordinatorError::UnauthorizedAuthority));
        }
        if record.approval_generation != generation {
            return Err(error(CoordinatorError::ApprovalGenerationMismatch));
        }
        if record.mint != mint || record.token_program != accounts[3].key.to_bytes() {
            return Err(error(CoordinatorError::ProofIdentityMismatch));
        }
        if !activate
            && (record.vetted_launcher != launcher_pda.address
                || record.launcher_program != launcher.launcher_program
                || record.launcher_verifier != verifier_pda.address
                || record.verifier_program != verifier.verifier_program
                || record.verifier_version != verifier.verifier_version)
        {
            return Err(error(CoordinatorError::ProofIdentityMismatch));
        }
        if record.active == activate {
            return Err(error(if activate {
                CoordinatorError::FreshProofRequired
            } else {
                CoordinatorError::TokenApprovalInactive
            }));
        }
        record
    };
    let previous_active = record.active;
    if activate {
        if !launcher.active {
            return Err(error(CoordinatorError::LauncherInactive));
        }
        if !verifier.active {
            return Err(error(CoordinatorError::VerifierInactive));
        }
        record.approval_generation = record
            .approval_generation
            .checked_add(1)
            .ok_or(error(CoordinatorError::ArithmeticOverflow))?;
        snapshot_mint(&mut record, protocol, &accounts[2], accounts[3].key)?;
        let before = Expected::read(accounts)?;
        let proof = verify(
            &Instruction {
                program_id: *accounts[6].key,
                accounts: core::iter::once(&accounts[2])
                    .chain(accounts[11..].iter())
                    .map(|account| AccountMeta::new_readonly(*account.key, false))
                    .collect(),
                data: VerifierInstruction::VerifyToken {
                    launcher_program: launcher.launcher_program,
                    verifier_version: verifier.verifier_version,
                    approval_metadata_hash: verifier.approval_metadata_hash,
                }
                .encode()
                .map_err(RuntimeError::Abi)?,
            },
            accounts,
            &VerifierIdentity {
                verifier_program: verifier.verifier_program,
                mint,
                launcher_program: launcher.launcher_program,
                verifier_version: verifier.verifier_version,
            },
        )
        .map_err(proof_error)?;
        Expected::verify(&before, accounts)?;
        if proof.verification_slot != header.slot {
            return Err(error(CoordinatorError::InvalidProofReturnData));
        }
        record.vetted_launcher = launcher_pda.address;
        record.launcher_program = launcher.launcher_program;
        record.launcher_verifier = verifier_pda.address;
        record.verifier_program = verifier.verifier_program;
        record.verifier_version = verifier.verifier_version;
        record.canonical_origin_account = proof.canonical_origin_account;
        record.proof_type = proof.proof_type;
        record.proof_hash = proof.proof_hash;
        record.verification_slot = proof.verification_slot;
        record.approval_timestamp = header.unix_timestamp;
    }
    record.active = activate;
    let event = token_event(header, accounts[0].key.to_bytes(), previous_active, &record)
        .encode_cpi()
        .map_err(RuntimeError::Abi)?;
    Ok(Change {
        record_role: 7,
        create,
        record: encode_account(&record).map_err(RuntimeError::Abi)?,
        seeds: vec![b"approved_token".to_vec(), mint.to_vec(), vec![pda.bump]],
        event,
    })
}

fn optional(value: Option<Pubkey>) -> OptionalPubkey {
    OptionalPubkey {
        present: value.is_some(),
        key: value.unwrap_or_default().to_bytes(),
    }
}

fn snapshot_mint(
    record: &mut ApprovedToken,
    protocol: &ProtocolState,
    account: &AccountInfo<'_>,
    token_program: &Pubkey,
) -> Result<(), RuntimeError> {
    let mint = crate::mint::load_policy_mint(protocol, account, token_program)?;
    record.token_decimals = mint.base.decimals;
    record.mint_authority = optional(mint.base.mint_authority.into());
    record.freeze_authority = optional(mint.base.freeze_authority.into());
    record.transfer_fee_config_authority = optional(None);
    record.withdraw_withheld_authority = optional(None);
    record.current_fee_epoch = 0;
    record.current_maximum_fee = 0;
    record.current_fee_bps = 0;
    record.next_fee_epoch = 0;
    record.next_maximum_fee = 0;
    record.next_fee_bps = 0;
    if let Some(config) = mint.transfer_fee_config {
        record.transfer_fee_config_authority =
            optional(config.transfer_fee_config_authority.into());
        record.withdraw_withheld_authority = optional(config.withdraw_withheld_authority.into());
        record.current_fee_epoch = config.older_transfer_fee.epoch.into();
        record.current_maximum_fee = config.older_transfer_fee.maximum_fee.into();
        record.current_fee_bps = config.older_transfer_fee.transfer_fee_basis_points.into();
        record.next_fee_epoch = config.newer_transfer_fee.epoch.into();
        record.next_maximum_fee = config.newer_transfer_fee.maximum_fee.into();
        record.next_fee_bps = config.newer_transfer_fee.transfer_fee_basis_points.into();
    }
    let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
    let extension_bytes = if *token_program == TOKEN_2022_PROGRAM {
        // Include TLV type/length headers and values, not the mutable base mint supply.
        if data.len() > 166 {
            &data[166..]
        } else {
            &[]
        }
    } else {
        &[]
    };
    record.extension_snapshot_hash = solana_sha256_hasher::hash(extension_bytes).to_bytes();
    record.token_policy_version = protocol.token_policy_version;
    Ok(())
}

fn proof_error(err: RuntimeError) -> RuntimeError {
    match err {
        RuntimeError::Return(ReturnError::ProgramMismatch) => {
            error(CoordinatorError::VerifierReturnProgramMismatch)
        }
        RuntimeError::Return(ReturnError::IdentityMismatch) => {
            error(CoordinatorError::ProofIdentityMismatch)
        }
        RuntimeError::Return(ReturnError::ProofRejected) => error(CoordinatorError::ProofRejected),
        RuntimeError::Return(_) => error(CoordinatorError::InvalidProofReturnData),
        other => other,
    }
}

fn token_event(
    header: ProtocolEventHeader,
    actor: [u8; 32],
    previous_active: bool,
    r: &ApprovedToken,
) -> ApprovedTokenChanged {
    ApprovedTokenChanged {
        header,
        actor,
        mint: r.mint,
        token_program: r.token_program,
        token_decimals: r.token_decimals,
        launcher_program: r.launcher_program,
        launcher_verifier: r.launcher_verifier,
        verifier_program: r.verifier_program,
        verifier_version: r.verifier_version,
        approval_generation: r.approval_generation,
        proof_type: r.proof_type,
        canonical_origin_account: r.canonical_origin_account,
        proof_hash: r.proof_hash,
        verification_slot: r.verification_slot,
        previous_active,
        new_active: r.active,
        approval_timestamp: r.approval_timestamp,
        mint_authority: r.mint_authority,
        freeze_authority: r.freeze_authority,
        transfer_fee_config_authority: r.transfer_fee_config_authority,
        withdraw_withheld_authority: r.withdraw_withheld_authority,
        current_fee_epoch: r.current_fee_epoch,
        current_maximum_fee: r.current_maximum_fee,
        current_fee_bps: r.current_fee_bps,
        next_fee_epoch: r.next_fee_epoch,
        next_maximum_fee: r.next_maximum_fee,
        next_fee_bps: r.next_fee_bps,
        extension_snapshot_hash: r.extension_snapshot_hash,
        token_policy_version: r.token_policy_version,
        rent_refund_recipient: r.rent_refund_recipient,
    }
}

#[cfg(any(feature = "approval-sbf-fixture", feature = "production-registry"))]
pub(crate) fn is_registry_event(data: &[u8]) -> bool {
    [
        "VettedLauncherChanged",
        "LauncherVerifierChanged",
        "ApprovedTokenChanged",
    ]
    .iter()
    .any(|name| data.get(8..16) == Some(&sovereign_protocol_abi::discriminator("event", name)))
}

pub fn process_event(
    program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(program, &ids.coordinator, accounts)?;
    let discriminator = data.get(8..16);
    if discriminator
        == Some(&sovereign_protocol_abi::discriminator(
            "event",
            "VettedLauncherChanged",
        ))
    {
        VettedLauncherChanged::decode_cpi(data).map_err(RuntimeError::Abi)?;
    } else if discriminator
        == Some(&sovereign_protocol_abi::discriminator(
            "event",
            "LauncherVerifierChanged",
        ))
    {
        LauncherVerifierChanged::decode_cpi(data).map_err(RuntimeError::Abi)?;
    } else {
        ApprovedTokenChanged::decode_cpi(data).map_err(RuntimeError::Abi)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
