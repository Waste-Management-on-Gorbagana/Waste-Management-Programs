use crate::{
    assets::{bound_policy, mint_profile},
    business::{
        allocate, bound_business_state, empty_system_account, verify_asset, BusinessRecord,
        AUTHORITY_SEED,
    },
    state::{Config, CONFIG_SEED},
};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::rent::Rent;
use spl_token_2022::{
    extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions},
    state::{Account as TokenAccount, AccountState, Mint},
};

pub const DEPOSIT: u8 = 14;
pub const WITHDRAW: u8 = 15;
pub const BEGIN_CLOSE: u8 = 16;
pub const REFUND: u8 = 17;
pub const RECOVER: u8 = 18;
pub const NATIVE_DEPOSIT: u8 = 19;
pub const NATIVE_WITHDRAW: u8 = 20;
pub const NATIVE_RECOVER: u8 = 21;
pub const INDEX_SEED: &[u8] = b"business-treasury";
pub const VAULT_RECORD_SEED: &[u8] = b"treasury-vault";
pub const INDEX_LEN: usize = 128;
pub const VAULT_RECORD_LEN: usize = 112;
pub const ASSOCIATED_TOKEN: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
type Invoke<'a, 'info> =
    dyn FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult + 'a;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreasuryIndex {
    pub business: Pubkey,
    pub open_vaults: u64,
    pub revision: u64,
    pub beneficiary: Pubkey,
    pub epoch: u64,
    pub closing: bool,
    pub closed: bool,
}

