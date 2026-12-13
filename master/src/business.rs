use crate::nft::{self, NftAccounts};
use crate::state::{Config, CONFIG_SEED};
use solana_account_info::AccountInfo;
use solana_curve25519::edwards::{validate_edwards, PodEdwardsPoint};
use solana_instruction::Instruction;
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::rent::Rent;
use spl_token::state::{Account as TokenAccount, AccountState, Mint};

pub const ESTABLISH_TAG: u8 = 8;
pub const TRANSFER_TAG: u8 = 9;
pub const TOP_UP_TAG: u8 = 10;
pub const DISSOLVE_TAG: u8 = 11;
pub const BUSINESS_LEN: usize = 242;
pub const BUSINESS_SEED: &[u8] = b"business";
pub const ASSET_SEED: &[u8] = b"business-nft";
pub const AUTHORITY_SEED: &[u8] = b"business-authority";
pub const STAKE_SEED: &[u8] = b"business-stake";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusinessRecord {
    pub creator: Pubkey,
    pub nonce: u64,
    pub nft: Pubkey,
    pub nft_owner: Pubkey,
    pub stake_mint: Pubkey,
    pub stake_vault: Pubkey,
    pub authority: Pubkey,
    pub stake_amount: u64,
    pub ownership_epoch: u64,
    pub closed: bool,
    pub treasury_enabled: bool,
    pub closing: bool,
    pub tools_enabled: bool,
    pub tool_installations: u32,
    pub tool_nonce: u64,
}

