use super::{load, COORDINATOR, ENGINE};
use crate::{
    business::{
        allocate, bound_business_state, empty_system_account, verified_asset_owner, AUTHORITY_SEED,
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
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{EnginePoolV2, EngineState, GorVault, Lifecycle, SovereignV2, VaultState},
    business_settlement as abi, encode_account, AccountLayout,
};
use wm_tool_interface::{
    account_commitment, payload_commitment, OperationGrant, GRANT_LEN, GRANT_SEED,
};

pub const DRAIN: u8 = 35;
pub const FINALIZE: u8 = 36;
const PREFIX_ACCOUNTS: usize = 10;

struct Layout {
    count: usize,
    pool: usize,
    gor: usize,
    source: usize,
    mint: usize,
    destination: usize,
    token: usize,
    engine: usize,
    coordinator: usize,
}

impl Layout {
    fn new(finalizing: bool) -> Self {
        if finalizing {
            Self {
                count: 14,
                pool: 3,
                gor: 4,
                source: 5,
                mint: 6,
                destination: 7,
                token: 10,
                engine: 11,
                coordinator: 13,
            }
        } else {
            Self {
                count: 13,
                pool: 2,
                gor: 3,
                source: 4,
                mint: 5,
                destination: 6,
                token: 9,
                engine: 10,
                coordinator: 12,
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Snapshot {
    owner: Pubkey,
    lamports: u64,
    executable: bool,
    length: usize,
    hash: Option<[u8; 32]>,
}

impl Snapshot {
    fn read(info: &AccountInfo<'_>) -> Result<Self, ProgramError> {
        Ok(Self {
            owner: *info.owner,
            lamports: info.lamports(),
            executable: info.executable,
            length: info.data_len(),
            hash: if info.executable {
                None
            } else {
                Some(solana_sha256_hasher::hash(&info.try_borrow_data()?).to_bytes())
            },
        })
    }
    fn data(mut self, data: &[u8]) -> Self {
        self.length = data.len();
        self.hash = Some(solana_sha256_hasher::hash(data).to_bytes());
        self
    }
    fn matches(&self, info: &AccountInfo<'_>) -> Result<bool, ProgramError> {
        let other = Self::read(info)?;
        Ok(self.owner == other.owner
            && self.lamports == other.lamports
            && self.executable == other.executable
            && self.length == other.length
            && self.hash == other.hash)
    }
}

fn invalid() -> ProgramError {
    ProgramError::InvalidAccountData
}
fn encoded<T: AccountLayout>(value: &T) -> Result<Vec<u8>, ProgramError> {
    encode_account(value).map_err(|_| invalid())
}

fn token_snapshot(info: &AccountInfo<'_>, amount: u64) -> Result<Snapshot, ProgramError> {
    // Called only after the shared treasury decoder validates the bounded token layout.
    let mut bytes = info.try_borrow_data()?.to_vec();
    bytes[64..72].copy_from_slice(&amount.to_le_bytes());
    Ok(Snapshot::read(info)?.data(&bytes))
}

struct CoreExpectation {
    states: Vec<Snapshot>,
    tokens: u64,
    native: u64,
}

#[inline(never)]
fn expected_core(
    c: &[AccountInfo<'_>],
    l: &Layout,
    finalizing: bool,
    rent: &Rent,
    clock: &Clock,
) -> Result<CoreExpectation, ProgramError> {
    let mut floor = Box::new(load::<SovereignV2>(&c[1], &COORDINATOR)?);
    let mut pool = Box::new(load::<EnginePoolV2>(&c[l.pool], &ENGINE)?);
    let mut gor: GorVault = load(&c[l.gor], &ENGINE)?;
    if floor.creator != c[0].key.to_bytes()
        || pool.creator != floor.creator
        || floor.engine_pool != c[l.pool].key.to_bytes()
        || floor.engine_gor_vault != c[l.gor].key.to_bytes()
        || floor.engine_token_vault != c[l.source].key.to_bytes()
        || floor.token_mint != c[l.mint].key.to_bytes()
        || floor.token_program != c[l.token].key.to_bytes()
        || pool.token_mint != floor.token_mint
        || pool.token_program != floor.token_program
        || pool.token_decimals != floor.token_decimals
        || pool.initial_spendable_inventory != floor.initial_spendable_inventory
        || pool.sovereign != c[1].key.to_bytes()
        || pool.coordinator_program != COORDINATOR.to_bytes()
        || pool.gor_vault != c[l.gor].key.to_bytes()
        || pool.token_vault != c[l.source].key.to_bytes()
        || gor.sovereign != c[1].key.to_bytes()
        || gor.engine_pool != c[l.pool].key.to_bytes()
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || pool.initial_spendable_inventory == 0
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
        || gor.rent_refund_recipient != floor.creator
    {
        return Err(invalid());
    }
    let tokens = token_account(&c[l.source], &c[l.mint], c[l.pool].key, true)?.amount;
    let destination = token_account(&c[l.destination], &c[l.mint], c[0].key, true)?
        .amount
        .checked_add(tokens)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let mut states = c
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    let native;
    if finalizing {
        if floor.lifecycle != Lifecycle::Closed
            || pool.pool_state != EngineState::Unwound
            || gor.vault_state != VaultState::Drained
            || floor.remaining_bin_arrays != 0
            || pool.open_bin_array_count != 0
            || floor.remaining_vaults != 2
            || pool.open_vault_count != 2
            || floor.creator_token_recipient != c[l.destination].key.to_bytes()
            || pool.spendable_token_reserve != 0
            || pool.principal_gor_reserve != 0
            || pool.outstanding_settled_tokens != 0
            || pool.unclaimed_creator_fees != 0
            || gor.accounted_principal_gor != 0
            || gor.accounted_creator_fees != 0
            || pool.cumulative_creator_fees_claimed != pool.cumulative_creator_fees_accrued
            || floor.final_creator_fees_accrued != pool.cumulative_creator_fees_accrued
            || floor.final_creator_fees_claimed != pool.cumulative_creator_fees_claimed
            || pool
                .cumulative_gross_buy_token_debits
                .checked_sub(pool.cumulative_net_sell_token_credits)
                != Some(floor.pre_close_outstanding_settled_tokens)
        {
            return Err(invalid());
        }
        native = abi::FINALIZE_CLOSED_ROLES
            .iter()
            .try_fold(0u64, |sum, role| {
                let owner = if *role == l.source {
                    c[l.token].key
                } else if [1, 2, 8].contains(role) {
                    &COORDINATOR
                } else {
                    &ENGINE
                };
                if c[*role].owner != owner || c[*role].data_is_empty() {
                    return Err(invalid());
                }
                sum.checked_add(c[*role].lamports())
                    .ok_or(ProgramError::ArithmeticOverflow)
            })?;
        for role in abi::FINALIZE_CLOSED_ROLES {
            states[role] = states[role].data(&[]);
            states[role].owner = system_program::ID;
            states[role].lamports = 0;
        }
    } else {
        if !matches!(
            (floor.lifecycle, pool.pool_state),
            (Lifecycle::Open, EngineState::Trading) | (Lifecycle::Paused, EngineState::Paused)
        ) || gor.vault_state != VaultState::Active
            || pool
                .initial_spendable_inventory
                .checked_sub(pool.spendable_token_reserve)
                != Some(pool.outstanding_settled_tokens)
            || pool
                .cumulative_gross_buy_token_debits
                .checked_sub(pool.cumulative_net_sell_token_credits)
                != Some(pool.outstanding_settled_tokens)
            || pool
                .cumulative_creator_fees_accrued
                .checked_sub(pool.cumulative_creator_fees_claimed)
                != Some(pool.unclaimed_creator_fees)
            || gor.accounted_principal_gor != pool.principal_gor_reserve
            || gor.accounted_creator_fees != pool.unclaimed_creator_fees
            || tokens < pool.spendable_token_reserve
        {
            return Err(invalid());
        }
        let retained = rent.minimum_balance(GorVault::LEN);
        native = c[l.gor]
            .lamports()
            .checked_sub(retained)
            .ok_or_else(invalid)?;
        let liabilities = pool
            .principal_gor_reserve
            .checked_add(pool.unclaimed_creator_fees)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        let surplus = native.checked_sub(liabilities).ok_or_else(invalid)?;
        floor.lifecycle = Lifecycle::Closed;
        floor.closed_at = clock.unix_timestamp;
        floor.event_sequence = floor
            .event_sequence
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        floor.creator_token_recipient = c[l.destination].key.to_bytes();
        floor.gross_tokens_returned = tokens;
        floor.net_tokens_returned = tokens;
        floor.total_principal_gor_returned = pool.principal_gor_reserve;
        floor.total_creator_fees_returned = pool.unclaimed_creator_fees;
        floor.total_surplus_gor_returned = surplus;
        floor.pre_close_outstanding_settled_tokens = pool.outstanding_settled_tokens;
        floor.final_creator_fees_accrued = pool.cumulative_creator_fees_accrued;
        floor.final_creator_fees_claimed = pool.cumulative_creator_fees_accrued;
        floor.highest_allocated_page_at_close = pool.highest_allocated_page;
        floor.remaining_bin_arrays = pool.open_bin_array_count;
        floor.remaining_vaults = 2;
        pool.pool_state = EngineState::Unwound;
        pool.spendable_token_reserve = 0;
        pool.principal_gor_reserve = 0;
        pool.outstanding_settled_tokens = 0;
        pool.unclaimed_creator_fees = 0;
        pool.cumulative_creator_fees_claimed = pool.cumulative_creator_fees_accrued;
        gor.vault_state = VaultState::Drained;
        gor.accounted_principal_gor = 0;
        gor.accounted_creator_fees = 0;
        states[1] = states[1].data(&encoded(floor.as_ref())?);
        states[l.pool] = states[l.pool].data(&encoded(pool.as_ref())?);
        states[l.gor] = states[l.gor].data(&encoded(&gor)?);
        states[l.gor].lamports = retained;
        states[l.source] = token_snapshot(&c[l.source], 0)?;
    }
    states[l.destination] = token_snapshot(&c[l.destination], destination)?;
    states[0].lamports = c[0]
        .lamports()
        .checked_add(native)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    Ok(CoreExpectation {
        states,
        tokens,
        native,
    })
}

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    read_height: impl FnOnce() -> Result<usize, ProgramError>,
    read_clock: impl FnOnce() -> Result<Clock, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 65 || !matches!(data[0], DRAIN | FINALIZE) {
        return Err(ProgramError::InvalidInstructionData);
    }
    let finalizing = data[0] == FINALIZE;
    let l = Layout::new(finalizing);
    if accounts.len() != PREFIX_ACCOUNTS + l.count + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let [payer, config_info, business, asset, index_info, installation, vault_record, grant_info, system, associated] =
        &accounts[..PREFIX_ACCOUNTS]
    else {
        unreachable!()
    };
    let c = &accounts[PREFIX_ACCOUNTS..PREFIX_ACCOUNTS + l.count];
    let registry = &accounts[PREFIX_ACCOUNTS + l.count];
    let writable = |role| {
        if finalizing {
            abi::finalize_writable(role)
        } else {
            abi::drain_writable(role)
        }
    };
    if !payer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (role, info) in accounts.iter().enumerate() {
        let in_core = (PREFIX_ACCOUNTS..PREFIX_ACCOUNTS + l.count).contains(&role);
        let expected_writable = if in_core {
            writable(role - PREFIX_ACCOUNTS)
        } else {
            [0, 2, 4, 5, 6, 7].contains(&role)
        };
        let executable = [8, 9].contains(&role)
            || (in_core && [l.token, l.engine, l.coordinator].contains(&(role - PREFIX_ACCOUNTS)));
        if info.is_writable != expected_writable
            || info.executable != executable
            || (role != 0 && info.is_signer)
            || accounts[..role].iter().any(|other| other.key == info.key)
        {
            return Err(invalid());
        }
    }
    if !empty_system_account(payer)
        || !empty_system_account(grant_info)
        || config_info.owner != master
        || config_info.key != &Pubkey::find_program_address(&[CONFIG_SEED], master).0
        || system.key != &system_program::ID
        || c[l.coordinator].key != &COORDINATOR
        || c[l.engine].key != &ENGINE
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(c[l.coordinator].owner)
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(c[l.engine].owner)
    {
        return Err(invalid());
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
    let owner = verified_asset_owner(asset, c[0].key)?;
    if !finalizing && owner != *payer.key {
        return Err(invalid());
    }
    let policy = bound_registration(master, registry)?;
    let mut installed = bound_installation(master, installation)?;
    if policy.program != COORDINATOR
        || installed.business != *business.key
        || installed.tool != COORDINATOR
        || installed.instance != *c[1].key
        || installed.scope != StakeScope::Instance
    {
        return Err(invalid());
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
    exit_mint(&c[l.mint], &c[l.token])?;
    let mut index = bound_index(master, business, index_info)?;
    if index.closed
        || index.closing != business_state.closing
        || (index.closing && (index.beneficiary != owner || index.epoch != quote(9)))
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
    let before = payer.lamports();
    let fresh = prepare_tracked_vault(
        master,
        TrackedVaultAccounts {
            owner: payer,
            business,
            authority: &c[0],
            record: vault_record,
            mint: &c[l.mint],
            vault: &c[l.destination],
            token: &c[l.token],
            system,
            associated,
        },
        &rent,
        &mut index,
        &mut invoke,
    )?;
    if index.open_vaults == 0 {
        return Err(invalid());
    }
    if before
        .checked_sub(payer.lamports())
        .ok_or(ProgramError::Custom(136))?
        > quote(57)
    {
        return Err(ProgramError::Custom(138));
    }
    if fresh {
        vault_record
            .try_borrow_mut_data()?
            .copy_from_slice(&vault_record_bytes(
                business.key,
                c[l.mint].key,
                c[l.token].key,
            ));
    }
    let expected_core = expected_core(c, &l, finalizing, &rent, &read_clock()?)?;
    if expected_core.tokens < quote(41) || expected_core.native < quote(49) {
        return Err(ProgramError::Custom(138));
    }
    let prefix = if finalizing {
        abi::FINALIZE_PREFIX
    } else {
        abi::DRAIN_PREFIX
    };
    let payload = [prefix.as_slice(), &quote(17).to_le_bytes()].concat();
    let mut metas = vec![AccountMeta::new_readonly(*grant_info.key, true)];
    metas.extend(c.iter().enumerate().map(|(role, a)| AccountMeta {
        pubkey: *a.key,
        is_writable: writable(role),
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
        operation: if finalizing {
            abi::FINALIZE_OPERATION
        } else {
            abi::DRAIN_OPERATION
        },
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
    let nonce = grant.nonce.to_le_bytes();
    let grant_bump = [bump];
    let seeds: &[&[u8]] = &[
        GRANT_SEED,
        business.key.as_ref(),
        COORDINATOR.as_ref(),
        &nonce,
        &grant_bump,
    ];
    let grant_bytes = grant.encode()?;
    allocate(
        payer,
        grant_info,
        system,
        (master, GRANT_LEN),
        seeds,
        &rent,
        &mut invoke,
    )?;
    grant_info
        .try_borrow_mut_data()?
        .copy_from_slice(&grant_bytes);
    business
        .try_borrow_mut_data()?
        .copy_from_slice(&business_state.encode()?);
    installation
        .try_borrow_mut_data()?
        .copy_from_slice(&installed.encode()?);
    index_info
        .try_borrow_mut_data()?
        .copy_from_slice(&index.encode()?);
    let mut expected = accounts
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    expected[PREFIX_ACCOUNTS..PREFIX_ACCOUNTS + l.count].copy_from_slice(&expected_core.states);
    let mut infos = vec![grant_info.clone()];
    infos.extend_from_slice(c);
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
    for (info, state) in accounts.iter().zip(&expected) {
        if !state.matches(info)? {
            return Err(ProgramError::Custom(136));
        }
    }
    let refund = payer
        .lamports()
        .checked_add(grant_info.lamports())
        .ok_or(ProgramError::ArithmeticOverflow)?;
    grant_info.try_borrow_mut_data()?.fill(0);
    **grant_info.try_borrow_mut_lamports()? = 0;
    **payer.try_borrow_mut_lamports()? = refund;
    if finalizing {
        installed.obligations = 0;
        installed.cleanup_proof = CleanupProof::SovereignSettledV1;
        installation
            .try_borrow_mut_data()?
            .copy_from_slice(&installed.encode()?);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
