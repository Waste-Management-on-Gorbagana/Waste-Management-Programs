//! Admin decision preflight and atomic commit. Mutation dispatch requires an explicit feature.

use alloc::vec;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramResult;
use solana_pubkey::Pubkey;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::ProtocolState,
    admin_approval::{
        address, AdminTokenDecisionV1, SetAdminTokenDecisionV1, COMMIT_ACCOUNT_COUNT, SEED,
    },
    encode_account,
    errors::CoordinatorError,
    events::{AdminTokenDecisionChangedV1, ProtocolEventHeader},
    pda::{CoordinatorPda, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    AccountLayout,
};

use crate::{decode_runtime_account, dispatch::ProgramIds, mint::ValidatedMint, RuntimeError};

/// Mutation dispatch is restricted to the explicit disposable eligibility SBF fixture.
/// Errors must propagate to the transaction runtime for rollback.
pub fn execute_admin_decision(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    execute_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

#[cfg(feature = "production-admin-eligibility")]
pub fn execute_production_admin_decision(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::creation_eligibility::validate_production_ids(ids)?;
    execute_with_checked(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

fn execute_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    context: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> Result<(), RuntimeError> {
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    execute_with_checked(executing_program, ids, accounts, data, context, invoke)
}

fn execute_with_checked<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    context: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> Result<(), RuntimeError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != COMMIT_ACCOUNT_COUNT {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    for (role, account) in accounts.iter().enumerate() {
        if accounts[..role]
            .iter()
            .any(|other| other.key == account.key)
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if role >= 5
            && (account.is_signer || account.is_writable || account.executable != (role != 6))
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if accounts[5].key != &solana_system_interface::program::ID
        || accounts[6].key.to_bytes() != event.address
        || accounts[7].key != &ids.coordinator
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut rent = None;
    let plan = prepare_with(
        &ids.coordinator,
        AdminDecisionAccounts {
            authority: &accounts[0],
            protocol: &accounts[1],
            mint: &accounts[2],
            token_program: &accounts[3],
            decision: &accounts[4],
        },
        data,
        || {
            let (read_rent, clock) = context()?;
            rent = Some(read_rent);
            Ok(clock)
        },
    )?;
    let rent = rent.ok_or(RuntimeError::AccountRelationship)?;
    let change = crate::approval::Change {
        record_role: 4,
        create: plan.requires_creation(),
        record: encode_account(plan.record()).map_err(RuntimeError::Abi)?,
        seeds: vec![
            SEED.to_vec(),
            plan.record().mint.to_vec(),
            vec![plan.record().bump],
        ],
        event: plan.event().encode_cpi().map_err(RuntimeError::Abi)?,
    };
    crate::approval::commit_change(ids, accounts, 1, plan.protocol(), change, &rent, invoke)
}

pub fn process_event(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    process_event_checked(executing_program, ids, accounts, data)
}

#[cfg(feature = "production-admin-eligibility")]
pub fn process_production_event(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::creation_eligibility::validate_production_ids(ids)?;
    process_event_checked(executing_program, ids, accounts, data)
}

fn process_event_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        &ids.coordinator,
        accounts,
    )?;
    let event = AdminTokenDecisionChangedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    event
        .record
        .validate_encoding()
        .map_err(RuntimeError::Abi)?;
    let protocol = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let decision =
        address(&ids.coordinator.to_bytes(), &event.record.mint).map_err(RuntimeError::Pda)?;
    if event.header.protocol_state != protocol.address
        || event.decision != decision.address
        || event.record.bump != decision.bump
        || event.actor != event.record.authority
        || event.header.slot != event.record.decision_slot
        || event.header.unix_timestamp != event.record.decision_timestamp
        || event.header.sequence == 0
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if event.record.revision == 1 {
        if event.previous_active
            || event.record.approval_generation != u64::from(event.record.active)
        {
            return Err(RuntimeError::AccountRelationship);
        }
    } else if event.previous_active == event.record.active {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

pub struct AdminDecisionAccounts<'a, 'info> {
    pub authority: &'a AccountInfo<'info>,
    pub protocol: &'a AccountInfo<'info>,
    pub mint: &'a AccountInfo<'info>,
    pub token_program: &'a AccountInfo<'info>,
    pub decision: &'a AccountInfo<'info>,
}

#[derive(Debug)]
#[must_use = "Preflight does not allocate accounts, commit a decision, emit an event or authorize creation"]
pub struct AdminDecisionPlan {
    record: AdminTokenDecisionV1,
    protocol: ProtocolState,
    event: AdminTokenDecisionChangedV1,
    create: bool,
}

impl AdminDecisionPlan {
    pub fn record(&self) -> &AdminTokenDecisionV1 {
        &self.record
    }
    pub fn protocol(&self) -> &ProtocolState {
        &self.protocol
    }
    pub fn event(&self) -> &AdminTokenDecisionChangedV1 {
        &self.event
    }
    pub fn requires_creation(&self) -> bool {
        self.create
    }
}

pub(crate) fn protocol_state(
    coordinator: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<ProtocolState, RuntimeError> {
    if *coordinator == Pubkey::default() {
        return Err(RuntimeError::WrongProgram);
    }
    let pda = CoordinatorPda::ProtocolState
        .derive(&coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState =
        decode_runtime_account(account, &Pubkey::new_from_array(pda.address), coordinator)?;
    pda.validate(&account.key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    Ok(protocol)
}

fn read_decision(
    coordinator: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<Option<AdminTokenDecisionV1>, RuntimeError> {
    if *coordinator == Pubkey::default() || *mint == Pubkey::default() {
        return Err(RuntimeError::WrongProgram);
    }
    if ![LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM].contains(token_program) {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    let pda = address(&coordinator.to_bytes(), &mint.to_bytes()).map_err(RuntimeError::Pda)?;
    if account.key.to_bytes() != pda.address {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidPda));
    }
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    if account.owner == &solana_system_interface::program::ID
        && account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Ok(None);
    }
    let record: AdminTokenDecisionV1 =
        decode_runtime_account(account, &Pubkey::new_from_array(pda.address), coordinator)?;
    pda.validate(&account.key.to_bytes(), record.bump)
        .map_err(RuntimeError::Pda)?;
    if record.mint != mint.to_bytes() || record.token_program != token_program.to_bytes() {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(Some(record))
}

/// Mandatory denial check for either future creation path; only canonical absence permits fallback.
pub fn check_creation_gate(
    coordinator: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    decision: &AccountInfo<'_>,
) -> Result<Option<AdminTokenDecisionV1>, RuntimeError> {
    let record = read_decision(coordinator, mint, token_program, decision)?;
    if record.as_ref().is_some_and(|record| !record.active) {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::TokenApprovalInactive,
        ));
    }
    Ok(record)
}

pub fn prepare_admin_decision(
    coordinator: &Pubkey,
    accounts: AdminDecisionAccounts<'_, '_>,
    data: &[u8],
) -> Result<AdminDecisionPlan, RuntimeError> {
    prepare_with(coordinator, accounts, data, crate::sysvars::read_clock)
}

fn prepare_with(
    coordinator: &Pubkey,
    accounts: AdminDecisionAccounts<'_, '_>,
    data: &[u8],
    clock: impl FnOnce() -> Result<Clock, RuntimeError>,
) -> Result<AdminDecisionPlan, RuntimeError> {
    let request = SetAdminTokenDecisionV1::decode(data).map_err(RuntimeError::Abi)?;
    let roles = [
        accounts.authority,
        accounts.protocol,
        accounts.mint,
        accounts.token_program,
        accounts.decision,
    ];
    for (index, account) in roles.iter().enumerate() {
        if account.is_signer != (index == 0)
            || account.is_writable != matches!(index, 0 | 1 | 4)
            || account.executable != (index == 3)
            || roles[..index].iter().any(|other| other.key == account.key)
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let mut protocol = protocol_state(coordinator, accounts.protocol)?;
    if accounts.authority.key.to_bytes() != protocol.authority {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::UnauthorizedAuthority,
        ));
    }
    if accounts.authority.owner != &solana_system_interface::program::ID
        || !accounts
            .authority
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidOwner));
    }
    let old = read_decision(
        coordinator,
        accounts.mint.key,
        accounts.token_program.key,
        accounts.decision,
    )?;
    let previous_active = old.as_ref().is_some_and(|r| r.active);
    if request.expected_revision != old.as_ref().map_or(0, |r| r.revision) {
        return Err(RuntimeError::AccountRelationship);
    }
    if old.is_some() && previous_active == request.active {
        return Err(RuntimeError::Coordinator(if request.active {
            CoordinatorError::FreshProofRequired
        } else {
            CoordinatorError::TokenApprovalInactive
        }));
    }
    let create = old.is_none();
    let pda = address(&coordinator.to_bytes(), &accounts.mint.key.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let mut record = old.unwrap_or(AdminTokenDecisionV1 {
        account_version: 1,
        bump: pda.bump,
        active: false,
        token_decimals: 0,
        mint: accounts.mint.key.to_bytes(),
        token_program: accounts.token_program.key.to_bytes(),
        authority: protocol.authority,
        rent_refund_recipient: accounts.authority.key.to_bytes(),
        revision: 0,
        approval_generation: 0,
        approval_slot: 0,
        approval_timestamp: 0,
        decision_slot: 0,
        decision_timestamp: 0,
        token_policy_version: 0,
        mint_snapshot_hash: [0; 32],
        reason_hash: [0; 32],
    });
    record.revision = record
        .revision
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            CoordinatorError::ArithmeticOverflow,
        ))?;
    if request.active {
        let mint =
            crate::mint::load_policy_mint(&protocol, accounts.mint, accounts.token_program.key)?;
        record.approval_generation =
            record
                .approval_generation
                .checked_add(1)
                .ok_or(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow,
                ))?;
        record.token_decimals = mint.base.decimals;
        record.token_policy_version = protocol.token_policy_version;
        record.mint_snapshot_hash = solana_sha256_hasher::hashv(&[
            b"SOVEREIGN-ADMIN-MINT-SNAPSHOT-V1\0",
            accounts.mint.key.as_ref(),
            accounts.token_program.key.as_ref(),
            &accounts
                .mint
                .try_borrow_data()
                .map_err(RuntimeError::Program)?,
        ])
        .to_bytes();
    }
    let clock = clock()?;
    if request.active {
        record.approval_slot = clock.slot;
        record.approval_timestamp = clock.unix_timestamp;
    }
    record.authority = protocol.authority;
    record.active = request.active;
    record.decision_slot = clock.slot;
    record.decision_timestamp = clock.unix_timestamp;
    record.reason_hash = request.reason_hash;
    record.validate_encoding().map_err(RuntimeError::Abi)?;
    protocol.protocol_event_sequence =
        protocol
            .protocol_event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::EventSequenceOverflow,
            ))?;
    let event = AdminTokenDecisionChangedV1 {
        header: ProtocolEventHeader {
            event_version: 1,
            protocol_state: accounts.protocol.key.to_bytes(),
            sequence: protocol.protocol_event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        actor: accounts.authority.key.to_bytes(),
        decision: pda.address,
        previous_active,
        record: record.clone(),
    };
    Ok(AdminDecisionPlan {
        record,
        protocol,
        event,
        create,
    })
}

/// Checks an admin selection against the current protocol and financial mint policy.
/// This is not a creation instruction or a replacement for the caller's account schema.
pub fn load_admin_selected_token(
    coordinator: &Pubkey,
    protocol: &AccountInfo<'_>,
    mint: &AccountInfo<'_>,
    token_program: &AccountInfo<'_>,
    decision: &AccountInfo<'_>,
) -> Result<(AdminTokenDecisionV1, ValidatedMint), RuntimeError> {
    let protocol = protocol_state(coordinator, protocol)?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused));
    }
    if !token_program.executable {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidProgram));
    }
    let record = check_creation_gate(coordinator, mint.key, token_program.key, decision)?.ok_or(
        RuntimeError::Coordinator(CoordinatorError::TokenNotApproved),
    )?;
    let validated = crate::mint::load_policy_mint(&protocol, mint, token_program.key)?;
    if validated.base.decimals != record.token_decimals {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok((record, validated))
}

#[cfg(test)]
pub(crate) mod tests;
