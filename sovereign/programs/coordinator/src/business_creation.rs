use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    discriminator, events::EVENT_CPI_PREFIX, instructions::CoordinatorFeePolicyCreateInstruction,
};
use sovereign_protocol_runtime::{dispatch::ProgramIds, program_boundary};
use wm_tool_interface::{validate_grant, CallBinding};

pub const MASTER_PROGRAM: Pubkey = Pubkey::new_from_array([42; 32]);
pub const CREATE_PREFIX: [u8; 8] = *b"WMSOV001";
pub const CREATE_OPERATION: u16 = 1;
const HEADER_LEN: usize = 16;
const CREATION_ACCOUNTS: usize = 21;

pub(super) fn process(
    program_id: &Pubkey,
    ids: &ProgramIds,
    genesis: Option<&Pubkey>,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    if program_id != &ids.coordinator
        || ids.coordinator != Pubkey::new_from_array([6; 32])
        || ids.engine != Pubkey::new_from_array([5; 32])
    {
        return Err(ProgramError::IncorrectProgramId);
    }
    if data.starts_with(&CREATE_PREFIX) {
        sovereign_protocol_runtime::creation_funding::check_legacy_creation_policy()?;
        let (creation_accounts, creation_data) =
            authorize_creation(ids, accounts, data, wm_tool_interface::invocation_height()?)?;
        return program_boundary::process_coordinator(
            program_id,
            ids,
            creation_accounts,
            creation_data,
        );
    }
    #[cfg(feature = "business-settlement-fixture")]
    {
        use sovereign_protocol_abi::business_settlement as abi;
        if data.starts_with(&abi::FINALIZE_PREFIX) {
            authorize_exit(
                ids,
                accounts,
                data,
                wm_tool_interface::invocation_height()?,
                &abi::FINALIZE_PREFIX,
                abi::FINALIZE_ACCOUNT_COUNT,
                abi::FINALIZE_OPERATION,
            )?;
            return program_boundary::process_coordinator_business_finalize(
                program_id,
                ids,
                &accounts[1..],
                data,
            );
        }
        if data.starts_with(&EVENT_CPI_PREFIX)
            && data.get(8..16) == Some(&discriminator("event", "BusinessSovereignFinalizedV1"))
        {
            return program_boundary::process_coordinator_business_finalize(
                program_id, ids, accounts, data,
            );
        }
        if data.starts_with(&abi::PAGE_PREFIX)
            || (data.starts_with(&EVENT_CPI_PREFIX)
                && data.get(8..16)
                    == Some(&discriminator("event", "BusinessSovereignPageClosedV1")))
        {
            return program_boundary::process_coordinator_business_page(
                program_id, ids, accounts, data,
            );
        }
        if data.starts_with(&abi::DRAIN_PREFIX) {
            authorize_drain(ids, accounts, data, wm_tool_interface::invocation_height()?)?;
            return program_boundary::process_coordinator_business_drain(
                program_id,
                ids,
                &accounts[1..],
                data,
            );
        }
        if data.starts_with(&EVENT_CPI_PREFIX)
            && data.get(8..16) == Some(&discriminator("event", "BusinessSovereignDrainedV1"))
        {
            return program_boundary::process_coordinator_business_drain(
                program_id, ids, accounts, data,
            );
        }
    }
    #[cfg(feature = "business-cleanup-fixture")]
    if data.starts_with(&sovereign_protocol_abi::business_cleanup::PREFIX) {
        authorize_cleanup(ids, accounts, data, wm_tool_interface::invocation_height()?)?;
        return program_boundary::process_coordinator_unused_cleanup(
            program_id,
            ids,
            &accounts[1..],
            data,
        );
    }
    if data.get(..8) == Some(&discriminator("global", "initialize_protocol")) {
        return program_boundary::process_coordinator_with_genesis(
            program_id,
            ids,
            genesis.ok_or(ProgramError::InvalidInstructionData)?,
            accounts,
            data,
        );
    }
    if data.starts_with(&EVENT_CPI_PREFIX)
        && ([
            discriminator("event", "ProtocolInitialized"),
            discriminator("event", "SovereignInventoryFeePolicyCreatedV1"),
        ]
        .iter()
        .any(|event| data.get(8..16) == Some(event))
            || (cfg!(feature = "admin-eligibility-fixture")
                && data.get(8..16) == Some(&discriminator("event", "AdminTokenDecisionChangedV1")))
            || (cfg!(feature = "creation-eligibility-fixture")
                && data.get(8..16)
                    == Some(&discriminator("event", "SovereignEligibilityCreatedV1"))))
    {
        // The existing handlers authenticate the event-authority PDA signer.
        return program_boundary::process_coordinator(program_id, ids, accounts, data);
    }
    Err(ProgramError::InvalidInstructionData)
}