impl BusinessRecord {
    pub fn encode(&self) -> Result<[u8; BUSINESS_LEN], ProgramError> {
        if [
            self.creator,
            self.nft,
            self.nft_owner,
            self.stake_mint,
            self.stake_vault,
            self.authority,
        ]
        .contains(&Pubkey::default())
            || self.stake_amount == 0
            || (self.closing && (self.closed || !self.treasury_enabled))
            || (!self.tools_enabled && (self.tool_installations != 0 || self.tool_nonce != 0))
            || (self.closed && self.tool_installations != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; BUSINESS_LEN];
        bytes[..8].copy_from_slice(b"WMBUS002");
        bytes[8] = if self.tools_enabled {
            3
        } else if self.treasury_enabled {
            2
        } else {
            1
        };
        bytes[9..41].copy_from_slice(self.creator.as_ref());
        bytes[41..49].copy_from_slice(&self.nonce.to_le_bytes());
        bytes[49..81].copy_from_slice(self.nft.as_ref());
        bytes[81..113].copy_from_slice(self.stake_mint.as_ref());
        bytes[113..145].copy_from_slice(self.stake_vault.as_ref());
        bytes[145..177].copy_from_slice(self.authority.as_ref());
        bytes[177..185].copy_from_slice(&self.stake_amount.to_le_bytes());
        bytes[185..193].copy_from_slice(&self.ownership_epoch.to_le_bytes());
        bytes[193] = if self.closed {
            2
        } else if self.closing {
            3
        } else {
            1
        };
        bytes[194] = u8::from(self.treasury_enabled);
        bytes[195] = u8::from(self.tools_enabled);
        bytes[196..200].copy_from_slice(&self.tool_installations.to_le_bytes());
        bytes[200..208].copy_from_slice(&self.tool_nonce.to_le_bytes());
        bytes[208..240].copy_from_slice(self.nft_owner.as_ref());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != BUSINESS_LEN
            || &bytes[..8] != b"WMBUS002"
            || !matches!(
                (bytes[8], bytes[194], bytes[195]),
                (1, 0, 0) | (2, 1, 0) | (3, 0..=1, 1)
            )
            || !matches!(bytes[193], 1..=3)
            || (bytes[193] == 3 && bytes[194] != 1)
            || bytes[240..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let record = Self {
            creator: Pubkey::new_from_array(bytes[9..41].try_into().unwrap()),
            nonce: u64::from_le_bytes(bytes[41..49].try_into().unwrap()),
            nft: Pubkey::new_from_array(bytes[49..81].try_into().unwrap()),
            nft_owner: Pubkey::new_from_array(bytes[208..240].try_into().unwrap()),
            stake_mint: Pubkey::new_from_array(bytes[81..113].try_into().unwrap()),
            stake_vault: Pubkey::new_from_array(bytes[113..145].try_into().unwrap()),
            authority: Pubkey::new_from_array(bytes[145..177].try_into().unwrap()),
            stake_amount: u64::from_le_bytes(bytes[177..185].try_into().unwrap()),
            ownership_epoch: u64::from_le_bytes(bytes[185..193].try_into().unwrap()),
            closed: bytes[193] == 2,
            treasury_enabled: bytes[194] == 1,
            closing: bytes[193] == 3,
            tools_enabled: bytes[195] == 1,
            tool_installations: u32::from_le_bytes(bytes[196..200].try_into().unwrap()),
            tool_nonce: u64::from_le_bytes(bytes[200..208].try_into().unwrap()),
        };
        record.encode()?;
        Ok(record)
    }

    pub(crate) fn advance_tool_nonce(&mut self, expected: u64) -> ProgramResult {
        if self.tool_nonce != expected {
            return Err(ProgramError::Custom(131));
        }
        let next = expected
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        self.tools_enabled = true;
        self.tool_nonce = next;
        Ok(())
    }
}

type Invoke<'a, 'info> =
    dyn FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult + 'a;

pub(crate) fn empty_system_account(account: &AccountInfo<'_>) -> bool {
    account.owner == &system_program::ID && account.data_is_empty() && !account.executable
}

#[inline(never)]
pub(crate) fn allocate<'info>(
    payer: &AccountInfo<'info>,
    target: &AccountInfo<'info>,
    system: &AccountInfo<'info>,
    layout: (&Pubkey, usize),
    seeds: &[&[u8]],
    rent: &Rent,
    invoke: &mut Invoke<'_, 'info>,
) -> ProgramResult {
    let (owner, size) = layout;
    let before = target.try_lamports()?;
    let funding = rent.minimum_balance(size).saturating_sub(before);
    let expected_payer = payer
        .try_lamports()?
        .checked_sub(funding)
        .ok_or(ProgramError::InsufficientFunds)?;
    let expected_target = before
        .checked_add(funding)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    if before == 0 {
        invoke(
            &solana_system_interface::instruction::create_account(
                payer.key,
                target.key,
                funding,
                size as u64,
                owner,
            ),
            &[payer.clone(), target.clone(), system.clone()],
            &[seeds],
        )?;
    } else {
        if funding > 0 {
            invoke(
                &solana_system_interface::instruction::transfer(payer.key, target.key, funding),
                &[payer.clone(), target.clone(), system.clone()],
                &[],
            )?;
        }
        invoke(
            &solana_system_interface::instruction::allocate(target.key, size as u64),
            &[target.clone(), system.clone()],
            &[seeds],
        )?;
        invoke(
            &solana_system_interface::instruction::assign(target.key, owner),
            &[target.clone(), system.clone()],
            &[seeds],
        )?;
    }
    if payer.try_lamports()? != expected_payer
        || target.try_lamports()? != expected_target
        || target.owner != owner
        || target.data_len() != size
        || target.try_borrow_data()?.iter().any(|byte| *byte != 0)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn verify_asset(
    asset: &AccountInfo<'_>,
    owner: &Pubkey,
    authority: &Pubkey,
) -> ProgramResult {
    nft::verify_token(asset, Some(owner), authority).map(|_| ())
}

#[cfg(feature = "sovereign-settlement-fixture")]
pub(crate) fn verified_asset_owner(
    asset: &AccountInfo<'_>,
    authority: &Pubkey,
) -> Result<Pubkey, ProgramError> {
    nft::verify_token(asset, None, authority)
}

#[inline(never)]
pub(crate) fn establish<'info>(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 17 || data[0] != ESTABLISH_TAG {
        return Err(ProgramError::InvalidInstructionData);
    }
    let [owner, config_account, business, asset, authority, mint, source, vault, token, metadata_program, system, nft_mint, metadata, edition, associated, instructions] =
        accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (index, account) in accounts.iter().enumerate() {
        if accounts[..index]
            .iter()
            .any(|previous| previous.key == account.key)
            || ([0, 2, 3, 6, 7, 11, 12, 13].contains(&index) && !account.is_writable)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program_id).0
        || config_account.owner != program_id
        || config_account.executable
        || !empty_system_account(owner)
        || !empty_system_account(business)
        || !empty_system_account(asset)
        || !empty_system_account(authority)
        || !empty_system_account(vault)
        || token.key != &spl_token::ID
        || !token.executable
        || !empty_system_account(nft_mint)
        || !empty_system_account(metadata)
        || !empty_system_account(edition)
        || system.key != &system_program::ID
        || !system.executable
        || mint.owner != &spl_token::ID
        || mint.executable
        || source.owner != &spl_token::ID
        || source.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.paused {
        return Err(ProgramError::Custom(100));
    }
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    if config.creation_stake_units == 0 || mint.key != &config.wm_mint {
        return Err(ProgramError::InvalidAccountData);
    }
    let nonce = &data[9..17];
    let (business_key, business_bump) =
        Pubkey::find_program_address(&[BUSINESS_SEED, owner.key.as_ref(), nonce], program_id);
    let (asset_key, asset_bump) =
        Pubkey::find_program_address(&[ASSET_SEED, business_key.as_ref()], program_id);
    let (authority_key, authority_bump) =
        Pubkey::find_program_address(&[AUTHORITY_SEED, business_key.as_ref()], program_id);
    let (vault_key, vault_bump) =
        Pubkey::find_program_address(&[STAKE_SEED, business_key.as_ref()], program_id);
    if business.key != &business_key
        || nft_mint.key != &asset_key
        || authority.key != &authority_key
        || vault.key != &vault_key
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let nft = NftAccounts {
        mint: nft_mint,
        token: asset,
        metadata,
        edition,
        program: metadata_program,
        associated,
        instructions,
    };
    nft.validate(&asset_key, owner.key)?;
    let mint_before: [u8; Mint::LEN] = mint
        .try_borrow_data()?
        .as_ref()
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let parsed_mint = Mint::unpack(&mint_before)?;
    let source_before = TokenAccount::unpack(&source.try_borrow_data()?)?;
    if source_before.owner != *owner.key
        || source_before.mint != *mint.key
        || source_before.state != AccountState::Initialized
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let expected_source_amount = source_before
        .amount
        .checked_sub(config.creation_stake_units)
        .ok_or(ProgramError::InsufficientFunds)?;
    let record = BusinessRecord {
        creator: *owner.key,
        nonce: u64::from_le_bytes(nonce.try_into().unwrap()),
        nft: asset_key,
        nft_owner: *owner.key,
        stake_mint: *mint.key,
        stake_vault: vault_key,
        authority: authority_key,
        stake_amount: config.creation_stake_units,
        ownership_epoch: 0,
        closed: false,
        treasury_enabled: false,
        closing: false,
        tools_enabled: false,
        tool_installations: 0,
        tool_nonce: 0,
    };
    let encoded = record.encode()?;
    let rent = read_rent()?;
    // Return unsolicited mint-PDA funding before Token Metadata creates the mint.
    let asset_funding = nft_mint.try_lamports()?;
    if asset_funding > 0 {
        let expected_owner = owner
            .try_lamports()?
            .checked_add(asset_funding)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        invoke(
            &solana_system_interface::instruction::transfer(nft_mint.key, owner.key, asset_funding),
            &[nft_mint.clone(), owner.clone(), system.clone()],
            &[&[ASSET_SEED, business_key.as_ref(), &[asset_bump]]],
        )?;
        if nft_mint.try_lamports()? != 0 || owner.try_lamports()? != expected_owner {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    allocate(
        owner,
        business,
        system,
        (program_id, BUSINESS_LEN),
        &[BUSINESS_SEED, owner.key.as_ref(), nonce, &[business_bump]],
        &rent,
        &mut invoke,
    )?;
    allocate(
        owner,
        vault,
        system,
        (&spl_token::ID, TokenAccount::LEN),
        &[STAKE_SEED, business_key.as_ref(), &[vault_bump]],
        &rent,
        &mut invoke,
    )?;
    invoke(
        &spl_token::instruction::initialize_account3(
            &spl_token::ID,
            vault.key,
            mint.key,
            authority.key,
        )?,
        &[vault.clone(), mint.clone(), token.clone()],
        &[],
    )?;
    invoke(
        &spl_token::instruction::transfer_checked(
            &spl_token::ID,
            source.key,
            mint.key,
            vault.key,
            owner.key,
            &[],
            config.creation_stake_units,
            parsed_mint.decimals,
        )?,
        &[
            source.clone(),
            mint.clone(),
            vault.clone(),
            owner.clone(),
            token.clone(),
        ],
        &[],
    )?;
    let mint_seeds: &[&[u8]] = &[ASSET_SEED, business_key.as_ref(), &[asset_bump]];
    let authority_seeds: &[&[u8]] = &[AUTHORITY_SEED, business_key.as_ref(), &[authority_bump]];
    for instruction in nft.create(owner.key, authority.key, record.nonce) {
        invoke(&instruction, accounts, &[mint_seeds, authority_seeds])?;
    }
    invoke(
        &nft.delegate(owner.key, authority.key, owner.key),
        accounts,
        &[],
    )?;
    invoke(
        &nft.lock(owner.key, authority.key, owner.key),
        accounts,
        &[authority_seeds],
    )?;
    nft.verify_mint(authority.key, 1)?;
    verify_asset(asset, owner.key, authority.key)?;
    let source_after = TokenAccount::unpack(&source.try_borrow_data()?)?;
    let vault_after = TokenAccount::unpack(&vault.try_borrow_data()?)?;
    let mut expected_source = source_before;
    expected_source.amount = expected_source_amount;
    if source_after != expected_source
        || vault_after.amount != config.creation_stake_units
        || vault_after.mint != *mint.key
        || vault_after.owner != authority_key
        || vault_after.state != AccountState::Initialized
        || vault_after.delegate.is_some()
        || vault_after.close_authority.is_some()
        || mint.try_borrow_data()?.as_ref() != mint_before
    {
        return Err(ProgramError::InvalidAccountData);
    }
    business.try_borrow_mut_data()?.copy_from_slice(&encoded);
    Ok(())
}

#[inline(never)]
pub(crate) fn transfer<'info>(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 17 || data[0] != TRANSFER_TAG {
        return Err(ProgramError::InvalidInstructionData);
    }
    let [owner, config_account, business, asset, authority, recipient, metadata_program, system, nft_mint, metadata, edition, recipient_asset, token, associated, instructions] =
        accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer || !recipient.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (index, account) in accounts.iter().enumerate() {
        if accounts[..index]
            .iter()
            .any(|previous| previous.key == account.key)
            || ([0, 2, 3, 8, 9, 10, 11].contains(&index) && !account.is_writable)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || !empty_system_account(recipient)
        || !validate_edwards(&PodEdwardsPoint(recipient.key.to_bytes()))
        || recipient.key == &Pubkey::default()
        || !empty_system_account(authority)
        || config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program_id).0
        || config_account.owner != program_id
        || config_account.executable
        || business.owner != program_id
        || business.executable
        || token.key != &spl_token::ID
        || !token.executable
        || system.key != &system_program::ID
        || !system.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.paused {
        return Err(ProgramError::Custom(100));
    }
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    let (mut record, bump) = bound_business(program_id, business, asset, authority)?;
    let nft = NftAccounts {
        mint: nft_mint,
        token: asset,
        metadata,
        edition,
        program: metadata_program,
        associated,
        instructions,
    };
    nft.validate(&record.nft, owner.key)?;
    nft.verify_mint(authority.key, 1)?;
    let destination_nft = NftAccounts {
        token: recipient_asset,
        ..nft
    };
    destination_nft.validate(&record.nft, recipient.key)?;
    if record.ownership_epoch != u64::from_le_bytes(data[9..17].try_into().unwrap()) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, authority.key)?;
    record.ownership_epoch = record
        .ownership_epoch
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    record.nft_owner = *recipient.key;
    let encoded = record.encode()?;
    let seeds: &[&[u8]] = &[AUTHORITY_SEED, business.key.as_ref(), &[bump]];
    invoke(
        &nft.unlock(owner.key, authority.key, owner.key),
        accounts,
        &[seeds],
    )?;
    nft::verify_unlocked(asset, owner.key, authority.key)?;
    invoke(
        &nft.transfer(owner.key, authority.key, recipient.key),
        accounts,
        &[seeds],
    )?;
    invoke(
        &destination_nft.delegate(recipient.key, authority.key, owner.key),
        accounts,
        &[],
    )?;
    invoke(
        &destination_nft.lock(recipient.key, authority.key, owner.key),
        accounts,
        &[seeds],
    )?;
    verify_asset(recipient_asset, recipient.key, authority.key)?;
    nft.verify_mint(authority.key, 1)?;
    let source_after = TokenAccount::unpack(&asset.try_borrow_data()?)?;
    if source_after.mint != record.nft
        || source_after.owner != *owner.key
        || source_after.amount != 0
        || source_after.delegate.is_some()
        || source_after.delegated_amount != 0
        || source_after.close_authority.is_some()
        || source_after.is_native.is_some()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    business.try_borrow_mut_data()?.copy_from_slice(&encoded);
    Ok(())
}

