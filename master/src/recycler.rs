use crate::{
    business::{
        allocate, bound_business_state, empty_system_account, stake_vault, verify_asset,
        AUTHORITY_SEED,
    },
    installations::{bound_installation, CleanupProof},
    state::{Config, CONFIG_SEED},
    tools::{bound_registration, StakeScope, ToolStatus},
    treasury::{bound_index, check_vault_record, token_account, vault_address},
};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::{bpf_loader, bpf_loader_upgradeable, system_program};
use solana_sysvar::rent::Rent;
use spl_token::state::Mint;
use wm_tool_interface::{
    account_commitment, payload_commitment, OperationGrant, GRANT_LEN, GRANT_SEED,
};

pub const RECYCLE: u8 = 30;
pub const MAX_BATCH: usize = 4;
const FIXED_ACCOUNTS: usize = 15;

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    read_height: impl FnOnce() -> Result<usize, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 58 || data[0] != RECYCLE || !(1..=MAX_BATCH as u8).contains(&data[57]) {
        return Err(ProgramError::InvalidInstructionData);
    }
    let count = usize::from(data[57]);
    if accounts.len() != FIXED_ACCOUNTS + count * 3 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let [owner, config_info, business, asset, authority, index_info, registry, installation, wm_mint, creation_vault, tool_vault, grant_info, token, system, tool] =
        &accounts[..FIXED_ACCOUNTS]
    else {
        unreachable!()
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let is_mint =
        |index: usize| index == 8 || (index >= FIXED_ACCOUNTS && (index - FIXED_ACCOUNTS) % 3 == 2);
    for (index, account) in accounts.iter().enumerate() {
        let writable =
            [0, 2, 4, 5, 7, 11].contains(&index) || (index >= FIXED_ACCOUNTS && !is_mint(index));
        if account.is_writable != writable
            || (index != 0 && account.is_signer)
            || accounts[..index].iter().enumerate().any(|(prior, other)| {
                other.key == account.key && !(is_mint(prior) && is_mint(index))
            })
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || config_info.owner != master
        || config_info.executable
        || config_info.key != &Pubkey::find_program_address(&[CONFIG_SEED], master).0
        || token.key != &spl_token::ID
        || !token.executable
        || system.key != &system_program::ID
        || !system.executable
        || !tool.executable
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(tool.owner)
        || !empty_system_account(grant_info)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let quoted = |offset: usize| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
    let config = Config::decode(&config_info.try_borrow_data()?)?;
    if config.revision != quoted(1) {
        return Err(ProgramError::Custom(101));
    }
    if config.paused {
        return Err(ProgramError::Custom(100));
    }
    let (mut business_state, authority_bump) =
        bound_business_state(master, business, asset, authority)?;
    if business_state.closed || business_state.closing || !business_state.treasury_enabled {
        return Err(ProgramError::Custom(121));
    }
    if business_state.ownership_epoch != quoted(9) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, authority.key)?;
    let policy = bound_registration(master, registry)?;
    if policy.program != *tool.key
        || policy.status != ToolStatus::Active
        || policy.interface_version != 1
        || policy.stake_scope != StakeScope::Business
    {
        return Err(ProgramError::Custom(129));
    }
    if policy.revision != quoted(33) {
        return Err(ProgramError::Custom(106));
    }
    let mut installed = bound_installation(master, installation)?;
    if installed.business != *business.key
        || installed.tool != *tool.key
        || installed.mint != *wm_mint.key
        || installed.vault != *tool_vault.key
        || installed.scope != StakeScope::Business
        || installed.instance != Pubkey::default()
        || wm_mint.key != &business_state.stake_mint
        || wm_mint.key != &config.wm_mint
        || wm_mint.owner != &spl_token::ID
        || wm_mint.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Mint::unpack(&wm_mint.try_borrow_data()?)?;
    if installed.revision != quoted(25) {
        return Err(ProgramError::Custom(106));
    }
    if installed.released || installed.obligations != 0 || business_state.tool_installations == 0 {
        return Err(ProgramError::Custom(132));
    }
    if installed.used && installed.cleanup_proof != CleanupProof::RecyclerV1 {
        return Err(ProgramError::Custom(137));
    }
    stake_vault(creation_vault, &business_state)?;
    if business_state.stake_amount < config.creation_stake_units {
        return Err(ProgramError::Custom(133));
    }
    if installed.principal < policy.required_stake_units {
        return Err(ProgramError::Custom(134));
    }
    if token_account(tool_vault, wm_mint, installation.key, true)?.amount < installed.principal {
        return Err(ProgramError::InvalidAccountData);
    }
    business_state.advance_tool_nonce(quoted(17))?;
    let mut index = bound_index(master, business, index_info)?;
    if index.closed || index.closing {
        return Err(ProgramError::Custom(121));
    }
    if index.revision != quoted(41) {
        return Err(ProgramError::Custom(123));
    }
    index.open_vaults = index
        .open_vaults
        .checked_sub(count as u64)
        .ok_or(ProgramError::InvalidAccountData)?;
    index.revision = index
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    installed.revision = installed
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    installed.used = true;
    installed.cleanup_proof = CleanupProof::None;
    installed.obligations = 1;

    let mut payload = vec![2, count as u8];
    payload.extend_from_slice(&quoted(49).to_le_bytes());
    payload.extend_from_slice(&quoted(17).to_le_bytes());
    let mut metas = vec![
        AccountMeta::new_readonly(*grant_info.key, true),
        AccountMeta::new(*authority.key, true),
        AccountMeta::new_readonly(*token.key, false),
    ];
    let mut infos = vec![grant_info.clone(), authority.clone(), token.clone()];
    let mut recovered = 0u64;
    for group in accounts[FIXED_ACCOUNTS..].chunks_exact(3) {
        let [record, source, mint] = group else {
            unreachable!()
        };
        check_vault_record(master, business.key, mint.key, token.key, record)?;
        if mint.owner != &spl_token::ID
            || mint.executable
            || mint.key == &spl_token::native_mint::ID
            || source.key != &vault_address(authority.key, mint.key, token.key)
            || source.lamports() == 0
            || token_account(source, mint, authority.key, true)?.amount != 0
        {
            return Err(ProgramError::InvalidAccountData);
        }
        Mint::unpack(&mint.try_borrow_data()?)?;
        recovered = recovered
            .checked_add(source.lamports())
            .ok_or(ProgramError::ArithmeticOverflow)?;
        metas.extend([
            AccountMeta::new(*source.key, false),
            AccountMeta::new_readonly(*mint.key, false),
        ]);
        infos.extend([source.clone(), mint.clone()]);
    }
    if recovered < quoted(49) {
        return Err(ProgramError::Custom(135));
    }
    let expected_authority = authority
        .lamports()
        .checked_add(recovered)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let grant = OperationGrant {
        business: *business.key,
        authority: *authority.key,
        tool: *tool.key,
        installation: *installation.key,
        ownership_epoch: business_state.ownership_epoch,
        config_revision: config.revision,
        tool_revision: policy.revision,
        nonce: quoted(17),
        operation: 1,
        invocation_height: read_height()?
            .checked_add(1)
            .and_then(|height| u8::try_from(height).ok())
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
    let grant_seeds = [
        GRANT_SEED,
        business.key.as_ref(),
        tool.key.as_ref(),
        &nonce,
        &grant_bump,
    ];
    allocate(
        owner,
        grant_info,
        system,
        (master, GRANT_LEN),
        &grant_seeds,
        &read_rent()?,
        &mut invoke,
    )?;
    grant_info.try_borrow_mut_data()?.copy_from_slice(&encoded);
    // Commit eligibility consumption before exposing either PDA signature.
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&business_state.encode()?);
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&installed.encode()?);
    let authority_bump = [authority_bump];
    let authority_seeds = [AUTHORITY_SEED, business.key.as_ref(), &authority_bump];
    infos.push(tool.clone());
    invoke(
        &Instruction {
            program_id: *tool.key,
            accounts: metas,
            data: payload,
        },
        &infos,
        &[&grant_seeds, &authority_seeds],
    )?;
    if authority.lamports() != expected_authority
        || !empty_system_account(authority)
        || grant_info.try_borrow_data()?.as_ref() != encoded
    {
        return Err(ProgramError::Custom(136));
    }
    for group in accounts[FIXED_ACCOUNTS..].chunks_exact(3) {
        if group[1].lamports() != 0 || !empty_system_account(&group[1]) {
            return Err(ProgramError::Custom(136));
        }
    }
    // Treasury record rent follows the existing holder-only refund policy.
    for record in accounts[FIXED_ACCOUNTS..]
        .chunks_exact(3)
        .map(|group| &group[0])
        .chain(std::iter::once(grant_info))
    {
        let total = owner
            .lamports()
            .checked_add(record.lamports())
            .ok_or(ProgramError::ArithmeticOverflow)?;
        record.try_borrow_mut_data()?.fill(0);
        **record.try_borrow_mut_lamports()? = 0;
        **owner.try_borrow_mut_lamports()? = total;
    }
    installed.obligations = 0;
    installed.cleanup_proof = CleanupProof::RecyclerV1;
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&installed.encode()?);
    index_info
        .try_borrow_mut_data()?
        .copy_from_slice(&index.encode()?);
    Ok(())
}

#[cfg(test)]
mod tests;
