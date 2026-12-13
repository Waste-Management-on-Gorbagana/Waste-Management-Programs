use super::{load, COORDINATOR, ENGINE};
use crate::{
    business::{
        allocate, bound_business_state, empty_system_account, verify_asset, AUTHORITY_SEED,
    },
    installations::{bound_installation, CleanupProof},
    state::{Config, CONFIG_SEED},
    tools::{bound_registration, StakeScope},
    treasury::{
        bound_index, exit_mint, prepare_tracked_vault, token_account, vault_record_bytes,
        TrackedVaultAccounts,
    },
};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sdk_ids::{bpf_loader, bpf_loader_upgradeable, system_program};
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{accounts::SovereignV2, business_cleanup as abi};
use wm_tool_interface::{
    account_commitment, payload_commitment, OperationGrant, GRANT_LEN, GRANT_SEED,
};

pub const CLEANUP: u8 = 33;

#[cfg(test)]
pub(super) mod tests;

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    read_height: impl FnOnce() -> Result<usize, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 65 || data[0] != CLEANUP {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != 25 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let [owner, config_info, business, asset, index_info, installation, vault_record, grant_info, system, associated] =
        &accounts[..10]
    else {
        unreachable!()
    };
    let c = &accounts[10..23];
    let coordinator = &accounts[23];
    let registry = &accounts[24];
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (role, account) in accounts.iter().enumerate() {
        let writable = if role < 10 {
            [0, 2, 4, 5, 6, 7].contains(&role)
        } else if role < 23 {
            abi::writable(role - 10)
        } else {
            false
        };
        if account.is_writable != writable
            || (role != 0 && account.is_signer)
            || accounts[..role]
                .iter()
                .any(|previous| previous.key == account.key)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || !empty_system_account(grant_info)
        || config_info.owner != master
        || config_info.executable
        || config_info.key != &Pubkey::find_program_address(&[CONFIG_SEED], master).0
        || system.key != &system_program::ID
        || !system.executable
        || coordinator.key != &COORDINATOR
        || !coordinator.executable
        || c[12].key != &ENGINE
        || !c[12].executable
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(coordinator.owner)
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(c[12].owner)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let quote = |offset| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
    let config = Config::decode(&config_info.try_borrow_data()?)?;
    if config.revision != quote(1) {
        return Err(ProgramError::Custom(101));
    }
    let (mut business_state, authority_bump) =
        bound_business_state(master, business, asset, &c[0])?;
    if business_state.closed || !business_state.treasury_enabled {
        return Err(ProgramError::Custom(121));
    }
    if business_state.ownership_epoch != quote(9) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, c[0].key)?;
    let policy = bound_registration(master, registry)?;
    let mut installed = bound_installation(master, installation)?;
    if policy.program != COORDINATOR
        || installed.business != *business.key
        || installed.tool != COORDINATOR
        || installed.instance != *c[1].key
        || installed.scope != StakeScope::Instance
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if installed.revision != quote(25) {
        return Err(ProgramError::Custom(106));
    }
    if installed.released
        || !installed.used
        || installed.obligations != 1
        || installed.cleanup_proof != CleanupProof::None
        || business_state.tool_installations == 0
    {
        return Err(ProgramError::Custom(132));
    }
    let floor: SovereignV2 = load(&c[1], &COORDINATOR)?;
    if floor.creator != c[0].key.to_bytes()
        || floor.token_mint != c[7].key.to_bytes()
        || floor.token_program != c[11].key.to_bytes()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    exit_mint(&c[7], &c[11])?;
    let mut index = bound_index(master, business, index_info)?;
    if index.closed
        || index.closing != business_state.closing
        || (index.closing && (index.beneficiary != *owner.key || index.epoch != quote(9)))
    {
        return Err(ProgramError::Custom(121));
    }
    if index.revision != quote(33) {
        return Err(ProgramError::Custom(123));
    }
    business_state.advance_tool_nonce(quote(17))?;
    installed.revision = installed
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    index.revision = index
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let rent = read_rent()?;
    let owner_before = owner.lamports();
    let fresh = prepare_tracked_vault(
        master,
        TrackedVaultAccounts {
            owner,
            business,
            authority: &c[0],
            record: vault_record,
            mint: &c[7],
            vault: &c[8],
            token: &c[11],
            system,
            associated,
        },
        &rent,
        &mut index,
        &mut invoke,
    )?;
    if index.open_vaults == 0 {
        return Err(ProgramError::InvalidAccountData);
    }
    if owner_before
        .checked_sub(owner.lamports())
        .ok_or(ProgramError::Custom(136))?
        > quote(57)
    {
        return Err(ProgramError::Custom(138));
    }
    if fresh {
        vault_record
            .try_borrow_mut_data()?
            .copy_from_slice(&vault_record_bytes(business.key, c[7].key, c[11].key));
    }
    let token_return = token_account(&c[6], &c[7], c[3].key, true)?.amount;
    let destination_after = token_account(&c[8], &c[7], c[0].key, true)?
        .amount
        .checked_add(token_return)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let native_return = abi::CLOSED_ROLES.iter().try_fold(0u64, |sum, role| {
        sum.checked_add(c[*role].lamports())
            .ok_or(ProgramError::ArithmeticOverflow)
    })?;
    if token_return < quote(41) || native_return < quote(49) {
        return Err(ProgramError::Custom(138));
    }
    let authority_after = c[0]
        .lamports()
        .checked_add(native_return)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let destination_lamports = c[8].lamports();
    let mut payload = abi::PREFIX.to_vec();
    payload.extend_from_slice(&quote(17).to_le_bytes());
    let mut metas = vec![AccountMeta::new_readonly(*grant_info.key, true)];
    metas.extend(c.iter().enumerate().map(|(role, account)| AccountMeta {
        pubkey: *account.key,
        is_writable: abi::writable(role),
        is_signer: role == 0,
    }));
    let grant = OperationGrant {
        business: *business.key,
        authority: *c[0].key,
        tool: COORDINATOR,
        installation: *installation.key,
        ownership_epoch: business_state.ownership_epoch,
        config_revision: config.revision,
        tool_revision: policy.revision,
        nonce: quote(17),
        operation: abi::OPERATION,
        invocation_height: read_height()?
            .checked_add(1)
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(ProgramError::ArithmeticOverflow)?,
        payload_hash: payload_commitment(&payload)?,
        accounts_hash: account_commitment(&metas[1..])?,
    };
    let (address, bump) = grant.address(master);
    if address != *grant_info.key {
        return Err(ProgramError::InvalidSeeds);
    }
    let encoded = grant.encode()?;
    let nonce = grant.nonce.to_le_bytes();
    let grant_bump = [bump];
    let seeds: &[&[u8]] = &[
        GRANT_SEED,
        business.key.as_ref(),
        COORDINATOR.as_ref(),
        &nonce,
        &grant_bump,
    ];
    allocate(
        owner,
        grant_info,
        system,
        (master, GRANT_LEN),
        seeds,
        &rent,
        &mut invoke,
    )?;
    grant_info.try_borrow_mut_data()?.copy_from_slice(&encoded);
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&business_state.encode()?);
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&installed.encode()?);
    index_info
        .try_borrow_mut_data()?
        .copy_from_slice(&index.encode()?);
    let mut infos = vec![grant_info.clone()];
    infos.extend_from_slice(c);
    infos.push(coordinator.clone());
    invoke(
        &Instruction {
            program_id: COORDINATOR,
            accounts: metas,
            data: payload,
        },
        &infos,
        &[
            seeds,
            &[AUTHORITY_SEED, business.key.as_ref(), &[authority_bump]],
        ],
    )?;
    if abi::CLOSED_ROLES
        .iter()
        .any(|role| !empty_system_account(&c[*role]) || c[*role].lamports() != 0)
        || !empty_system_account(&c[0])
        || c[0].lamports() != authority_after
        || c[8].lamports() != destination_lamports
        || token_account(&c[8], &c[7], c[0].key, true)?.amount != destination_after
        || grant_info.try_borrow_data()?.as_ref() != encoded
    {
        return Err(ProgramError::Custom(136));
    }
    let refund = owner
        .lamports()
        .checked_add(grant_info.lamports())
        .ok_or(ProgramError::ArithmeticOverflow)?;
    grant_info.try_borrow_mut_data()?.fill(0);
    **grant_info.try_borrow_mut_lamports()? = 0;
    **owner.try_borrow_mut_lamports()? = refund;
    installed.obligations = 0;
    installed.cleanup_proof = CleanupProof::SovereignUnusedV1;
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&installed.encode()?);
    Ok(())
}
