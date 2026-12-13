use crate::{
    business::{allocate, bound_business_state, empty_system_account, stake_vault, verify_asset},
    state::{Config, CONFIG_SEED},
    tools::{bound_registration, StakeScope, ToolStatus},
    treasury::{close_token, move_tokens, token_account},
};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::{bpf_loader, bpf_loader_upgradeable, system_program};
use solana_sysvar::rent::Rent;
use spl_token::state::{Account as TokenAccount, Mint};

pub const INSTALL: u8 = 26;
pub const REFUND: u8 = 27;
pub const TOP_UP: u8 = 28;
pub const REFUND_SETTLED_RECYCLER: u8 = 31;
pub const REFUND_SETTLED_SOVEREIGN: u8 = 34;
pub const REFUND_FINALIZED_SOVEREIGN: u8 = 37;
pub const INSTALLATION_SEED: &[u8] = b"tool-installation";
pub const STAKE_SEED: &[u8] = b"tool-stake";
pub const INSTALLATION_LEN: usize = 232;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CleanupProof {
    None = 0,
    RecyclerV1 = 1,
    SovereignUnusedV1 = 2,
    SovereignSettledV1 = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    pub business: Pubkey,
    pub tool: Pubkey,
    pub instance: Pubkey,
    pub mint: Pubkey,
    pub vault: Pubkey,
    pub scope: StakeScope,
    pub principal: u64,
    pub revision: u64,
    pub generation: u64,
    pub obligations: u64,
    pub used: bool,
    pub released: bool,
    pub cleanup_proof: CleanupProof,
}

impl Installation {
    pub fn encode(&self) -> Result<[u8; INSTALLATION_LEN], ProgramError> {
        if [self.business, self.tool, self.mint, self.vault].contains(&Pubkey::default())
            || (self.scope == StakeScope::Business) != (self.instance == Pubkey::default())
            || self.revision == 0
            || self.generation == 0
            || (self.released && (self.principal != 0 || self.obligations != 0))
            || (!self.released && self.principal == 0)
            || (!self.used && self.obligations != 0)
            || (self.cleanup_proof == CleanupProof::RecyclerV1
                && (!self.used || self.obligations != 0 || self.scope != StakeScope::Business))
            || (matches!(
                self.cleanup_proof,
                CleanupProof::SovereignUnusedV1 | CleanupProof::SovereignSettledV1
            ) && (!self.used
                || self.obligations != 0
                || self.scope != StakeScope::Instance
                || self.tool != Pubkey::new_from_array([6; 32])))
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; INSTALLATION_LEN];
        bytes[..8].copy_from_slice(b"WMINS001");
        bytes[8] = match self.cleanup_proof {
            CleanupProof::None => 1,
            CleanupProof::RecyclerV1 => 2,
            CleanupProof::SovereignUnusedV1 => 3,
            CleanupProof::SovereignSettledV1 => 4,
        };
        bytes[9] = if self.released { 2 } else { 1 };
        bytes[10] = self.scope as u8;
        for (offset, key) in [
            (16, self.business),
            (48, self.tool),
            (80, self.instance),
            (112, self.mint),
            (144, self.vault),
        ] {
            bytes[offset..offset + 32].copy_from_slice(key.as_ref());
        }
        for (offset, value) in [
            (176, self.principal),
            (184, self.revision),
            (192, self.generation),
            (200, self.obligations),
        ] {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[208] = u8::from(self.used);
        bytes[209] = self.cleanup_proof as u8;
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != INSTALLATION_LEN
            || &bytes[..8] != b"WMINS001"
            || !matches!((bytes[8], bytes[209]), (1, 0) | (2, 1) | (3, 2) | (4, 3))
            || !matches!(bytes[9], 1 | 2)
            || !matches!(bytes[10], 1 | 2)
            || bytes[208] > 1
            || bytes[11..16]
                .iter()
                .chain(bytes[210..].iter())
                .any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let state = Self {
            business: Pubkey::new_from_array(bytes[16..48].try_into().unwrap()),
            tool: Pubkey::new_from_array(bytes[48..80].try_into().unwrap()),
            instance: Pubkey::new_from_array(bytes[80..112].try_into().unwrap()),
            mint: Pubkey::new_from_array(bytes[112..144].try_into().unwrap()),
            vault: Pubkey::new_from_array(bytes[144..176].try_into().unwrap()),
            principal: u64::from_le_bytes(bytes[176..184].try_into().unwrap()),
            revision: u64::from_le_bytes(bytes[184..192].try_into().unwrap()),
            generation: u64::from_le_bytes(bytes[192..200].try_into().unwrap()),
            obligations: u64::from_le_bytes(bytes[200..208].try_into().unwrap()),
            scope: if bytes[10] == 1 {
                StakeScope::Business
            } else {
                StakeScope::Instance
            },
            used: bytes[208] == 1,
            released: bytes[9] == 2,
            cleanup_proof: match bytes[209] {
                1 => CleanupProof::RecyclerV1,
                2 => CleanupProof::SovereignUnusedV1,
                3 => CleanupProof::SovereignSettledV1,
                _ => CleanupProof::None,
            },
        };
        state.encode()?;
        Ok(state)
    }

