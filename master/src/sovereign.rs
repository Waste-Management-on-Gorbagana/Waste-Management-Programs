use crate::{
    assets::{bound_policy, native_policy, verify_approved_mint},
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
use sovereign_protocol_abi::{
    accounts::{
        EngineOwnershipV1, EnginePoolV2, EngineState, Lifecycle, SovereignName,
        SovereignOwnershipV1, SovereignV2,
    },
    decode_account,
    fee_policy::InventoryFeePolicyV1,
    instructions::{CoordinatorFeePolicyCreateInstruction, CreateSovereignArgs},
    pda::{CoordinatorPda, EnginePda, OwnershipPda},
    AccountLayout, AccountView,
};
use wm_tool_interface::{
    account_commitment, payload_commitment, OperationGrant, GRANT_LEN, GRANT_SEED,
};

pub const CREATE: u8 = 32;
pub const COORDINATOR: Pubkey = Pubkey::new_from_array([6; 32]);
pub const ENGINE: Pubkey = Pubkey::new_from_array([5; 32]);
const HEADER: usize = 73;
const FIXED: usize = 14;
const NEW_ROLES: [usize; 8] = [6, 7, 8, 9, 10, 11, 19, 20];

#[cfg(feature = "sovereign-cleanup-fixture")]
pub(crate) mod cleanup;

#[cfg(feature = "sovereign-settlement-fixture")]
pub(crate) mod settlement;

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    read_height: impl FnOnce() -> Result<usize, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != HEADER + 274 || data[0] != CREATE {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != FIXED + 21 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let instruction = CoordinatorFeePolicyCreateInstruction::decode(&data[HEADER..])
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    let schema = instruction.account_schema();
    let CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args } =
        instruction;
    let c = &accounts[FIXED..];
    let [owner, config_info, business, asset, index_info, registry, installation, wm_mint, creation_vault, tool_vault, native, asset_policy, vault_record, grant_info] =
        &accounts[..FIXED]
    else {
        unreachable!()
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    for (i, account) in accounts.iter().enumerate() {
        let writable = if i < FIXED {
            [0, 2, 4, 6, 13].contains(&i)
        } else {
            schema.declared[i - FIXED].privileges.writable
        };
        if account.is_writable != writable
            || (i != 0 && account.is_signer)
            || accounts[..i].iter().enumerate().any(|(j, prior)| {
                prior.key == account.key
                    && !([7, FIXED + 12].contains(&i) && [7, FIXED + 12].contains(&j))
            })
        {
            return Err(ProgramError::InvalidAccountData);
        }
    }
    if !empty_system_account(owner)
        || config_info.owner != master
        || config_info.executable
        || config_info.key != &Pubkey::find_program_address(&[CONFIG_SEED], master).0
        || c[18].key != &COORDINATOR
        || c[15].key != &ENGINE
        || !c[18].executable
        || !c[15].executable
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(c[18].owner)
        || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(c[15].owner)
        || c[16].key != &system_program::ID
        || !c[16].executable
        || c[14].key != c[12].owner
        || !c[14].executable
        || !empty_system_account(grant_info)
        || NEW_ROLES.iter().any(|i| !empty_system_account(&c[*i]))
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let quoted = |offset: usize| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
    if quoted(65) == 0 || args.requested_inventory == 0 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let config = Config::decode(&config_info.try_borrow_data()?)?;
    if config.revision != quoted(1) {
        return Err(ProgramError::Custom(101));
    }
    if config.paused {
        return Err(ProgramError::Custom(100));
    }
    let (mut business_state, authority_bump) =
        bound_business_state(master, business, asset, &c[0])?;
    if business_state.closed || business_state.closing || !business_state.treasury_enabled {
        return Err(ProgramError::Custom(121));
    }
    if business_state.ownership_epoch != quoted(9) {
        return Err(ProgramError::Custom(102));
    }
    verify_asset(asset, owner.key, c[0].key)?;
    let policy = bound_registration(master, registry)?;
    if policy.program != COORDINATOR
        || policy.status != ToolStatus::Active
        || policy.interface_version != 1
        || policy.stake_scope != StakeScope::Instance
    {
        return Err(ProgramError::Custom(129));
    }
    if policy.revision != quoted(33) {
        return Err(ProgramError::Custom(106));
    }
    let mut installed = bound_installation(master, installation)?;
    let floor = CoordinatorPda::Sovereign {
        sovereign_id: args.expected_sovereign_id,
    }
    .derive(&COORDINATOR.to_bytes())
    .map_err(|_| ProgramError::InvalidSeeds)?;
    if c[6].key.to_bytes() != floor.address
        || installed.business != *business.key
        || installed.tool != COORDINATOR
        || installed.scope != StakeScope::Instance
        || installed.instance != *c[6].key
        || installed.mint != *wm_mint.key
        || installed.vault != *tool_vault.key
        || wm_mint.key != &config.wm_mint
        || wm_mint.key != &business_state.stake_mint
        || wm_mint.owner != &spl_token::ID
        || wm_mint.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    spl_token::state::Mint::unpack(&wm_mint.try_borrow_data()?)?;
    if installed.revision != quoted(25) {
        return Err(ProgramError::Custom(106));
    }
    if installed.released
        || installed.used
        || installed.obligations != 0
        || installed.cleanup_proof != CleanupProof::None
        || business_state.tool_installations == 0
    {
        return Err(ProgramError::Custom(132));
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
    let native_policy = native_policy(master, native)?
        .filter(|p| p.enabled)
        .ok_or(ProgramError::Custom(125))?;
    if native_policy.revision != quoted(49)
        || bound_policy(master, asset_policy)?.revision != quoted(57)
    {
        return Err(ProgramError::Custom(106));
    }
    verify_approved_mint(master, asset_policy, &c[12])?;
    let mut index = bound_index(master, business, index_info)?;
    if index.closed || index.closing {
        return Err(ProgramError::Custom(121));
    }
    if index.revision != quoted(41) {
        return Err(ProgramError::Custom(123));
    }
    if index.open_vaults == 0 || c[13].key != &vault_address(c[0].key, c[12].key, c[14].key) {
        return Err(ProgramError::InvalidAccountData);
    }
    check_vault_record(master, business.key, c[12].key, c[14].key, vault_record)?;
    let source_after = token_account(&c[13], &c[12], c[0].key, true)?
        .amount
        .checked_sub(args.requested_inventory)
        .ok_or(ProgramError::InsufficientFunds)?;
    let lamports_before: [u64; 21] = std::array::from_fn(|i| c[i].lamports());
    business_state.advance_tool_nonce(quoted(17))?;
    installed.revision = installed
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    installed.used = true;
    installed.obligations = 1;
    index.revision = index
        .revision
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let mut payload = b"WMSOV001".to_vec();
    payload.extend_from_slice(&quoted(17).to_le_bytes());
    payload.extend_from_slice(&data[HEADER..]);
    let mut metas = Vec::with_capacity(22);
    metas.push(AccountMeta::new_readonly(*grant_info.key, true));
    for (account, spec) in c.iter().zip(schema.declared) {
        metas.push(AccountMeta {
            pubkey: *account.key,
            is_signer: spec.privileges.signer,
            is_writable: spec.privileges.writable,
        });
    }
    let grant = OperationGrant {
        business: *business.key,
        authority: *c[0].key,
        tool: COORDINATOR,
        installation: *installation.key,
        ownership_epoch: business_state.ownership_epoch,
        config_revision: config.revision,
        tool_revision: policy.revision,
        nonce: quoted(17),
        operation: 1,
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
    let seeds = [
        GRANT_SEED,
        business.key.as_ref(),
        COORDINATOR.as_ref(),
        &nonce,
        &grant_bump,
    ];
    let rent = read_rent()?;
    allocate(
        owner,
        grant_info,
        &c[16],
        (master, GRANT_LEN),
        &seeds,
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
    let mut infos = Vec::with_capacity(22);
    infos.push(grant_info.clone());
    infos.extend_from_slice(c);
    let authority_bump = [authority_bump];
    invoke(
        &Instruction {
            program_id: COORDINATOR,
            accounts: metas,
            data: payload,
        },
        &infos,
        &[
            &seeds,
            &[AUTHORITY_SEED, business.key.as_ref(), &authority_bump],
        ],
    )?;
    if !empty_system_account(&c[0])
        || token_account(&c[13], &c[12], c[0].key, true)?.amount != source_after
        || c[13].lamports() != lamports_before[13]
        || c[1].lamports() != lamports_before[1]
        || grant_info.try_borrow_data()?.as_ref() != encoded
    {
        return Err(ProgramError::Custom(136));
    }
    let spent = lamports_before[0]
        .checked_sub(c[0].lamports())
        .ok_or(ProgramError::Custom(136))?;
    if spent > quoted(65) {
        return Err(ProgramError::Custom(138));
    }
    if c[0].lamports() != 0 && c[0].lamports() < rent.minimum_balance(0) {
        return Err(ProgramError::Custom(136));
    }
    let accounted = NEW_ROLES
        .iter()
        .chain(std::iter::once(&2))
        .try_fold(0u64, |sum, i| {
            let increase = c[*i]
                .lamports()
                .checked_sub(lamports_before[*i])
                .ok_or(ProgramError::Custom(136))?;
            sum.checked_add(increase)
                .ok_or(ProgramError::ArithmeticOverflow)
        })?;
    if spent != accounted {
        return Err(ProgramError::Custom(136));
    }
    let fee_policy = check_floor(c, &args)?;
    check_engine(c, &args, &fee_policy)?;
    check_ownership(c)?;
    let refund = owner
        .lamports()
        .checked_add(grant_info.lamports())
        .ok_or(ProgramError::ArithmeticOverflow)?;
    grant_info.try_borrow_mut_data()?.fill(0);
    **grant_info.try_borrow_mut_lamports()? = 0;
    **owner.try_borrow_mut_lamports()? = refund;
    Ok(())
}

#[inline(never)]
fn load<T: AccountLayout>(account: &AccountInfo<'_>, owner: &Pubkey) -> Result<T, ProgramError> {
    if account.executable {
        return Err(ProgramError::Custom(136));
    }
    decode_account(
        AccountView {
            address: &account.key.to_bytes(),
            owner: &account.owner.to_bytes(),
            data: &account.try_borrow_data()?,
        },
        &account.key.to_bytes(),
        &owner.to_bytes(),
    )
    .map_err(|_| ProgramError::Custom(136))
}

#[inline(never)]
fn check_floor(
    c: &[AccountInfo<'_>],
    args: &CreateSovereignArgs,
) -> Result<InventoryFeePolicyV1, ProgramError> {
    let floor: SovereignV2 = load(&c[6], &COORDINATOR)?;
    let normalized = sovereign_protocol_abi::names::normalize_sovereign_name(&args.display_name)
        .map_err(|_| ProgramError::Custom(136))?;
    if floor.lifecycle != Lifecycle::Open
        || floor.creator_control_renounced
        || floor.creator != c[0].key.to_bytes()
        || floor.rent_refund_recipient != c[0].key.to_bytes()
        || floor.sovereign_id != args.expected_sovereign_id
        || floor.display_name != normalized.display_name
        || floor.normalized_name_hash != normalized.normalized_name_hash
        || floor.image_uri != args.image_uri
        || floor.base_price != args.base_price
        || floor.initial_spendable_inventory != args.requested_inventory
        || floor.token_mint != c[12].key.to_bytes()
        || floor.token_program != c[14].key.to_bytes()
        || floor.approved_token != c[3].key.to_bytes()
        || floor.vetted_launcher != c[4].key.to_bytes()
        || floor.launcher_verifier != c[5].key.to_bytes()
        || floor.engine_pool != c[8].key.to_bytes()
        || floor.sovereign_name != c[7].key.to_bytes()
        || floor.engine_gor_vault != c[10].key.to_bytes()
        || floor.engine_token_vault != c[11].key.to_bytes()
    {
        return Err(ProgramError::Custom(136));
    }
    let name_address = CoordinatorPda::SovereignName {
        creator: &floor.creator,
        normalized_name_hash: &floor.normalized_name_hash,
    }
    .derive(&COORDINATOR.to_bytes())
    .map_err(|_| ProgramError::InvalidSeeds)?;
    let name: SovereignName = load(&c[7], &COORDINATOR)?;
    if c[7].key.to_bytes() != name_address.address
        || name.creator != floor.creator
        || name.sovereign != c[6].key.to_bytes()
        || name.rent_refund_recipient != floor.creator
        || name.normalized_name_hash != floor.normalized_name_hash
    {
        return Err(ProgramError::Custom(136));
    }
    Ok(floor.fee_policy)
}

#[inline(never)]
fn check_engine(
    c: &[AccountInfo<'_>],
    args: &CreateSovereignArgs,
    fee: &InventoryFeePolicyV1,
) -> ProgramResult {
    let floor = c[6].key.to_bytes();
    let pool_key = c[8].key.to_bytes();
    for (pda, i) in [
        (EnginePda::EnginePool { sovereign: &floor }, 8),
        (
            EnginePda::BinArray {
                sovereign: &floor,
                page_index: 0,
            },
            9,
        ),
        (
            EnginePda::GorVault {
                engine_pool: &pool_key,
            },
            10,
        ),
        (
            EnginePda::TokenVault {
                engine_pool: &pool_key,
            },
            11,
        ),
    ] {
        if pda
            .derive(&ENGINE.to_bytes())
            .map_err(|_| ProgramError::InvalidSeeds)?
            .address
            != c[i].key.to_bytes()
        {
            return Err(ProgramError::Custom(136));
        }
    }
    let pool: EnginePoolV2 = load(&c[8], &ENGINE)?;
    if pool.pool_state != EngineState::Trading
        || pool.sovereign != floor
        || pool.coordinator_program != COORDINATOR.to_bytes()
        || pool.creator != c[0].key.to_bytes()
        || pool.rent_refund_recipient != c[0].key.to_bytes()
        || pool.token_mint != c[12].key.to_bytes()
        || pool.token_program != c[14].key.to_bytes()
        || pool.gor_vault != c[10].key.to_bytes()
        || pool.token_vault != c[11].key.to_bytes()
        || pool.initial_spendable_inventory != args.requested_inventory
        || pool.spendable_token_reserve != args.requested_inventory
        || pool.base_price != args.base_price
        || pool.outstanding_settled_tokens != 0
        || pool.principal_gor_reserve != 0
        || pool.unclaimed_creator_fees != 0
        || pool.fee_policy != *fee
        || pool.open_vault_count != 2
        || pool.open_bin_array_count != 1
        || pool.highest_allocated_page != 0
        || c[9].owner != &ENGINE
        || c[10].owner != &ENGINE
        || token_account(&c[11], &c[12], c[8].key, true)?.amount != args.requested_inventory
    {
        return Err(ProgramError::Custom(136));
    }
    Ok(())
}

#[inline(never)]
fn check_ownership(c: &[AccountInfo<'_>]) -> ProgramResult {
    let coordinator: SovereignOwnershipV1 = load(&c[19], &COORDINATOR)?;
    let engine: EngineOwnershipV1 = load(&c[20], &ENGINE)?;
    for (pda, program, i) in [
        (
            OwnershipPda::Coordinator {
                sovereign: &c[6].key.to_bytes(),
            },
            COORDINATOR,
            19,
        ),
        (
            OwnershipPda::Engine {
                engine_pool: &c[8].key.to_bytes(),
            },
            ENGINE,
            20,
        ),
    ] {
        if pda
            .derive(&program.to_bytes())
            .map_err(|_| ProgramError::InvalidSeeds)?
            .address
            != c[i].key.to_bytes()
        {
            return Err(ProgramError::Custom(136));
        }
    }
    let owner = coordinator.authority;
    if owner != engine.authority
        || owner.sovereign != c[6].key.to_bytes()
        || owner.engine_pool != c[8].key.to_bytes()
        || owner.original_creator != c[0].key.to_bytes()
        || owner.current_owner != c[0].key.to_bytes()
        || owner.permanently_locked
        || owner.ownership_revision != 0
        || coordinator.offer.active
        || coordinator.sale_nonce != 0
    {
        return Err(ProgramError::Custom(136));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