#[cfg(feature = "business-cleanup-fixture")]
fn authorize_cleanup(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    height: usize,
) -> ProgramResult {
    use sovereign_protocol_abi::business_cleanup as abi;
    authorize_exit(
        ids,
        accounts,
        data,
        height,
        &abi::PREFIX,
        abi::ACCOUNT_COUNT,
        abi::OPERATION,
    )
}

#[cfg(feature = "business-settlement-fixture")]
fn authorize_drain(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    height: usize,
) -> ProgramResult {
    use sovereign_protocol_abi::business_settlement as abi;
    authorize_exit(
        ids,
        accounts,
        data,
        height,
        &abi::DRAIN_PREFIX,
        abi::DRAIN_ACCOUNT_COUNT,
        abi::DRAIN_OPERATION,
    )
}

#[cfg(feature = "business-cleanup-fixture")]
fn authorize_exit(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    height: usize,
    prefix: &[u8; 8],
    count: usize,
    operation: u16,
) -> ProgramResult {
    if data.len() != 16 || !data.starts_with(prefix) || accounts.len() != count + 1 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let c = &accounts[1..];
    let grant = validate_grant(
        &accounts[0],
        &CallBinding {
            master: &MASTER_PROGRAM,
            tool: &ids.coordinator,
            operation,
            nonce: u64::from_le_bytes(data[8..16].try_into().unwrap()),
            payload: data,
            accounts: c,
            invocation_height: height,
        },
    )?;
    if c[0].key != &grant.authority
        || !c[0].is_signer
        || !c[0].is_writable
        || grant.installation
            != Pubkey::find_program_address(
                &[
                    b"tool-installation",
                    grant.business.as_ref(),
                    ids.coordinator.as_ref(),
                    c[1].key.as_ref(),
                ],
                &MASTER_PROGRAM,
            )
            .0
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

#[inline(never)]
fn authorize_creation<'a, 'info>(
    ids: &ProgramIds,
    accounts: &'a [AccountInfo<'info>],
    data: &'a [u8],
    height: usize,
) -> Result<(&'a [AccountInfo<'info>], &'a [u8]), ProgramError> {
    let (name, payload_len) = CoordinatorFeePolicyCreateInstruction::LAYOUTS[0];
    if data.len() != HEADER_LEN + 8 + payload_len
        || !data.starts_with(&CREATE_PREFIX)
        || data.get(HEADER_LEN..HEADER_LEN + 8) != Some(&discriminator("global", name))
        || accounts.len() != CREATION_ACCOUNTS + 1
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    let creation = &accounts[1..];
    let grant = validate_grant(
        &accounts[0],
        &CallBinding {
            master: &MASTER_PROGRAM,
            tool: &ids.coordinator,
            operation: CREATE_OPERATION,
            nonce: u64::from_le_bytes(data[8..HEADER_LEN].try_into().unwrap()),
            payload: data,
            accounts: creation,
            invocation_height: height,
        },
    )?;
    if creation[0].key != &grant.authority || !creation[0].is_signer || !creation[0].is_writable {
        return Err(ProgramError::InvalidAccountData);
    }
    let installation = Pubkey::find_program_address(
        &[
            b"tool-installation",
            grant.business.as_ref(),
            ids.coordinator.as_ref(),
            creation[6].key.as_ref(),
        ],
        &MASTER_PROGRAM,
    )
    .0;
    if grant.installation != installation {
        return Err(ProgramError::InvalidSeeds);
    }
    Ok((creation, &data[HEADER_LEN..]))
}

#[cfg(test)]
mod tests;