    pub fn address(&self, master: &Pubkey) -> (Pubkey, u8) {
        Pubkey::find_program_address(
            &[
                INSTALLATION_SEED,
                self.business.as_ref(),
                self.tool.as_ref(),
                self.instance.as_ref(),
            ],
            master,
        )
    }
}

pub fn bound_installation(
    master: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<Installation, ProgramError> {
    if account.owner != master || account.is_signer || account.executable {
        return Err(ProgramError::InvalidAccountData);
    }
    let state = Installation::decode(&account.try_borrow_data()?)?;
    if state.address(master).0 != *account.key
        || Pubkey::find_program_address(&[STAKE_SEED, account.key.as_ref()], master).0
            != state.vault
    {
        return Err(ProgramError::InvalidSeeds);
    }
    Ok(state)
}

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    let tag = *data.first().ok_or(ProgramError::InvalidInstructionData)?;
    if !matches!(
        (tag, data.len()),
        (INSTALL | TOP_UP, 81)
            | (
                REFUND
                    | REFUND_SETTLED_RECYCLER
                    | REFUND_SETTLED_SOVEREIGN
                    | REFUND_FINALIZED_SOVEREIGN,
                41
            )
    ) || (tag == REFUND_SETTLED_SOVEREIGN && !cfg!(feature = "sovereign-cleanup-fixture"))
        || (tag == REFUND_FINALIZED_SOVEREIGN && !cfg!(feature = "sovereign-settlement-fixture"))
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    let refunding = matches!(
        tag,
        REFUND | REFUND_SETTLED_RECYCLER | REFUND_SETTLED_SOVEREIGN | REFUND_FINALIZED_SOVEREIGN
    );
    if accounts.len() != if refunding { 10 } else { 14 } {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let [owner, config_info, business, asset, authority, mint, wallet, installation, vault, token] =
        &accounts[..10]
    else {
        unreachable!()
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (index, info) in accounts.iter().enumerate() {
        if accounts[..index].iter().any(|prior| prior.key == info.key)
            || (index != 0 && info.is_signer)
            || info.is_writable != [0, 2, 6, 7, 8].contains(&index)
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || config_info.owner != master
        || config_info.executable
        || config_info.key != &Pubkey::find_program_address(&[CONFIG_SEED], master).0
        || mint.owner != &spl_token::ID
        || mint.executable
        || token.key != &spl_token::ID
        || !token.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let config = Config::decode(&config_info.try_borrow_data()?)?;
    if config.revision != u64::from_le_bytes(data[1..9].try_into().unwrap()) {
        return Err(ProgramError::Custom(101));
    }
    let (mut record, _) = bound_business_state(master, business, asset, authority)?;
    if record.closed {
        return Err(ProgramError::Custom(105));
    }
    if record.ownership_epoch != u64::from_le_bytes(data[9..17].try_into().unwrap()) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, authority.key)?;
    if mint.key != &record.stake_mint {
        return Err(ProgramError::InvalidAccountData);
    }
    let mint_data = mint.try_borrow_data()?;
    if mint_data.len() != Mint::LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    let decimals = Mint::unpack(&mint_data)?.decimals;
    drop(mint_data);
    token_account(wallet, mint, owner.key, false)?;
    let expected_revision = u64::from_le_bytes(data[25..33].try_into().unwrap());
    let fresh = empty_system_account(installation);
    let prior = if fresh {
        None
    } else {
        Some(bound_installation(master, installation)?)
    };
    if prior.as_ref().map_or(0, |state| state.revision) != expected_revision {
        return Err(ProgramError::Custom(106));
    }
    if prior.as_ref().is_some_and(|state| {
        state.business != *business.key || state.mint != *mint.key || state.vault != *vault.key
    }) {
        return Err(ProgramError::InvalidAccountData);
    }
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    record.advance_tool_nonce(u64::from_le_bytes(data[17..25].try_into().unwrap()))?;
    let next = if refunding {
        let mut state = prior.ok_or(ProgramError::InvalidAccountData)?;
        if state.released || state.obligations != 0 || (tag == REFUND && state.used) {
            return Err(ProgramError::Custom(132));
        }
        if tag == REFUND_SETTLED_RECYCLER
            && (!state.used || state.cleanup_proof != CleanupProof::RecyclerV1)
        {
            return Err(ProgramError::Custom(137));
        }
        if tag == REFUND_SETTLED_SOVEREIGN
            && (!state.used || state.cleanup_proof != CleanupProof::SovereignUnusedV1)
        {
            return Err(ProgramError::Custom(137));
        }
        if tag == REFUND_FINALIZED_SOVEREIGN
            && (!state.used || state.cleanup_proof != CleanupProof::SovereignSettledV1)
        {
            return Err(ProgramError::Custom(137));
        }
        let balance = token_account(vault, mint, installation.key, true)?.amount;
        if balance < state.principal {
            return Err(ProgramError::InvalidAccountData);
        }
        if balance != u64::from_le_bytes(data[33..41].try_into().unwrap()) {
            return Err(ProgramError::Custom(104));
        }
        let surplus = installation
            .lamports()
            .saturating_sub(read_rent()?.minimum_balance(INSTALLATION_LEN));
        record.tool_installations = record
            .tool_installations
            .checked_sub(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        let bump = [state.address(master).1];
        let seeds: &[&[u8]] = &[
            INSTALLATION_SEED,
            business.key.as_ref(),
            state.tool.as_ref(),
            state.instance.as_ref(),
            &bump,
        ];
        move_tokens(
            vault,
            wallet,
            mint,
            installation,
            token,
            balance,
            decimals,
            &[seeds],
            &mut invoke,
        )?;
        close_token(vault, owner, installation, token, &[seeds], &mut invoke)?;
        let owner_balance = owner
            .lamports()
            .checked_add(surplus)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        **installation.try_borrow_mut_lamports()? -= surplus;
        **owner.try_borrow_mut_lamports()? = owner_balance;
        state.principal = 0;
        state.released = true;
        state.revision = next_revision;
        state
    } else {
        if config.paused {
            return Err(ProgramError::Custom(100));
        }
        if record.closing {
            return Err(ProgramError::Custom(121));
        }
        let registry = &accounts[10];
        let creation_vault = &accounts[11];
        let system = &accounts[12];
        let tool = &accounts[13];
        let policy = bound_registration(master, registry)?;
        if policy.status != ToolStatus::Active || policy.interface_version != 1 {
            return Err(ProgramError::Custom(129));
        }
        if policy.revision != u64::from_le_bytes(data[33..41].try_into().unwrap()) {
            return Err(ProgramError::Custom(106));
        }
        if tool.key != &policy.program
            || !tool.executable
            || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(tool.owner)
            || system.key != &system_program::ID
            || !system.executable
            || config.wm_mint != *mint.key
        {
            return Err(ProgramError::InvalidAccountData);
        }
        stake_vault(creation_vault, &record)?;
        if record.stake_amount < config.creation_stake_units {
            return Err(ProgramError::Custom(133));
        }
        let instance = Pubkey::new_from_array(data[49..81].try_into().unwrap());
        if (policy.stake_scope == StakeScope::Business) != (instance == Pubkey::default()) {
            return Err(ProgramError::InvalidInstructionData);
        }
        let mut state = prior.unwrap_or(Installation {
            business: *business.key,
            tool: policy.program,
            instance,
            mint: *mint.key,
            vault: *vault.key,
            scope: policy.stake_scope,
            principal: 0,
            revision: 0,
            generation: 0,
            obligations: 0,
            used: false,
            released: true,
            cleanup_proof: CleanupProof::None,
        });
        let (address, bump) = state.address(master);
        let (vault_address, vault_bump) =
            Pubkey::find_program_address(&[STAKE_SEED, address.as_ref()], master);
        if address != *installation.key
            || vault_address != *vault.key
            || state.tool != policy.program
            || state.instance != instance
            || state.scope != policy.stake_scope
        {
            return Err(ProgramError::InvalidSeeds);
        }
        let amount = if tag == INSTALL {
            if !state.released || state.obligations != 0 || !empty_system_account(vault) {
                return Err(ProgramError::Custom(132));
            }
            record.tool_installations = record
                .tool_installations
                .checked_add(1)
                .ok_or(ProgramError::ArithmeticOverflow)?;
            state.generation = state
                .generation
                .checked_add(1)
                .ok_or(ProgramError::ArithmeticOverflow)?;
            state.used = false;
            state.cleanup_proof = CleanupProof::None;
            policy.required_stake_units
        } else {
            if fresh || state.released {
                return Err(ProgramError::Custom(132));
            }
            let balance = token_account(vault, mint, installation.key, true)?.amount;
            if balance < state.principal {
                return Err(ProgramError::InvalidAccountData);
            }
            policy
                .required_stake_units
                .checked_sub(state.principal)
                .filter(|value| *value > 0)
                .ok_or(ProgramError::Custom(103))?
        };
        if amount != u64::from_le_bytes(data[41..49].try_into().unwrap()) {
            return Err(ProgramError::Custom(104));
        }
        if token_account(wallet, mint, owner.key, false)?.amount < amount {
            return Err(ProgramError::InsufficientFunds);
        }
        if tag == INSTALL {
            let rent = read_rent()?;
            if fresh {
                allocate(
                    owner,
                    installation,
                    system,
                    (master, INSTALLATION_LEN),
                    &[
                        INSTALLATION_SEED,
                        business.key.as_ref(),
                        tool.key.as_ref(),
                        instance.as_ref(),
                        &[bump],
                    ],
                    &rent,
                    &mut invoke,
                )?;
            }
            allocate(
                owner,
                vault,
                system,
                (&spl_token::ID, TokenAccount::LEN),
                &[STAKE_SEED, installation.key.as_ref(), &[vault_bump]],
                &rent,
                &mut invoke,
            )?;
            invoke(
                &spl_token::instruction::initialize_account3(
                    &spl_token::ID,
                    vault.key,
                    mint.key,
                    installation.key,
                )?,
                &[vault.clone(), mint.clone(), token.clone()],
                &[],
            )?;
            if token_account(vault, mint, installation.key, true)?.amount != 0 {
                return Err(ProgramError::InvalidAccountData);
            }
        }
        move_tokens(
            wallet,
            vault,
            mint,
            owner,
            token,
            amount,
            decimals,
            &[],
            &mut invoke,
        )?;
        token_account(vault, mint, installation.key, true)?;
        state.principal = policy.required_stake_units;
        state.released = false;
        state.revision = next_revision;
        state
    };
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&next.encode()?);
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&record.encode()?);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