fn bound_business(
    program_id: &Pubkey,
    business: &AccountInfo<'_>,
    asset: &AccountInfo<'_>,
    authority: &AccountInfo<'_>,
) -> Result<(BusinessRecord, u8), ProgramError> {
    let result = bound_business_state(program_id, business, asset, authority)?;
    if result.0.closed {
        return Err(ProgramError::Custom(105));
    }
    if result.0.closing {
        return Err(ProgramError::Custom(120));
    }
    Ok(result)
}

pub(crate) fn bound_business_state(
    program_id: &Pubkey,
    business: &AccountInfo<'_>,
    asset: &AccountInfo<'_>,
    authority: &AccountInfo<'_>,
) -> Result<(BusinessRecord, u8), ProgramError> {
    if business.owner != program_id || business.executable || !empty_system_account(authority) {
        return Err(ProgramError::InvalidAccountData);
    }
    let record = BusinessRecord::decode(&business.try_borrow_data()?)?;
    let business_key = Pubkey::find_program_address(
        &[
            BUSINESS_SEED,
            record.creator.as_ref(),
            &record.nonce.to_le_bytes(),
        ],
        program_id,
    )
    .0;
    let (authority_key, bump) =
        Pubkey::find_program_address(&[AUTHORITY_SEED, business_key.as_ref()], program_id);
    if business.key != &business_key
        || asset.key != &nft::token_address(&record.nft, &record.nft_owner)
        || record.nft
            != Pubkey::find_program_address(&[ASSET_SEED, business_key.as_ref()], program_id).0
        || authority.key != &authority_key
        || record.authority != authority_key
        || record.stake_vault
            != Pubkey::find_program_address(&[STAKE_SEED, business_key.as_ref()], program_id).0
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok((record, bump))
}

pub(crate) fn stake_vault(
    vault: &AccountInfo<'_>,
    record: &BusinessRecord,
) -> Result<TokenAccount, ProgramError> {
    if vault.key != &record.stake_vault || vault.owner != &spl_token::ID || vault.executable {
        return Err(ProgramError::InvalidAccountData);
    }
    let parsed = TokenAccount::unpack(&vault.try_borrow_data()?)?;
    if parsed.owner != record.authority
        || parsed.mint != record.stake_mint
        || parsed.state != AccountState::Initialized
        || parsed.is_native.is_some()
        || parsed.delegate.is_some()
        || parsed.delegated_amount != 0
        || parsed.close_authority.is_some()
        || parsed.amount < record.stake_amount
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(parsed)
}

#[inline(never)]
pub(crate) fn top_up<'info>(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 25 || data[0] != TOP_UP_TAG {
        return Err(ProgramError::InvalidInstructionData);
    }
    let [owner, config_account, business, asset, authority, mint, source, vault, token] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (index, account) in accounts.iter().enumerate() {
        if accounts[..index]
            .iter()
            .any(|previous| previous.key == account.key)
            || ([2, 6, 7].contains(&index) && !account.is_writable)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program_id).0
        || config_account.owner != program_id
        || config_account.executable
        || mint.owner != &spl_token::ID
        || mint.executable
        || source.owner != &spl_token::ID
        || source.executable
        || vault.owner != &spl_token::ID
        || vault.executable
        || token.key != &spl_token::ID
        || !token.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.paused {
        return Err(ProgramError::Custom(100));
    }
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    let (mut record, _) = bound_business(program_id, business, asset, authority)?;
    if record.ownership_epoch != u64::from_le_bytes(data[9..17].try_into().unwrap()) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, authority.key)?;
    if mint.key != &record.stake_mint
        || mint.key != &config.wm_mint
        || vault.key != &record.stake_vault
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let mint_before: [u8; Mint::LEN] = mint
        .try_borrow_data()?
        .as_ref()
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let parsed_mint = Mint::unpack(&mint_before)?;
    let mut expected_source = TokenAccount::unpack(&source.try_borrow_data()?)?;
    let mut expected_vault = stake_vault(vault, &record)?;
    if expected_source.owner != *owner.key
        || expected_source.mint != *mint.key
        || expected_source.state != AccountState::Initialized
        || expected_source.is_native.is_some()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let amount = config
        .creation_stake_units
        .checked_sub(record.stake_amount)
        .filter(|amount| *amount > 0)
        .ok_or(ProgramError::Custom(103))?;
    if amount != u64::from_le_bytes(data[17..25].try_into().unwrap()) {
        return Err(ProgramError::Custom(104));
    }
    expected_source.amount = expected_source
        .amount
        .checked_sub(amount)
        .ok_or(ProgramError::InsufficientFunds)?;
    expected_vault.amount = expected_vault
        .amount
        .checked_add(amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let source_lamports = source.try_lamports()?;
    let vault_lamports = vault.try_lamports()?;
    invoke(
        &spl_token::instruction::transfer_checked(
            &spl_token::ID,
            source.key,
            mint.key,
            vault.key,
            owner.key,
            &[],
            amount,
            parsed_mint.decimals,
        )?,
        &[
            source.clone(),
            mint.clone(),
            vault.clone(),
            owner.clone(),
            token.clone(),
        ],
        &[],
    )?;
    if TokenAccount::unpack(&source.try_borrow_data()?)? != expected_source
        || TokenAccount::unpack(&vault.try_borrow_data()?)? != expected_vault
        || source.try_lamports()? != source_lamports
        || vault.try_lamports()? != vault_lamports
        || mint.try_borrow_data()?.as_ref() != mint_before
    {
        return Err(ProgramError::InvalidAccountData);
    }
    record.stake_amount = config.creation_stake_units;
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&record.encode()?);
    Ok(())
}