impl TreasuryIndex {
    pub fn encode(&self) -> Result<[u8; INDEX_LEN], ProgramError> {
        if self.business == Pubkey::default()
            || self.revision == 0
            || (self.closing && self.closed)
            || ((self.closing || self.closed) == (self.beneficiary == Pubkey::default()))
            || (!self.closing && !self.closed && self.epoch != 0)
            || (self.closed && self.open_vaults != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; INDEX_LEN];
        bytes[..8].copy_from_slice(b"WMTRE001");
        bytes[8] = 1;
        bytes[9] = if self.closed {
            3
        } else if self.closing {
            2
        } else {
            1
        };
        bytes[10..42].copy_from_slice(self.business.as_ref());
        bytes[42..50].copy_from_slice(&self.open_vaults.to_le_bytes());
        bytes[50..58].copy_from_slice(&self.revision.to_le_bytes());
        bytes[58..90].copy_from_slice(self.beneficiary.as_ref());
        bytes[90..98].copy_from_slice(&self.epoch.to_le_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != INDEX_LEN
            || &bytes[..8] != b"WMTRE001"
            || bytes[8] != 1
            || !matches!(bytes[9], 1..=3)
            || bytes[98..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let index = Self {
            business: Pubkey::new_from_array(bytes[10..42].try_into().unwrap()),
            open_vaults: u64::from_le_bytes(bytes[42..50].try_into().unwrap()),
            revision: u64::from_le_bytes(bytes[50..58].try_into().unwrap()),
            beneficiary: Pubkey::new_from_array(bytes[58..90].try_into().unwrap()),
            epoch: u64::from_le_bytes(bytes[90..98].try_into().unwrap()),
            closing: bytes[9] == 2,
            closed: bytes[9] == 3,
        };
        index.encode()?;
        Ok(index)
    }
}

pub fn bound_index(
    program: &Pubkey,
    business: &AccountInfo<'_>,
    index: &AccountInfo<'_>,
) -> Result<TreasuryIndex, ProgramError> {
    if index.owner != program
        || index.executable
        || index.is_signer
        || index.key
            != &Pubkey::find_program_address(&[INDEX_SEED, business.key.as_ref()], program).0
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let state = TreasuryIndex::decode(&index.try_borrow_data()?)?;
    if state.business != *business.key {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(state)
}

pub(crate) fn ready_to_finalize(
    program: &Pubkey,
    business: &AccountInfo<'_>,
    index: &AccountInfo<'_>,
    owner: &Pubkey,
    record: &BusinessRecord,
) -> Result<TreasuryIndex, ProgramError> {
    let state = bound_index(program, business, index)?;
    if !index.is_writable
        || !record.treasury_enabled
        || !record.closing
        || !state.closing
        || state.closed
        || state.beneficiary != *owner
        || state.epoch != record.ownership_epoch
    {
        return Err(ProgramError::Custom(121));
    }
    if state.open_vaults != 0 {
        return Err(ProgramError::Custom(122));
    }
    Ok(state)
}

pub fn vault_address(authority: &Pubkey, mint: &Pubkey, token: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[authority.as_ref(), token.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN,
    )
    .0
}

pub(crate) fn vault_record_bytes(
    business: &Pubkey,
    mint: &Pubkey,
    token: &Pubkey,
) -> [u8; VAULT_RECORD_LEN] {
    let mut bytes = [0; VAULT_RECORD_LEN];
    bytes[..8].copy_from_slice(b"WMVLT001");
    bytes[8] = 1;
    bytes[9] = 1;
    bytes[10..42].copy_from_slice(business.as_ref());
    bytes[42..74].copy_from_slice(mint.as_ref());
    bytes[74..106].copy_from_slice(token.as_ref());
    bytes
}

pub(crate) fn check_vault_record(
    program: &Pubkey,
    business: &Pubkey,
    mint: &Pubkey,
    token: &Pubkey,
    record: &AccountInfo<'_>,
) -> ProgramResult {
    if record.owner != program
        || record.executable
        || record.is_signer
        || record.key
            != &Pubkey::find_program_address(
                &[VAULT_RECORD_SEED, business.as_ref(), mint.as_ref()],
                program,
            )
            .0
        || record.try_borrow_data()?.as_ref() != vault_record_bytes(business, mint, token)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

pub(crate) fn token_account(
    account: &AccountInfo<'_>,
    mint: &AccountInfo<'_>,
    owner: &Pubkey,
    custody: bool,
) -> Result<TokenAccount, ProgramError> {
    if account.owner != mint.owner
        || account.executable
        || account.is_signer
        || account.data_len() > 170
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let bytes = account.try_borrow_data()?;
    let state = if mint.owner == &spl_token::ID {
        TokenAccount::unpack(&bytes)?
    } else if mint.owner == &spl_token_2022::ID {
        let parsed = StateWithExtensions::<TokenAccount>::unpack(&bytes)?;
        let types = parsed.get_extension_types()?;
        if !types.is_empty() && types != [ExtensionType::ImmutableOwner] {
            return Err(ProgramError::InvalidAccountData);
        }
        if !types.is_empty() {
            parsed.get_extension::<spl_token_2022::extension::immutable_owner::ImmutableOwner>()?;
        }
        parsed.base
    } else {
        return Err(ProgramError::IncorrectProgramId);
    };
    if state.mint != *mint.key
        || state.owner != *owner
        || state.state != AccountState::Initialized
        || state.is_native.is_some()
        || (custody
            && (state.delegate.is_some()
                || state.delegated_amount != 0
                || state.close_authority.is_some()))
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(state)
}

pub(crate) fn exit_mint(
    mint: &AccountInfo<'_>,
    token: &AccountInfo<'_>,
) -> Result<u8, ProgramError> {
    if mint.executable
        || mint.is_writable
        || mint.is_signer
        || token.key != mint.owner
        || !token.executable
        || token.is_writable
        || token.is_signer
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let bytes = mint.try_borrow_data()?;
    if mint.owner == &spl_token::ID {
        return Ok(Mint::unpack(&bytes)?.decimals);
    }
    if mint.owner != &spl_token_2022::ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let parsed = StateWithExtensions::<Mint>::unpack(&bytes)?;
    let types = parsed.get_extension_types()?;
    if !(types.is_empty()
        || (types.len() == 2
            && types.contains(&ExtensionType::MetadataPointer)
            && types.contains(&ExtensionType::TokenMetadata)))
    {
        return Err(ProgramError::InvalidAccountData);
    }
    // Display metadata and retired approval snapshots must not obstruct exits.
    Ok(parsed.base.decimals)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn move_tokens<'info>(
    source: &AccountInfo<'info>,
    destination: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    signer: &AccountInfo<'info>,
    token: &AccountInfo<'info>,
    amount: u64,
    decimals: u8,
    seeds: &[&[&[u8]]],
    invoke: &mut Invoke<'_, 'info>,
) -> ProgramResult {
    let mut source_expected = source.try_borrow_data()?.to_vec();
    let mut destination_expected = destination.try_borrow_data()?.to_vec();
    let from = u64::from_le_bytes(source_expected[64..72].try_into().unwrap());
    let to = u64::from_le_bytes(destination_expected[64..72].try_into().unwrap());
    source_expected[64..72].copy_from_slice(
        &from
            .checked_sub(amount)
            .ok_or(ProgramError::InsufficientFunds)?
            .to_le_bytes(),
    );
    destination_expected[64..72].copy_from_slice(
        &to.checked_add(amount)
            .ok_or(ProgramError::ArithmeticOverflow)?
            .to_le_bytes(),
    );
    let native = [source.lamports(), destination.lamports(), signer.lamports()];
    let mint_hash = solana_sha256_hasher::hash(&mint.try_borrow_data()?);
    if amount != 0 {
        invoke(
            &spl_token_2022::instruction::transfer_checked(
                token.key,
                source.key,
                mint.key,
                destination.key,
                signer.key,
                &[],
                amount,
                decimals,
            )?,
            &[
                source.clone(),
                mint.clone(),
                destination.clone(),
                signer.clone(),
                token.clone(),
            ],
            seeds,
        )?;
    }
    if source.try_borrow_data()?.as_ref() != source_expected
        || destination.try_borrow_data()?.as_ref() != destination_expected
        || [source.lamports(), destination.lamports(), signer.lamports()] != native
        || solana_sha256_hasher::hash(&mint.try_borrow_data()?) != mint_hash
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

pub(crate) fn close_token<'info>(
    vault: &AccountInfo<'info>,
    owner: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    token: &AccountInfo<'info>,
    seeds: &[&[&[u8]]],
    invoke: &mut Invoke<'_, 'info>,
) -> ProgramResult {
    let expected = owner
        .lamports()
        .checked_add(vault.lamports())
        .ok_or(ProgramError::ArithmeticOverflow)?;
    invoke(
        &spl_token_2022::instruction::close_account(
            token.key,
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
        seeds,
    )?;
    if owner.lamports() != expected || vault.lamports() != 0 || !empty_system_account(vault) {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn move_native<'info>(
    source: &AccountInfo<'info>,
    destination: &AccountInfo<'info>,
    system: &AccountInfo<'info>,
    amount: u64,
    minimum: u64,
    seeds: &[&[&[u8]]],
    invoke: &mut Invoke<'_, 'info>,
) -> ProgramResult {
    if !empty_system_account(source)
        || !empty_system_account(destination)
        || !source.is_writable
        || !destination.is_writable
        || source.key == destination.key
        || system.key != &system_program::ID
        || !system.executable
        || system.is_writable
        || system.is_signer
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if amount == 0 {
        return Err(ProgramError::Custom(127));
    }
    let after_source = source
        .lamports()
        .checked_sub(amount)
        .ok_or(ProgramError::InsufficientFunds)?;
    let after_destination = destination
        .lamports()
        .checked_add(amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    if (after_source != 0 && after_source < minimum) || after_destination < minimum {
        return Err(ProgramError::Custom(126));
    }
    invoke(
        &solana_system_interface::instruction::transfer(source.key, destination.key, amount),
        &[source.clone(), destination.clone(), system.clone()],
        seeds,
    )?;
    if source.lamports() != after_source
        || destination.lamports() != after_destination
        || !empty_system_account(source)
        || !empty_system_account(destination)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn process<'info>(
    program: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    let (length, count) = match data.first() {
        Some(&DEPOSIT) => (41, 14),
        Some(&WITHDRAW) | Some(&REFUND) | Some(&RECOVER) => (33, 11),
        Some(&BEGIN_CLOSE) => (25, 7),
        Some(&NATIVE_DEPOSIT) => (41, 8),
        Some(&NATIVE_WITHDRAW) => (34, 7),
        Some(&NATIVE_RECOVER) => (25, 7),
        _ => return Err(ProgramError::InvalidInstructionData),
    };
    if data.len() != length {
        return Err(ProgramError::InvalidInstructionData);
    }
    let tag = data[0];
    if tag == NATIVE_WITHDRAW && (data[33] > 1 || (data[33] == 1 && data[25..33] != [0; 8])) {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != count {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let initializes_index = matches!(
        tag,
        DEPOSIT | BEGIN_CLOSE | NATIVE_DEPOSIT | NATIVE_WITHDRAW
    );
    let recovering = matches!(tag, RECOVER | NATIVE_RECOVER);
    let [owner, config_account, business, asset, authority, index_account, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if !owner.is_writable
        || !empty_system_account(owner)
        || !index_account.is_writable
        || index_account.executable
        || index_account.is_signer
        || (initializes_index && !business.is_writable)
        || (matches!(tag, NATIVE_DEPOSIT | NATIVE_WITHDRAW | NATIVE_RECOVER)
            && !authority.is_writable)
        || config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program).0
        || config_account.owner != program
        || config_account.executable
        || config_account.is_signer
    {
        return Err(ProgramError::InvalidAccountData);
    }
    for (position, account) in accounts.iter().enumerate() {
        if accounts[..position]
            .iter()
            .any(|prior| prior.key == account.key)
        {
            return Err(ProgramError::InvalidArgument);
        }
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    let (mut record, bump) = bound_business_state(program, business, asset, authority)?;
    if record.ownership_epoch != u64::from_le_bytes(data[9..17].try_into().unwrap()) {
        return Err(ProgramError::Custom(102));
    }
    if recovering {
        if !record.closed {
            return Err(ProgramError::Custom(121));
        }
    } else {
        if record.closed {
            return Err(ProgramError::Custom(105));
        }
        verify_asset(asset, owner.key, authority.key)?;
    }
    if matches!(tag, DEPOSIT | BEGIN_CLOSE | NATIVE_DEPOSIT) && record.closing {
        return Err(ProgramError::Custom(120));
    }
    if matches!(tag, DEPOSIT | NATIVE_DEPOSIT) && config.paused {
        return Err(ProgramError::Custom(100));
    }
    if tag == REFUND && !record.closing {
        return Err(ProgramError::Custom(121));
    }
    let (index_key, index_bump) =
        Pubkey::find_program_address(&[INDEX_SEED, business.key.as_ref()], program);
    if index_account.key != &index_key {
        return Err(ProgramError::InvalidAccountData);
    }
    let fresh_index = empty_system_account(index_account);
    let mut index = if fresh_index {
        if record.treasury_enabled || !initializes_index {
            return Err(ProgramError::InvalidAccountData);
        }
        TreasuryIndex {
            business: *business.key,
            open_vaults: 0,
            revision: 0,
            beneficiary: Pubkey::default(),
            epoch: 0,
            closing: false,
            closed: false,
        }
    } else {
        if !record.treasury_enabled {
            return Err(ProgramError::InvalidAccountData);
        }
        bound_index(program, business, index_account)?
    };
    if index.closing != record.closing
        || index.closed != record.closed
        || ((index.closing || index.closed)
            && (index.beneficiary != *owner.key || index.epoch != record.ownership_epoch))
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if index.revision != u64::from_le_bytes(data[17..25].try_into().unwrap()) {
        return Err(ProgramError::Custom(123));
    }
    if !recovering {
        index.revision = index
            .revision
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    }
    let seeds: &[&[u8]] = &[AUTHORITY_SEED, business.key.as_ref(), &[bump]];
    let authority_signers = [seeds];
    if initializes_index {
        let system = &accounts[if tag == DEPOSIT { 12 } else { 6 }];
        if system.key != &system_program::ID
            || !system.executable
            || system.is_writable
            || system.is_signer
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let rent = read_rent()?;
        if tag == NATIVE_DEPOSIT {
            let policy = crate::assets::native_policy(program, &accounts[7])?
                .filter(|policy| policy.enabled)
                .ok_or(ProgramError::Custom(125))?;
            if policy.revision != u64::from_le_bytes(data[25..33].try_into().unwrap()) {
                return Err(ProgramError::Custom(106));
            }
        }
        if fresh_index {
            allocate(
                owner,
                index_account,
                system,
                (program, INDEX_LEN),
                &[INDEX_SEED, business.key.as_ref(), &[index_bump]],
                &rent,
                &mut invoke,
            )?;
        }
        record.treasury_enabled = true;
        if tag == BEGIN_CLOSE {
            record.closing = true;
            index.closing = true;
            index.beneficiary = *owner.key;
            index.epoch = record.ownership_epoch;
        } else if matches!(tag, NATIVE_DEPOSIT | NATIVE_WITHDRAW) {
            let (source, destination, amount, signer_seeds) = if tag == NATIVE_DEPOSIT {
                (
                    owner,
                    authority,
                    u64::from_le_bytes(data[33..41].try_into().unwrap()),
                    &[][..],
                )
            } else {
                let amount = if data[33] == 1 {
                    authority.lamports()
                } else {
                    u64::from_le_bytes(data[25..33].try_into().unwrap())
                };
                (authority, owner, amount, &authority_signers[..])
            };
            move_native(
                source,
                destination,
                system,
                amount,
                rent.minimum_balance(0),
                signer_seeds,
                &mut invoke,
            )?;
        } else {
            deposit(program, accounts, data, &rent, &mut index, &mut invoke)?;
        }
        business
            .try_borrow_mut_data()?
            .copy_from_slice(&record.encode()?);
    } else if tag == NATIVE_RECOVER {
        move_native(
            authority,
            owner,
            &accounts[6],
            authority.lamports(),
            read_rent()?.minimum_balance(0),
            &[seeds],
            &mut invoke,
        )?;
    } else {
        let (mint, vault, destination, token) = if tag == RECOVER {
            (&accounts[6], &accounts[7], &accounts[8], &accounts[9])
        } else {
            (&accounts[7], &accounts[8], &accounts[9], &accounts[10])
        };
        if !vault.is_writable
            || !destination.is_writable
            || vault.key != &vault_address(authority.key, mint.key, token.key)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let decimals = exit_mint(mint, token)?;
        let balance = token_account(vault, mint, authority.key, true)?.amount;
        token_account(destination, mint, owner.key, false)?;
        let amount = u64::from_le_bytes(data[25..33].try_into().unwrap());
        if tag == WITHDRAW && amount == 0 {
            return Err(ProgramError::InvalidArgument);
        }
        if matches!(tag, REFUND | RECOVER) && amount != balance {
            return Err(ProgramError::Custom(124));
        }
        if tag == RECOVER {
            let policy = bound_policy(program, &accounts[10])?;
            if policy.mint != *mint.key || policy.profile.token_program != *token.key {
                return Err(ProgramError::InvalidAccountData);
            }
        } else {
            check_vault_record(program, business.key, mint.key, token.key, &accounts[6])?;
        }
        if tag == REFUND {
            if !accounts[6].is_writable {
                return Err(ProgramError::InvalidAccountData);
            }
            index.open_vaults = index
                .open_vaults
                .checked_sub(1)
                .ok_or(ProgramError::InvalidAccountData)?;
        }
        move_tokens(
            vault,
            destination,
            mint,
            authority,
            token,
            amount,
            decimals,
            &[seeds],
            &mut invoke,
        )?;
        if matches!(tag, REFUND | RECOVER) {
            close_token(vault, owner, authority, token, &[seeds], &mut invoke)?;
        }
        if tag == REFUND {
            let account = &accounts[6];
            let total = owner
                .lamports()
                .checked_add(account.lamports())
                .ok_or(ProgramError::ArithmeticOverflow)?;
            account.try_borrow_mut_data()?.fill(0);
            **account.try_borrow_mut_lamports()? = 0;
            **owner.try_borrow_mut_lamports()? = total;
        }
    }
    if !recovering {
        index_account
            .try_borrow_mut_data()?
            .copy_from_slice(&index.encode()?);
    }
    Ok(())
}

#[inline(never)]
fn deposit<'info>(
    program: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    rent: &Rent,
    index: &mut TreasuryIndex,
    invoke: &mut Invoke<'_, 'info>,
) -> ProgramResult {
    let [owner, _, business, _, authority, _, record, mint, source, vault, token, policy_account, system, associated] =
        accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !record.is_writable
        || record.executable
        || record.is_signer
        || !source.is_writable
        || !vault.is_writable
        || associated.key != &ASSOCIATED_TOKEN
        || !associated.executable
        || associated.is_writable
        || associated.is_signer
        || vault.key != &vault_address(authority.key, mint.key, token.key)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let decimals = exit_mint(mint, token)?;
    let policy = bound_policy(program, policy_account)?;
    if policy.exit_only {
        return Err(ProgramError::Custom(107));
    }
    if policy.mint != *mint.key || policy.profile != mint_profile(mint)? {
        return Err(ProgramError::Custom(108));
    }
    if policy.revision != u64::from_le_bytes(data[25..33].try_into().unwrap()) {
        return Err(ProgramError::Custom(106));
    }
    let amount = u64::from_le_bytes(data[33..41].try_into().unwrap());
    if amount == 0 {
        return Err(ProgramError::InvalidArgument);
    }
    let source_state = token_account(source, mint, owner.key, false)?;
    if source_state.amount < amount {
        return Err(ProgramError::InsufficientFunds);
    }
    let fresh = prepare_tracked_vault(
        program,
        TrackedVaultAccounts {
            owner,
            business,
            authority,
            record,
            mint,
            vault,
            token,
            system,
            associated,
        },
        rent,
        index,
        invoke,
    )?;
    move_tokens(
        source,
        vault,
        mint,
        owner,
        token,
        amount,
        decimals,
        &[],
        invoke,
    )?;
    if fresh {
        record
            .try_borrow_mut_data()?
            .copy_from_slice(&vault_record_bytes(business.key, mint.key, token.key));
    }
    Ok(())
}

pub(crate) struct TrackedVaultAccounts<'a, 'info> {
    pub owner: &'a AccountInfo<'info>,
    pub business: &'a AccountInfo<'info>,
    pub authority: &'a AccountInfo<'info>,
    pub record: &'a AccountInfo<'info>,
    pub mint: &'a AccountInfo<'info>,
    pub vault: &'a AccountInfo<'info>,
    pub token: &'a AccountInfo<'info>,
    pub system: &'a AccountInfo<'info>,
    pub associated: &'a AccountInfo<'info>,
}

#[inline(never)]
pub(crate) fn prepare_tracked_vault<'info>(
    program: &Pubkey,
    accounts: TrackedVaultAccounts<'_, 'info>,
    rent: &Rent,
    index: &mut TreasuryIndex,
    invoke: &mut Invoke<'_, 'info>,
) -> Result<bool, ProgramError> {
    let TrackedVaultAccounts {
        owner,
        business,
        authority,
        record,
        mint,
        vault,
        token,
        system,
        associated,
    } = accounts;
    if !record.is_writable
        || record.executable
        || record.is_signer
        || !vault.is_writable
        || vault.is_signer
        || associated.key != &ASSOCIATED_TOKEN
        || !associated.executable
        || associated.is_writable
        || associated.is_signer
        || vault.key != &vault_address(authority.key, mint.key, token.key)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let (address, bump) = Pubkey::find_program_address(
        &[VAULT_RECORD_SEED, business.key.as_ref(), mint.key.as_ref()],
        program,
    );
    if record.key != &address {
        return Err(ProgramError::InvalidAccountData);
    }
    let fresh = empty_system_account(record);
    if fresh {
        index.open_vaults = index
            .open_vaults
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        allocate(
            owner,
            record,
            system,
            (program, VAULT_RECORD_LEN),
            &[
                VAULT_RECORD_SEED,
                business.key.as_ref(),
                mint.key.as_ref(),
                &[bump],
            ],
            rent,
            invoke,
        )?;
    } else {
        check_vault_record(program, business.key, mint.key, token.key, record)?;
    }
    if empty_system_account(vault) {
        let owner_before = owner.lamports();
        let vault_before = vault.lamports();
        invoke(
            &Instruction {
                program_id: ASSOCIATED_TOKEN,
                accounts: vec![
                    AccountMeta::new(*owner.key, true),
                    AccountMeta::new(*vault.key, false),
                    AccountMeta::new_readonly(*authority.key, false),
                    AccountMeta::new_readonly(*mint.key, false),
                    AccountMeta::new_readonly(*system.key, false),
                    AccountMeta::new_readonly(*token.key, false),
                ],
                data: vec![1],
            },
            &[
                owner.clone(),
                vault.clone(),
                authority.clone(),
                mint.clone(),
                system.clone(),
                token.clone(),
                associated.clone(),
            ],
            &[],
        )?;
        if owner.lamports().checked_add(vault.lamports()) != owner_before.checked_add(vault_before)
            || vault.lamports() < rent.minimum_balance(vault.data_len())
        {
            return Err(ProgramError::InvalidAccountData);
        }
        if token_account(vault, mint, authority.key, true)?.amount != 0 {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    token_account(vault, mint, authority.key, true)?;
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::account;

    fn fixture(closing: bool, count: u64) -> (Pubkey, Vec<AccountInfo<'static>>, BusinessRecord) {
        let (program, mut accounts, mut record) = crate::business::tests::transfer_accounts(7);
        record.treasury_enabled = true;
        record.closing = closing;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&record.encode().unwrap());
        accounts.truncate(5);
        let index = TreasuryIndex {
            business: *accounts[2].key,
            revision: 7,
            open_vaults: count,
            beneficiary: if closing {
                *accounts[0].key
            } else {
                Pubkey::default()
            },
            epoch: if closing { 7 } else { 0 },
            closing,
            closed: false,
        };
        accounts.push(account(
            Pubkey::find_program_address(&[INDEX_SEED, accounts[2].key.as_ref()], &program).0,
            program,
            10_000_000,
            index.encode().unwrap().to_vec(),
            false,
            true,
            false,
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
        (program, accounts, record)
    }

    fn payload(tag: u8) -> Vec<u8> {
        let mut data = vec![tag];
        for value in [0u64, 7, 7] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data
    }

    #[test]
    fn index_roundtrips_counts_revisions_states_and_rejects_noncanonical_encodings() {
        for closing in [false, true] {
            for count in [0, 1, 4, 5, u64::MAX] {
                let (_, accounts, _) = fixture(closing, count);
                let mut index =
                    TreasuryIndex::decode(&accounts[5].try_borrow_data().unwrap()).unwrap();
                for revision in [1, u64::MAX] {
                    index.revision = revision;
                    let bytes = index.encode().unwrap();
                    assert_eq!(TreasuryIndex::decode(&bytes).unwrap(), index);
                    for length in 0..INDEX_LEN {
                        assert!(TreasuryIndex::decode(&bytes[..length]).is_err());
                    }
                    for offset in [0, 8, 98, 127] {
                        let mut invalid = bytes;
                        invalid[offset] ^= 255;
                        assert!(TreasuryIndex::decode(&invalid).is_err());
                    }
                }
                if closing {
                    index.closing = false;
                    index.closed = true;
                    assert_eq!(index.encode().is_ok(), count == 0);
                }
            }
        }
    }

    #[test]
    fn closing_state_preserves_v1_identity_and_blocks_finalization_until_count_zero() {
        for count in [0, 1, 4, 5, u64::MAX] {
            let (program, accounts, record) = fixture(true, count);
            assert_eq!(
                BusinessRecord::decode(&record.encode().unwrap()).unwrap(),
                record
            );
            let result = ready_to_finalize(
                &program,
                &accounts[2],
                &accounts[5],
                accounts[0].key,
                &record,
            );
            assert_eq!(result.is_ok(), count == 0);
            if count != 0 {
                assert_eq!(result, Err(ProgramError::Custom(122)));
            }
        }
        let (program, accounts, record) = fixture(false, 0);
        assert_eq!(
            ready_to_finalize(
                &program,
                &accounts[2],
                &accounts[5],
                accounts[0].key,
                &record
            ),
            Err(ProgramError::Custom(121))
        );
    }

    #[test]
    fn begin_closing_preserves_inventory_and_binds_final_owner_and_epoch() {
        let (program, accounts, mut record) = fixture(false, 5);
        let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
        config.paused = true;
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&config.encode().unwrap());
        process(
            &program,
            &accounts,
            &payload(BEGIN_CLOSE),
            || Ok(Rent::default()),
            |_, _, _| panic!(),
        )
        .unwrap();
        record.closing = true;
        assert_eq!(
            BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap(),
            record
        );
        let index = bound_index(&program, &accounts[2], &accounts[5]).unwrap();
        assert_eq!((index.open_vaults, index.revision, index.epoch), (5, 8, 7));
        assert_eq!(index.beneficiary, *accounts[0].key);
        assert!(index.closing);
        assert_eq!(
            process(
                &program,
                &accounts,
                &payload(BEGIN_CLOSE),
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::Custom(120))
        );
    }

    #[test]
    fn all_treasury_payload_lengths_fail_before_accounts_or_cpi() {
        for (tag, valid) in [
            (DEPOSIT, 41),
            (WITHDRAW, 33),
            (BEGIN_CLOSE, 25),
            (REFUND, 33),
            (RECOVER, 33),
            (NATIVE_DEPOSIT, 41),
            (NATIVE_WITHDRAW, 34),
            (NATIVE_RECOVER, 25),
        ] {
            for length in 0..65 {
                if length == valid {
                    continue;
                }
                assert_eq!(
                    process(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![tag; length],
                        || panic!(),
                        |_, _, _| panic!()
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
    }

    #[test]
    fn begin_rejects_wrong_actor_epoch_revision_index_and_overflow_before_writes() {
        for change in 0..6 {
            let (program, mut accounts, _) = fixture(false, 5);
            let mut data = payload(BEGIN_CLOSE);
            match change {
                0 => accounts[0].is_signer = false,
                1 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
                2 => data[9] = 6,
                3 => data[17] = 6,
                4 => accounts[5].key = Box::leak(Box::new(Pubkey::new_unique())),
                5 => {
                    let mut index = bound_index(&program, &accounts[2], &accounts[5]).unwrap();
                    index.revision = u64::MAX;
                    accounts[5]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&index.encode().unwrap());
                    data[17..25].copy_from_slice(&u64::MAX.to_le_bytes());
                }
                _ => unreachable!(),
            }
            let before = accounts[2].try_borrow_data().unwrap().to_vec();
            let index_before = accounts[5].try_borrow_data().unwrap().to_vec();
            assert!(process(&program, &accounts, &data, || panic!(), |_, _, _| panic!()).is_err());
            assert_eq!(*accounts[2].try_borrow_data().unwrap(), before);
            assert_eq!(*accounts[5].try_borrow_data().unwrap(), index_before);
        }
    }

    #[test]
    fn native_rent_boundaries_conserve_balances_and_reject_dust_before_cpi() {
        let minimum = Rent::default().minimum_balance(0);
        let system = account(
            system_program::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        );
        for remaining in [0, 1, minimum - 1, minimum, minimum + 1] {
            let source = account(
                Pubkey::new_unique(),
                system_program::ID,
                minimum * 4,
                vec![],
                true,
                true,
                false,
            );
            let destination = account(
                Pubkey::new_unique(),
                system_program::ID,
                minimum,
                vec![],
                false,
                true,
                false,
            );
            let before_total = u128::from(source.lamports()) + u128::from(destination.lamports());
            let result = move_native(
                &source,
                &destination,
                &system,
                minimum * 4 - remaining,
                minimum,
                &[],
                &mut |ix, infos, _| {
                    assert!(remaining == 0 || remaining >= minimum);
                    assert_eq!(ix.program_id, system_program::ID);
                    let amount = u64::from_le_bytes(ix.data[4..12].try_into().unwrap());
                    **infos[0].try_borrow_mut_lamports()? -= amount;
                    **infos[1].try_borrow_mut_lamports()? += amount;
                    Ok(())
                },
            );
            assert_eq!(result.is_ok(), remaining == 0 || remaining >= minimum);
            assert_eq!(
                u128::from(source.lamports()) + u128::from(destination.lamports()),
                before_total
            );
            if result.is_ok() {
                assert_eq!(source.lamports(), remaining);
            }
        }
        for amount in [minimum - 1, minimum] {
            let source = account(
                Pubkey::new_unique(),
                system_program::ID,
                minimum * 4,
                vec![],
                true,
                true,
                false,
            );
            let destination = account(
                Pubkey::new_unique(),
                system_program::ID,
                0,
                vec![],
                false,
                true,
                false,
            );
            let mut called = false;
            let result = move_native(
                &source,
                &destination,
                &system,
                amount,
                minimum,
                &[],
                &mut |_, _, _| {
                    called = true;
                    Err(ProgramError::Custom(999))
                },
            );
            assert_eq!(called, amount == minimum);
            assert_eq!(
                result,
                Err(if amount == minimum {
                    ProgramError::Custom(999)
                } else {
                    ProgramError::Custom(126)
                })
            );
        }
    }

    #[test]
    fn native_transfer_rejects_noop_failure_overflow_and_empty_balance() {
        let minimum = Rent::default().minimum_balance(0);
        let system = account(
            system_program::ID,
            system_program::ID,
            0,
            vec![],
            false,
            false,
            true,
        );
        for (from, to, amount) in [
            (minimum * 4, minimum, minimum),
            (minimum, u64::MAX, 1),
            (minimum, minimum, minimum + 1),
            (0, minimum, 0),
        ] {
            let source = account(
                Pubkey::new_unique(),
                system_program::ID,
                from,
                vec![],
                true,
                true,
                false,
            );
            let destination = account(
                Pubkey::new_unique(),
                system_program::ID,
                to,
                vec![],
                false,
                true,
                false,
            );
            assert!(move_native(
                &source,
                &destination,
                &system,
                amount,
                minimum,
                &[],
                &mut |_, _, _| Ok(())
            )
            .is_err());
            assert_eq!((source.lamports(), destination.lamports()), (from, to));
        }
    }

    #[test]
    fn native_withdrawal_while_paused_preserves_token_count_and_authenticates_pda() {
        let (program, mut accounts, _) = fixture(false, 5);
        let minimum = Rent::default().minimum_balance(0);
        accounts[4].is_writable = true;
        **accounts[4].try_borrow_mut_lamports().unwrap() = minimum * 2;
        let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
        config.paused = true;
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&config.encode().unwrap());
        let before = accounts[0].lamports();
        let mut data = payload(NATIVE_WITHDRAW);
        data.extend_from_slice(&minimum.to_le_bytes());
        data.push(0);
        process(
            &program,
            &accounts,
            &data,
            || Ok(Rent::default()),
            |ix, infos, seeds| {
                assert_eq!(seeds.len(), 1);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &program).unwrap(),
                    *accounts[4].key
                );
                assert_eq!(infos[0].key, accounts[4].key);
                let amount = u64::from_le_bytes(ix.data[4..12].try_into().unwrap());
                **infos[0].try_borrow_mut_lamports()? -= amount;
                **infos[1].try_borrow_mut_lamports()? += amount;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(accounts[0].lamports(), before + minimum);
        let index = bound_index(&program, &accounts[2], &accounts[5]).unwrap();
        assert_eq!((index.open_vaults, index.revision), (5, 8));
    }

    #[test]
    fn native_all_mode_encoding_is_explicit_and_canonical() {
        for flag in 0..=u8::MAX {
            let mut data = payload(NATIVE_WITHDRAW);
            data.extend_from_slice(&1u64.to_le_bytes());
            data.push(flag);
            let result = process(
                &Pubkey::new_unique(),
                &[],
                &data,
                || panic!(),
                |_, _, _| panic!(),
            );
            assert_eq!(
                result,
                Err(if flag == 0 {
                    ProgramError::NotEnoughAccountKeys
                } else {
                    ProgramError::InvalidInstructionData
                })
            );
        }
    }

    #[test]
    fn display_metadata_growth_does_not_apply_the_approval_size_cap_to_exits() {
        let key = Pubkey::new_unique();
        let mut bytes = vec![0; 5000];
        bytes[44] = 6;
        bytes[45] = 1;
        bytes[165] = 1;
        bytes[166..168].copy_from_slice(&18u16.to_le_bytes());
        bytes[168..170].copy_from_slice(&64u16.to_le_bytes());
        bytes[202..234].copy_from_slice(key.as_ref());
        bytes[234..236].copy_from_slice(&19u16.to_le_bytes());
        bytes[236..238].copy_from_slice(&80u16.to_le_bytes());
        bytes[270..302].copy_from_slice(key.as_ref());
        let mint = account(key, spl_token_2022::ID, 1, bytes, false, false, false);
        let token = account(
            spl_token_2022::ID,
            system_program::ID,
            1,
            vec![],
            false,
            false,
            true,
        );
        assert!(mint_profile(&mint).is_err());
        assert_eq!(exit_mint(&mint, &token).unwrap(), 6);
    }

    #[test]
    fn exact_token_reconciliation_rejects_failures_noops_and_arithmetic_boundaries() {
        for token in [spl_token::ID, spl_token_2022::ID] {
            let mint_key = Pubkey::new_unique();
            let authority = account(
                Pubkey::new_unique(),
                system_program::ID,
                10,
                vec![],
                true,
                true,
                false,
            );
            let mint = account(mint_key, token, 1, vec![0; 82], false, false, false);
            let program = account(token, system_program::ID, 0, vec![], false, false, true);
            for (from, to, amount) in [(5u64, 1u64, 3u64), (1, 0, 2), (1, u64::MAX, 1)] {
                let bytes = |balance| {
                    let mut data = vec![0; 165];
                    data[64..72].copy_from_slice(&u64::to_le_bytes(balance));
                    data
                };
                let source = account(
                    Pubkey::new_unique(),
                    token,
                    1,
                    bytes(from),
                    false,
                    true,
                    false,
                );
                let destination = account(
                    Pubkey::new_unique(),
                    token,
                    1,
                    bytes(to),
                    false,
                    true,
                    false,
                );
                let result = move_tokens(
                    &source,
                    &destination,
                    &mint,
                    &authority,
                    &program,
                    amount,
                    6,
                    &[],
                    &mut |_, _, _| Ok(()),
                );
                assert!(result.is_err());
                assert_eq!(
                    source.try_borrow_data().unwrap()[64..72],
                    from.to_le_bytes()
                );
                assert_eq!(
                    destination.try_borrow_data().unwrap()[64..72],
                    to.to_le_bytes()
                );
            }
        }
    }
}