#[inline(never)]
pub(crate) fn dissolve<'info>(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 17 || data[0] != DISSOLVE_TAG {
        return Err(ProgramError::InvalidInstructionData);
    }
    let [owner, config_account, business, asset, authority, mint, destination, vault, token, metadata_program, system, index, nft_mint, metadata, edition, associated, instructions] =
        accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (index, account) in accounts.iter().enumerate() {
        if accounts[..index]
            .iter()
            .any(|previous| previous.key == account.key)
            || ([0, 2, 3, 4, 6, 7, 11, 12, 13, 14].contains(&index) && !account.is_writable)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program_id).0
        || config_account.owner != program_id
        || config_account.executable
        || mint.owner != &spl_token::ID
        || mint.executable
        || destination.owner != &spl_token::ID
        || destination.executable
        || token.key != &spl_token::ID
        || !token.executable
        || system.key != &system_program::ID
        || !system.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    let (mut record, bump) = bound_business_state(program_id, business, asset, authority)?;
    if record.closed {
        return Err(ProgramError::Custom(105));
    }
    if record.ownership_epoch != u64::from_le_bytes(data[9..17].try_into().unwrap()) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, authority.key)?;
    let nft = NftAccounts {
        mint: nft_mint,
        token: asset,
        metadata,
        edition,
        program: metadata_program,
        associated,
        instructions,
    };
    nft.validate(&record.nft, owner.key)?;
    nft.verify_mint(authority.key, 1)?;
    let mut treasury =
        crate::treasury::ready_to_finalize(program_id, business, index, owner.key, &record)?;
    if record.tool_installations != 0 {
        return Err(ProgramError::Custom(130));
    }
    if mint.key != &record.stake_mint {
        return Err(ProgramError::InvalidAccountData);
    }
    let mint_before: [u8; Mint::LEN] = mint
        .try_borrow_data()?
        .as_ref()
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let parsed_mint = Mint::unpack(&mint_before)?;
    let mut expected_vault = stake_vault(vault, &record)?;
    let mut expected_destination = TokenAccount::unpack(&destination.try_borrow_data()?)?;
    if expected_destination.owner != *owner.key
        || expected_destination.mint != record.stake_mint
        || expected_destination.state != AccountState::Initialized
        || expected_destination.is_native.is_some()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let refund = expected_vault.amount;
    expected_destination.amount = expected_destination
        .amount
        .checked_add(refund)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    expected_vault.amount = 0;
    let rent = read_rent()?;
    let retained_rent = rent.minimum_balance(BUSINESS_LEN);
    let retained_index_rent = rent.minimum_balance(crate::treasury::INDEX_LEN);
    let index_surplus = index
        .try_lamports()?
        .checked_sub(retained_index_rent)
        .ok_or(ProgramError::InvalidAccountData)?;
    let business_surplus = business
        .try_lamports()?
        .checked_sub(retained_rent)
        .ok_or(ProgramError::InvalidAccountData)?;
    let owner_before = owner.try_lamports()?;
    let metadata_rent = rent.minimum_balance(metadata.data_len());
    let retained_metadata_fees = metadata
        .try_lamports()?
        .checked_sub(metadata_rent)
        .ok_or(ProgramError::InvalidAccountData)?;
    let edition_before = edition.try_lamports()?;
    let nft_refund = asset
        .try_lamports()?
        .checked_add(metadata_rent)
        .and_then(|amount| amount.checked_add(edition_before))
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let authority_before = authority.try_lamports()?;
    let vault_before = vault.try_lamports()?;
    let destination_lamports = destination.try_lamports()?;
    let seeds: &[&[u8]] = &[AUTHORITY_SEED, business.key.as_ref(), &[bump]];
    invoke(
        &spl_token::instruction::transfer_checked(
            &spl_token::ID,
            vault.key,
            mint.key,
            destination.key,
            authority.key,
            &[],
            refund,
            parsed_mint.decimals,
        )?,
        &[
            vault.clone(),
            mint.clone(),
            destination.clone(),
            authority.clone(),
            token.clone(),
        ],
        &[seeds],
    )?;
    if TokenAccount::unpack(&vault.try_borrow_data()?)? != expected_vault
        || TokenAccount::unpack(&destination.try_borrow_data()?)? != expected_destination
    {
        return Err(ProgramError::InvalidAccountData);
    }
    invoke(
        &nft.unlock(owner.key, authority.key, owner.key),
        accounts,
        &[seeds],
    )?;
    nft::verify_unlocked(asset, owner.key, authority.key)?;
    invoke(&nft.burn(owner.key), accounts, &[])?;
    for account in [asset, edition] {
        if account.try_lamports()? != 0 || !empty_system_account(account) {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    // Token Metadata retains fees in a one-byte Uninitialized tombstone.
    if metadata.try_lamports()? != retained_metadata_fees
        || if retained_metadata_fees == 0 {
            !empty_system_account(metadata)
        } else {
            metadata.owner != &nft::ID || metadata.try_borrow_data()?.as_ref() != [0]
        }
    {
        return Err(ProgramError::InvalidAccountData);
    }
    nft.verify_mint(authority.key, 0)?;
    invoke(
        &spl_token::instruction::close_account(
            &spl_token::ID,
            vault.key,
            owner.key,
            authority.key,
            &[],
        )?,
        &[
            vault.clone(),
            owner.clone(),
            authority.clone(),
            token.clone(),
        ],
        &[seeds],
    )?;
    if vault.try_lamports()? != 0 || !empty_system_account(vault) {
        return Err(ProgramError::InvalidAccountData);
    }
    if authority_before > 0 {
        invoke(
            &solana_system_interface::instruction::transfer(
                authority.key,
                owner.key,
                authority_before,
            ),
            &[authority.clone(), owner.clone(), system.clone()],
            &[seeds],
        )?;
    }
    let owner_after = owner
        .try_lamports()?
        .checked_add(business_surplus)
        .and_then(|amount| amount.checked_add(index_surplus))
        .ok_or(ProgramError::ArithmeticOverflow)?;
    **business.try_borrow_mut_lamports()? = retained_rent;
    **index.try_borrow_mut_lamports()? = retained_index_rent;
    **owner.try_borrow_mut_lamports()? = owner_after;
    let expected_owner = nft_refund
        .checked_add(vault_before)
        .and_then(|amount| amount.checked_add(authority_before))
        .and_then(|amount| amount.checked_add(business_surplus))
        .and_then(|amount| amount.checked_add(index_surplus))
        .and_then(|amount| amount.checked_add(owner_before))
        .ok_or(ProgramError::ArithmeticOverflow)?;
    if owner_after != expected_owner
        || authority.try_lamports()? != 0
        || destination.try_lamports()? != destination_lamports
        || TokenAccount::unpack(&destination.try_borrow_data()?)? != expected_destination
        || mint.try_borrow_data()?.as_ref() != mint_before
    {
        return Err(ProgramError::InvalidAccountData);
    }
    record.closed = true;
    record.closing = false;
    treasury.closed = true;
    treasury.closing = false;
    index
        .try_borrow_mut_data()?
        .copy_from_slice(&treasury.encode()?);
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&record.encode()?);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::account;
    use borsh::BorshSerialize;
    use mpl_token_metadata::{
        accounts::{MasterEdition, Metadata},
        types::{Key, TokenStandard},
    };
    use solana_program_option::COption;

    fn asset_bytes(owner: Pubkey, authority: Pubkey, mint: Pubkey) -> Vec<u8> {
        let mut bytes = vec![0; TokenAccount::LEN];
        TokenAccount::pack(
            TokenAccount {
                owner,
                mint,
                amount: 1,
                state: AccountState::Frozen,
                delegate: COption::Some(authority),
                delegated_amount: 1,
                ..TokenAccount::default()
            },
            &mut bytes,
        )
        .unwrap();
        bytes
    }

    fn nft_support(record: &BusinessRecord) -> Vec<AccountInfo<'static>> {
        let edition_key = MasterEdition::find_pda(&record.nft).0;
        let mut mint = vec![0; Mint::LEN];
        Mint::pack(
            Mint {
                supply: 1,
                decimals: 0,
                is_initialized: true,
                mint_authority: COption::Some(edition_key),
                freeze_authority: COption::Some(edition_key),
            },
            &mut mint,
        )
        .unwrap();
        let metadata = Metadata {
            key: Key::MetadataV1,
            update_authority: record.authority,
            mint: record.nft,
            name: "fixture".into(),
            symbol: String::new(),
            uri: "urn:fixture".into(),
            seller_fee_basis_points: 0,
            creators: None,
            primary_sale_happened: false,
            is_mutable: true,
            edition_nonce: None,
            token_standard: Some(TokenStandard::NonFungible),
            collection: None,
            uses: None,
            collection_details: None,
            programmable_config: None,
        }
        .try_to_vec()
        .unwrap();
        let edition = MasterEdition {
            key: Key::MasterEditionV2,
            supply: 0,
            max_supply: Some(0),
        }
        .try_to_vec()
        .unwrap();
        vec![
            account(
                record.nft,
                spl_token::ID,
                10_000_000,
                mint,
                false,
                true,
                false,
            ),
            account(
                Metadata::find_pda(&record.nft).0,
                nft::ID,
                10_000_000,
                metadata,
                false,
                true,
                false,
            ),
            account(
                edition_key,
                nft::ID,
                10_000_000,
                edition,
                false,
                true,
                false,
            ),
            account(
                crate::treasury::ASSOCIATED_TOKEN,
                system_program::ID,
                0,
                vec![],
                false,
                false,
                true,
            ),
            account(
                solana_sdk_ids::sysvar::instructions::ID,
                solana_sdk_ids::sysvar::ID,
                0,
                vec![],
                false,
                false,
                false,
            ),
        ]
    }

    pub(crate) fn transfer_accounts(
        epoch: u64,
    ) -> (Pubkey, Vec<AccountInfo<'static>>, BusinessRecord) {
        let program = Pubkey::new_from_array([42; 32]);
        let owner = Pubkey::new_unique();
        let recipient = (1..=255)
            .map(|byte| Pubkey::new_from_array([byte; 32]))
            .find(|key| key.is_on_curve())
            .unwrap();
        let business = Pubkey::find_program_address(
            &[BUSINESS_SEED, owner.as_ref(), &0u64.to_le_bytes()],
            &program,
        )
        .0;
        let derive = |seed| Pubkey::find_program_address(&[seed, business.as_ref()], &program).0;
        let record = BusinessRecord {
            creator: owner,
            nonce: 0,
            nft: derive(ASSET_SEED),
            nft_owner: owner,
            stake_mint: Pubkey::new_unique(),
            stake_vault: derive(STAKE_SEED),
            authority: derive(AUTHORITY_SEED),
            stake_amount: 1,
            ownership_epoch: epoch,
            closed: false,
            treasury_enabled: false,
            closing: false,
            tools_enabled: false,
            tool_installations: 0,
            tool_nonce: 0,
        };
        let mut config = crate::tests::sample();
        config.paused = false;
        let mut accounts = vec![
            account(
                owner,
                system_program::ID,
                10_000_000,
                vec![],
                true,
                true,
                false,
            ),
            account(
                Pubkey::find_program_address(&[CONFIG_SEED], &program).0,
                program,
                10_000_000,
                config.encode().unwrap().to_vec(),
                false,
                false,
                false,
            ),
            account(
                business,
                program,
                10_000_000,
                record.encode().unwrap().to_vec(),
                false,
                true,
                false,
            ),
            account(
                nft::token_address(&record.nft, &owner),
                spl_token::ID,
                10_000_000,
                asset_bytes(owner, record.authority, record.nft),
                false,
                true,
                false,
            ),
            account(
                record.authority,
                system_program::ID,
                0,
                vec![],
                false,
                false,
                false,
            ),
            account(recipient, system_program::ID, 0, vec![], true, false, false),
            account(nft::ID, system_program::ID, 0, vec![], false, false, true),
            account(
                system_program::ID,
                system_program::ID,
                0,
                vec![],
                false,
                false,
                true,
            ),
        ];
        let mut support = nft_support(&record);
        accounts.extend(support.drain(..3));
        let mut destination =
            TokenAccount::unpack(&asset_bytes(recipient, record.authority, record.nft)).unwrap();
        destination.amount = 0;
        destination.delegate = COption::None;
        destination.delegated_amount = 0;
        destination.state = AccountState::Initialized;
        let mut bytes = vec![0; TokenAccount::LEN];
        TokenAccount::pack(destination, &mut bytes).unwrap();
        accounts.push(account(
            nft::token_address(&record.nft, &recipient),
            spl_token::ID,
            10_000_000,
            bytes,
            false,
            true,
            false,
        ));
        accounts.push(account(
            spl_token::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        ));
        accounts.extend(support);
        (program, accounts, record)
    }

    fn transfer_data(epoch: u64) -> [u8; 17] {
        let mut bytes = [0; 17];
        bytes[0] = TRANSFER_TAG;
        bytes[9..].copy_from_slice(&epoch.to_le_bytes());
        bytes
    }

    fn top_up_data(amount: u64) -> [u8; 25] {
        let mut bytes = [0; 25];
        bytes[0] = TOP_UP_TAG;
        bytes[9..17].copy_from_slice(&7u64.to_le_bytes());
        bytes[17..25].copy_from_slice(&amount.to_le_bytes());
        bytes
    }

    fn dissolve_data(epoch: u64) -> [u8; 17] {
        let mut bytes = transfer_data(epoch);
        bytes[0] = DISSOLVE_TAG;
        bytes
    }

    fn dissolve_accounts(epoch: u64) -> (Pubkey, Vec<AccountInfo<'static>>, BusinessRecord) {
        let (program, mut accounts, mut record) = top_up_accounts(1, 2, 3, 7);
        record.ownership_epoch = epoch;
        record.treasury_enabled = true;
        record.closing = true;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&record.encode().unwrap());
        let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
        config.paused = true;
        config.wm_mint = Pubkey::new_unique();
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&config.encode().unwrap());
        accounts[4].is_writable = true;
        **accounts[4].try_borrow_mut_lamports().unwrap() = 10_000;
        accounts.push(account(
            nft::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        ));
        accounts.push(account(
            system_program::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        ));
        let index = crate::treasury::TreasuryIndex {
            business: *accounts[2].key,
            open_vaults: 0,
            revision: 1,
            beneficiary: *accounts[0].key,
            epoch,
            closing: true,
            closed: false,
        };
        accounts.push(account(
            Pubkey::find_program_address(
                &[crate::treasury::INDEX_SEED, accounts[2].key.as_ref()],
                &program,
            )
            .0,
            program,
            10_000_000,
            index.encode().unwrap().to_vec(),
            false,
            true,
            false,
        ));
        accounts.extend(nft_support(&record));
        (program, accounts, record)
    }

    fn mock_nft(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> ProgramResult {
        let get = |index: usize| {
            infos
                .iter()
                .find(|info| info.key == &instruction.accounts[index].pubkey)
                .unwrap()
        };
        match instruction.data[0] {
            46 | 47 => {
                assert_eq!(seeds.len(), 1);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &Pubkey::new_from_array([42; 32]))
                        .unwrap(),
                    *get(0).key
                );
                let mut token = TokenAccount::unpack(&get(2).try_borrow_data()?)?;
                token.state = if instruction.data[0] == 46 {
                    AccountState::Frozen
                } else {
                    AccountState::Initialized
                };
                TokenAccount::pack(token, &mut get(2).try_borrow_mut_data()?)?;
            }
            49 => {
                let mut source = TokenAccount::unpack(&get(0).try_borrow_data()?)?;
                let mut destination = TokenAccount::unpack(&get(2).try_borrow_data()?)?;
                source.amount = 0;
                source.delegate = COption::None;
                source.delegated_amount = 0;
                destination.amount = 1;
                TokenAccount::pack(source, &mut get(0).try_borrow_mut_data()?)?;
                TokenAccount::pack(destination, &mut get(2).try_borrow_mut_data()?)?;
            }
            44 => {
                assert!(get(7).is_signer);
                let mut token = TokenAccount::unpack(&get(6).try_borrow_data()?)?;
                token.delegate = COption::Some(*get(1).key);
                token.delegated_amount = 1;
                TokenAccount::pack(token, &mut get(6).try_borrow_mut_data()?)?;
            }
            41 => {
                assert!(seeds.is_empty());
                let mut mint = Mint::unpack(&get(4).try_borrow_data()?)?;
                mint.supply = 0;
                Mint::pack(mint, &mut get(4).try_borrow_mut_data()?)?;
                for index in [2, 3, 5] {
                    let refund = if index == 2 {
                        Rent::default().minimum_balance(get(index).data_len())
                    } else {
                        get(index).try_lamports()?
                    };
                    **get(0).try_borrow_mut_lamports()? += refund;
                    **get(index).try_borrow_mut_lamports()? -= refund;
                    if get(index).try_lamports()? == 0 {
                        *get(index).try_borrow_mut_data()? = Box::leak(vec![].into_boxed_slice());
                        get(index).assign(&system_program::ID);
                    } else {
                        *get(index).try_borrow_mut_data()? = Box::leak(vec![0].into_boxed_slice());
                    }
                }
            }
            _ => panic!("unexpected NFT instruction"),
        }
        Ok(())
    }

    #[cfg(feature = "sovereign-settlement-fixture")]
    pub(crate) fn set_owner(accounts: &mut [AccountInfo<'static>], owner: Pubkey) {
        let mut record = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
        record.nft_owner = owner;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&record.encode().unwrap());
        accounts[3].key = Box::leak(Box::new(nft::token_address(&record.nft, &owner)));
        accounts[3]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&asset_bytes(owner, record.authority, record.nft));
    }

    fn mock_dissolution(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> ProgramResult {
        if instruction.program_id == nft::ID {
            return mock_nft(instruction, infos, seeds);
        }
        assert_eq!(seeds.len(), 1);
        let authority =
            Pubkey::create_program_address(seeds[0], &Pubkey::new_from_array([42; 32])).unwrap();
        if instruction.program_id == spl_token::ID {
            match spl_token::instruction::TokenInstruction::unpack(&instruction.data)? {
                spl_token::instruction::TokenInstruction::TransferChecked { amount, decimals } => {
                    assert_eq!(decimals, 9);
                    assert_eq!(authority, *infos[3].key);
                    let mut vault = TokenAccount::unpack(&infos[0].try_borrow_data()?)?;
                    let mut destination = TokenAccount::unpack(&infos[2].try_borrow_data()?)?;
                    vault.amount -= amount;
                    destination.amount += amount;
                    TokenAccount::pack(vault, &mut infos[0].try_borrow_mut_data()?)?;
                    TokenAccount::pack(destination, &mut infos[2].try_borrow_mut_data()?)?;
                }
                spl_token::instruction::TokenInstruction::CloseAccount => {
                    assert_eq!(authority, *infos[2].key);
                    assert_eq!(
                        TokenAccount::unpack(&infos[0].try_borrow_data()?)?.amount,
                        0
                    );
                    let rent = infos[0].try_lamports()?;
                    **infos[1].try_borrow_mut_lamports()? += rent;
                    **infos[0].try_borrow_mut_lamports()? = 0;
                    *infos[0].try_borrow_mut_data()? = Box::leak(vec![].into_boxed_slice());
                    infos[0].assign(&system_program::ID);
                }
                _ => panic!("unexpected token instruction"),
            }
        } else {
            assert_eq!(instruction.program_id, system_program::ID);
            assert_eq!(authority, *infos[0].key);
            let amount = infos[0].try_lamports()?;
            **infos[1].try_borrow_mut_lamports()? += amount;
            **infos[0].try_borrow_mut_lamports()? = 0;
        }
        Ok(())
    }

    #[test]
    fn dissolution_lengths_and_destination_overflow_reject_before_cpi() {
        for length in 0..=64 {
            if length != 17 {
                assert_eq!(
                    dissolve(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![DISSOLVE_TAG; length],
                        || panic!("invalid length must not read rent"),
                        |_, _, _| panic!("invalid length must not invoke")
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
        let (program, accounts, _) = dissolve_accounts(7);
        let mut destination =
            TokenAccount::unpack(&accounts[6].try_borrow_data().unwrap()).unwrap();
        destination.amount = u64::MAX;
        TokenAccount::pack(destination, &mut accounts[6].try_borrow_mut_data().unwrap()).unwrap();
        assert_eq!(
            dissolve(
                &program,
                &accounts,
                &dissolve_data(7),
                || Ok(Rent::default()),
                |_, _, _| panic!("overflow must not invoke")
            ),
            Err(ProgramError::ArithmeticOverflow)
        );
    }

    #[test]
    fn dissolution_failure_and_noop_cpi_never_mark_closed() {
        for stage in 1..=5 {
            for noop in [false, true] {
                let (program, accounts, record) = dissolve_accounts(7);
                let mut calls = 0;
                let result = dissolve(
                    &program,
                    &accounts,
                    &dissolve_data(7),
                    || Ok(Rent::default()),
                    |ix, infos, seeds| {
                        calls += 1;
                        if calls == stage {
                            if noop {
                                Ok(())
                            } else {
                                Err(ProgramError::Custom(999))
                            }
                        } else {
                            mock_dissolution(ix, infos, seeds)
                        }
                    },
                );
                assert_eq!(
                    result,
                    Err(if noop {
                        ProgramError::InvalidAccountData
                    } else {
                        ProgramError::Custom(999)
                    })
                );
                assert_eq!(
                    accounts[2].try_borrow_data().unwrap().as_ref(),
                    record.encode().unwrap()
                );
            }
        }
    }

    #[test]
    fn dissolution_preserves_terminal_history_and_refunds_recorded_mint() {
        for (epoch, fees) in [(0, 0), (u64::MAX, 1_000_000)] {
            let (program, accounts, mut record) = dissolve_accounts(epoch);
            let metadata_rent = Rent::default().minimum_balance(accounts[13].data_len());
            **accounts[13].try_borrow_mut_lamports().unwrap() = metadata_rent + fees;
            let before = accounts[0].try_lamports().unwrap();
            let recovered = [2, 3, 4, 7, 11, 13, 14]
                .iter()
                .map(|index| accounts[*index].try_lamports().unwrap())
                .sum::<u64>()
                - Rent::default().minimum_balance(BUSINESS_LEN)
                - Rent::default().minimum_balance(crate::treasury::INDEX_LEN)
                - fees;
            dissolve(
                &program,
                &accounts,
                &dissolve_data(epoch),
                || Ok(Rent::default()),
                mock_dissolution,
            )
            .unwrap();
            record.closed = true;
            record.closing = false;
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
            assert_eq!(
                BusinessRecord::decode(&record.encode().unwrap()).unwrap(),
                record
            );
            assert_eq!(accounts[0].try_lamports().unwrap(), before + recovered);
            assert_eq!(accounts[13].try_lamports().unwrap(), fees);
            assert_eq!(
                TokenAccount::unpack(&accounts[6].try_borrow_data().unwrap())
                    .unwrap()
                    .amount,
                10
            );
            assert_eq!(
                bound_business(&program, &accounts[2], &accounts[3], &accounts[4]),
                Err(ProgramError::Custom(105))
            );
        }
    }

    fn top_up_accounts(
        principal: u64,
        requirement: u64,
        source_amount: u64,
        vault_amount: u64,
    ) -> (Pubkey, Vec<AccountInfo<'static>>, BusinessRecord) {
        let (program, mut accounts, mut record) = transfer_accounts(7);
        record.stake_amount = principal;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&record.encode().unwrap());
        let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
        config.wm_mint = record.stake_mint;
        config.creation_stake_units = requirement;
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&config.encode().unwrap());
        accounts.truncate(5);
        let mut mint_bytes = vec![0; Mint::LEN];
        Mint::pack(
            Mint {
                supply: u64::MAX,
                decimals: 9,
                is_initialized: true,
                ..Mint::default()
            },
            &mut mint_bytes,
        )
        .unwrap();
        accounts.push(account(
            record.stake_mint,
            spl_token::ID,
            10_000_000,
            mint_bytes,
            false,
            false,
            false,
        ));
        for (key, owner, amount) in [
            (Pubkey::new_unique(), *accounts[0].key, source_amount),
            (record.stake_vault, record.authority, vault_amount),
        ] {
            let mut data = vec![0; TokenAccount::LEN];
            TokenAccount::pack(
                TokenAccount {
                    mint: record.stake_mint,
                    owner,
                    amount,
                    state: AccountState::Initialized,
                    ..TokenAccount::default()
                },
                &mut data,
            )
            .unwrap();
            accounts.push(account(
                key,
                spl_token::ID,
                10_000_000,
                data,
                false,
                true,
                false,
            ));
        }
        accounts.push(account(
            spl_token::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        ));
        (program, accounts, record)
    }

    #[test]
    fn top_up_lengths_and_arithmetic_reject_before_cpi() {
        for length in 0..=64 {
            if length != 25 {
                assert_eq!(
                    top_up(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![TOP_UP_TAG; length],
                        |_, _, _| panic!("invalid length must not invoke")
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
        for (principal, requirement, source, vault, expected) in [
            (1, 1, 1, 1, ProgramError::Custom(103)),
            (2, 1, 1, 2, ProgramError::Custom(103)),
            (1, 2, 0, 1, ProgramError::InsufficientFunds),
            (1, 2, 1, u64::MAX, ProgramError::ArithmeticOverflow),
            (2, 3, 1, 1, ProgramError::InvalidAccountData),
        ] {
            let (program, accounts, record) =
                top_up_accounts(principal, requirement, source, vault);
            assert_eq!(
                top_up(&program, &accounts, &top_up_data(1), |_, _, _| panic!(
                    "invalid terms must not invoke"
                )),
                Err(expected)
            );
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
        }
    }

    #[test]
    fn top_up_records_only_exact_principal_and_preserves_donations() {
        for (principal, required, surplus) in [
            (1, 2, 0),
            (1, 2, 10),
            (u32::MAX as u64, u32::MAX as u64 + 1, 10),
            (1, u64::MAX, 0),
            (u64::MAX - 2, u64::MAX - 1, 1),
        ] {
            let amount = required - principal;
            let (program, accounts, mut record) =
                top_up_accounts(principal, required, amount, principal + surplus);
            let asset_before = accounts[3].try_borrow_data().unwrap().to_vec();
            let mut calls = 0;
            top_up(
                &program,
                &accounts,
                &top_up_data(amount),
                |ix, infos, seeds| {
                    calls += 1;
                    assert_eq!(ix.program_id, spl_token::ID);
                    assert!(seeds.is_empty());
                    assert_eq!(
                        spl_token::instruction::TokenInstruction::unpack(&ix.data).unwrap(),
                        spl_token::instruction::TokenInstruction::TransferChecked {
                            amount,
                            decimals: 9
                        }
                    );
                    let mut source = TokenAccount::unpack(&infos[0].try_borrow_data()?)?;
                    let mut vault = TokenAccount::unpack(&infos[2].try_borrow_data()?)?;
                    source.amount -= amount;
                    vault.amount += amount;
                    TokenAccount::pack(source, &mut infos[0].try_borrow_mut_data()?)?;
                    TokenAccount::pack(vault, &mut infos[2].try_borrow_mut_data()?)?;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(calls, 1);
            record.stake_amount = required;
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
            assert_eq!(
                accounts[3].try_borrow_data().unwrap().as_ref(),
                asset_before
            );
            assert_eq!(
                TokenAccount::unpack(&accounts[7].try_borrow_data().unwrap())
                    .unwrap()
                    .amount
                    - record.stake_amount,
                surplus
            );
        }
    }

    #[test]
    fn top_up_failed_and_noop_cpi_do_not_record_stake() {
        for noop in [false, true] {
            let (program, accounts, record) = top_up_accounts(1, 2, 1, 9);
            assert_eq!(
                top_up(&program, &accounts, &top_up_data(1), |_, _, _| {
                    if noop {
                        Ok(())
                    } else {
                        Err(ProgramError::Custom(999))
                    }
                }),
                Err(if noop {
                    ProgramError::InvalidAccountData
                } else {
                    ProgramError::Custom(999)
                })
            );
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
        }
    }

    #[test]
    fn transfer_lengths_and_epoch_overflow_reject_before_cpi() {
        for length in 0..=64 {
            if length != 17 {
                assert_eq!(
                    transfer(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![TRANSFER_TAG; length],
                        |_, _, _| panic!("invalid length must not invoke")
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
        let (program, accounts, _) = transfer_accounts(u64::MAX);
        assert_eq!(
            transfer(
                &program,
                &accounts,
                &transfer_data(u64::MAX),
                |_, _, _| panic!("overflow must not invoke")
            ),
            Err(ProgramError::ArithmeticOverflow)
        );
    }

    #[test]
    fn transfer_cpi_failure_and_noop_do_not_advance_epoch() {
        for noop in [false, true] {
            let (program, accounts, record) = transfer_accounts(7);
            let result = transfer(&program, &accounts, &transfer_data(7), |_, _, _| {
                if noop {
                    Ok(())
                } else {
                    Err(ProgramError::Custom(999))
                }
            });
            assert_eq!(
                result,
                Err(if noop {
                    ProgramError::InvalidAccountData
                } else {
                    ProgramError::Custom(999)
                })
            );
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
        }
    }

    #[test]
    fn transfer_requires_recipient_signature_before_cpi() {
        let (program, mut accounts, record) = transfer_accounts(7);
        accounts[5].is_signer = false;
        assert_eq!(
            transfer(&program, &accounts, &transfer_data(7), |_, _, _| panic!(
                "recipient must accept before CPI"
            )),
            Err(ProgramError::MissingRequiredSignature)
        );
        assert_eq!(
            accounts[2].try_borrow_data().unwrap().as_ref(),
            record.encode().unwrap()
        );
    }

    #[test]
    fn creation_explicitly_supplies_legacy_token_program() {
        let (_, accounts, record) = transfer_accounts(0);
        let nft = NftAccounts {
            mint: &accounts[8],
            token: &accounts[3],
            metadata: &accounts[9],
            edition: &accounts[10],
            program: &accounts[6],
            associated: &accounts[13],
            instructions: &accounts[14],
        };
        let instructions = nft.create(accounts[0].key, &record.authority, record.nonce);
        assert_eq!(instructions[0].accounts[8].pubkey, spl_token::ID);
    }

    #[test]
    fn dissolution_rejects_corrupted_metadata_fee_tombstones() {
        for corruption in 0..3 {
            let (program, accounts, record) = dissolve_accounts(0);
            assert_eq!(
                dissolve(
                    &program,
                    &accounts,
                    &dissolve_data(0),
                    || Ok(Rent::default()),
                    |ix, infos, seeds| {
                        mock_dissolution(ix, infos, seeds)?;
                        if ix.program_id == nft::ID && ix.data[0] == 41 {
                            match corruption {
                                0 => accounts[13].try_borrow_mut_data()?[0] = 4,
                                1 => **accounts[13].try_borrow_mut_lamports()? += 1,
                                _ => accounts[13].assign(&spl_token::ID),
                            }
                        }
                        Ok(())
                    },
                ),
                Err(ProgramError::InvalidAccountData),
            );
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap(),
            );
        }
    }

    #[test]
    fn partial_transfer_cpis_cannot_advance_owner_or_epoch() {
        for skipped in 1..=4 {
            let (program, accounts, record) = transfer_accounts(7);
            let mut calls = 0;
            assert_eq!(
                transfer(
                    &program,
                    &accounts,
                    &transfer_data(7),
                    |ix, infos, seeds| {
                        calls += 1;
                        if calls == skipped {
                            Ok(())
                        } else {
                            mock_nft(ix, infos, seeds)
                        }
                    }
                ),
                Err(ProgramError::InvalidAccountData)
            );
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
        }
    }

    #[test]
    fn transfer_advances_only_epoch_and_checks_pda_signing() {
        for epoch in [0, 1, u32::MAX as u64, u64::MAX - 1] {
            let (program, accounts, mut record) = transfer_accounts(epoch);
            let mut calls = 0;
            transfer(
                &program,
                &accounts,
                &transfer_data(epoch),
                |ix, infos, seeds| {
                    calls += 1;
                    assert_eq!(ix.program_id, nft::ID);
                    assert!(infos[5].is_signer);
                    mock_nft(ix, infos, seeds)
                },
            )
            .unwrap();
            assert_eq!(calls, 4);
            record.ownership_epoch += 1;
            record.nft_owner = *accounts[5].key;
            assert_eq!(
                accounts[2].try_borrow_data().unwrap().as_ref(),
                record.encode().unwrap()
            );
        }
    }

    #[test]
    fn asset_parser_rejects_truncations_and_foreign_programs() {
        let owner = Pubkey::new_unique();
        let authority = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let bytes = asset_bytes(owner, authority, mint);
        let key = nft::token_address(&mint, &owner);
        let asset = account(
            key,
            spl_token::ID,
            10_000_000,
            bytes.clone(),
            false,
            true,
            false,
        );
        assert_eq!(verify_asset(&asset, &owner, &authority), Ok(()));
        for length in 0..bytes.len() {
            let asset = account(
                key,
                spl_token::ID,
                10_000_000,
                bytes[..length].to_vec(),
                false,
                true,
                false,
            );
            assert!(verify_asset(&asset, &owner, &authority).is_err());
        }
        asset.assign(&system_program::ID);
        assert!(verify_asset(&asset, &owner, &authority).is_err());
    }

    #[test]
    fn asset_policy_rejects_wrong_owner_authority_and_invalid_token_controls() {
        let owner = Pubkey::new_unique();
        let authority = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let bytes = asset_bytes(owner, authority, mint);
        let asset = account(
            nft::token_address(&mint, &owner),
            spl_token::ID,
            10_000_000,
            bytes.clone(),
            false,
            true,
            false,
        );
        assert!(verify_asset(&asset, &Pubkey::new_unique(), &authority).is_err());
        assert!(verify_asset(&asset, &owner, &Pubkey::new_unique()).is_err());
        for index in 0..8 {
            let mut token = TokenAccount::unpack(&bytes).unwrap();
            match index {
                0 => token.state = AccountState::Initialized,
                1 => token.delegate = COption::None,
                2 => token.delegated_amount = 0,
                3 => token.amount = 0,
                4 => token.amount = 2,
                5 => token.close_authority = COption::Some(authority),
                6 => token.is_native = COption::Some(1),
                _ => token.mint = Pubkey::new_unique(),
            };
            TokenAccount::pack(token, &mut asset.try_borrow_mut_data().unwrap()).unwrap();
            assert!(verify_asset(&asset, &owner, &authority).is_err());
        }
    }

    fn sample(value: u64) -> BusinessRecord {
        BusinessRecord {
            creator: Pubkey::new_unique(),
            nonce: value,
            nft: Pubkey::new_unique(),
            nft_owner: Pubkey::new_unique(),
            stake_mint: Pubkey::new_unique(),
            stake_vault: Pubkey::new_unique(),
            authority: Pubkey::new_unique(),
            stake_amount: value,
            ownership_epoch: value,
            closed: false,
            treasury_enabled: false,
            closing: false,
            tools_enabled: false,
            tool_installations: 0,
            tool_nonce: 0,
        }
    }

    #[test]
    fn record_roundtrips_integer_boundaries() {
        for value in [1, u16::MAX as u64, u32::MAX as u64, u64::MAX] {
            for closed in [false, true] {
                let mut record = sample(value);
                record.closed = closed;
                assert_eq!(
                    BusinessRecord::decode(&record.encode().unwrap()).unwrap(),
                    record
                );
            }
        }
        assert!(sample(0).encode().is_err());
    }

    #[test]
    fn record_rejects_invalid_shapes_and_reserved_bytes() {
        let record = sample(1);
        let bytes = record.encode().unwrap();
        let mut legacy = bytes;
        legacy[..8].copy_from_slice(b"WMBUS001");
        assert!(BusinessRecord::decode(&legacy).is_err());
        for length in 0..=BUSINESS_LEN + 1 {
            if length != BUSINESS_LEN {
                assert!(BusinessRecord::decode(&vec![0; length]).is_err());
            }
        }
        for index in (0..9).chain(193..208).chain(240..BUSINESS_LEN) {
            let mut changed = bytes;
            changed[index] ^= 1;
            assert!(BusinessRecord::decode(&changed).is_err());
        }
        for start in [9, 49, 81, 113, 145, 208] {
            let mut changed = bytes;
            changed[start..start + 32].fill(0);
            assert!(BusinessRecord::decode(&changed).is_err());
        }
    }

    #[test]
    fn instruction_rejects_all_wrong_lengths_before_accounts() {
        for length in 0..=64 {
            if length != 17 {
                assert_eq!(
                    establish(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![ESTABLISH_TAG; length],
                        || panic!("must not read rent"),
                        |_, _, _| panic!("must not invoke")
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
    }
}
