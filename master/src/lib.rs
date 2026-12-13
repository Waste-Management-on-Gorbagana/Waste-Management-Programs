#![deny(unsafe_code)]

#[cfg(feature = "business-fixture")]
pub use wm_tool_interface as tool_interface;

#[cfg(feature = "business-fixture")]
pub mod assets;
#[cfg(feature = "business-fixture")]
pub mod business;
#[cfg(feature = "business-fixture")]
pub mod installations;
pub mod instruction;
#[cfg(feature = "business-fixture")]
mod nft;
#[cfg(feature = "business-fixture")]
pub mod recycler;
#[cfg(feature = "sovereign-fixture")]
pub mod sovereign;
pub mod state;
#[cfg(feature = "business-fixture")]
pub mod tools;
#[cfg(feature = "business-fixture")]
pub mod treasury;

use instruction::MasterInstruction;
use solana_account_info::AccountInfo;
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sysvar::{rent::Rent, Sysvar};
use state::{Config, CONFIG_LEN, CONFIG_SEED};

#[derive(Clone, Copy)]
pub struct ProgramIds {
    pub master: Pubkey,
    pub genesis_authority: Pubkey,
}

fn configured_ids() -> Option<ProgramIds> {
    #[cfg(feature = "test-fixture")]
    {
        Some(ProgramIds {
            master: Pubkey::new_from_array([42; 32]),
            genesis_authority: option_env!("WM_GENESIS_AUTHORITY")
                .map(Pubkey::from_str_const)
                .unwrap_or(Pubkey::new_from_array([44; 32])),
        })
    }
    #[cfg(not(feature = "test-fixture"))]
    {
        match (
            option_env!("WM_MASTER_PROGRAM_ID"),
            option_env!("WM_GENESIS_AUTHORITY"),
        ) {
            (Some(master), Some(authority)) => Some(ProgramIds {
                master: Pubkey::from_str_const(master),
                genesis_authority: Pubkey::from_str_const(authority),
            }),
            _ => None,
        }
    }
}

#[cfg(not(feature = "no-entrypoint"))]
#[allow(unsafe_code)]
mod entrypoint {
    use super::process_instruction;
    solana_program_entrypoint::entrypoint!(process_instruction);
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let ids = configured_ids().ok_or(ProgramError::IncorrectProgramId)?;
    process_with(
        program_id,
        &ids,
        accounts,
        data,
        Rent::get,
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

fn process_with<'info>(
    program_id: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    invoke: impl FnMut(
        &solana_instruction::Instruction,
        &[AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> ProgramResult,
) -> ProgramResult {
    if program_id != &ids.master
        || ids.master == Pubkey::default()
        || ids.genesis_authority == Pubkey::default()
    {
        return Err(ProgramError::IncorrectProgramId);
    }
    #[cfg(feature = "business-fixture")]
    if matches!(
        data.first(),
        Some(&tools::REGISTER_TAG) | Some(&tools::RETIRE_TAG) | Some(&tools::SET_STAKE_TAG)
    ) {
        return tools::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if matches!(data.first(), Some(14..=21)) {
        return treasury::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&assets::NATIVE_POLICY_TAG) {
        return assets::set_native_policy(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if matches!(
        data.first(),
        Some(&assets::APPROVE_TAG) | Some(&assets::RETIRE_TAG)
    ) {
        return assets::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if matches!(
        data.first(),
        Some(&installations::INSTALL)
            | Some(&installations::REFUND)
            | Some(&installations::TOP_UP)
            | Some(&installations::REFUND_SETTLED_RECYCLER)
    ) {
        return installations::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&recycler::RECYCLE) {
        return recycler::process(
            program_id,
            accounts,
            data,
            read_rent,
            wm_tool_interface::invocation_height,
            invoke,
        );
    }
    #[cfg(feature = "sovereign-cleanup-fixture")]
    if data.first() == Some(&sovereign::cleanup::CLEANUP) {
        return sovereign::cleanup::process(
            program_id,
            accounts,
            data,
            read_rent,
            wm_tool_interface::invocation_height,
            invoke,
        );
    }
    #[cfg(feature = "sovereign-settlement-fixture")]
    if matches!(
        data.first(),
        Some(&sovereign::settlement::DRAIN) | Some(&sovereign::settlement::FINALIZE)
    ) {
        return sovereign::settlement::process(
            program_id,
            accounts,
            data,
            read_rent,
            wm_tool_interface::invocation_height,
            solana_sysvar::clock::Clock::get,
            invoke,
        );
    }
    #[cfg(feature = "sovereign-settlement-fixture")]
    if data.first() == Some(&installations::REFUND_FINALIZED_SOVEREIGN) {
        return installations::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "sovereign-cleanup-fixture")]
    if data.first() == Some(&installations::REFUND_SETTLED_SOVEREIGN) {
        return installations::process(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "sovereign-fixture")]
    if data.first() == Some(&sovereign::CREATE) {
        return sovereign::process(
            program_id,
            accounts,
            data,
            read_rent,
            wm_tool_interface::invocation_height,
            invoke,
        );
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&business::ESTABLISH_TAG) {
        return business::establish(program_id, accounts, data, read_rent, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&business::TRANSFER_TAG) {
        return business::transfer(program_id, accounts, data, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&business::TOP_UP_TAG) {
        return business::top_up(program_id, accounts, data, invoke);
    }
    #[cfg(feature = "business-fixture")]
    if data.first() == Some(&business::DISSOLVE_TAG) {
        return business::dissolve(program_id, accounts, data, read_rent, invoke);
    }
    let instruction = MasterInstruction::decode(data)?;
    if let MasterInstruction::Initialize(config) = instruction {
        return initialize_with(ids, accounts, config, read_rent, invoke);
    }
    if accounts.len() != 2 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let config_account = &accounts[0];
    let actor = &accounts[1];
    let expected = Pubkey::find_program_address(&[CONFIG_SEED], &ids.master).0;
    if config_account.key != &expected
        || config_account.owner != &ids.master
        || config_account.executable
        || !config_account.is_writable
        || config_account.is_signer
        || actor.executable
        || actor.key == config_account.key
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if !actor.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let current = Config::decode(&config_account.try_borrow_data()?)?;
    let next = instruction.apply(&current, actor.key)?;
    let encoded = next.encode()?;
    config_account
        .try_borrow_mut_data()?
        .copy_from_slice(&encoded);
    Ok(())
}

#[inline(never)]
fn initialize_with<'info>(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    config: Config,
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(
        &solana_instruction::Instruction,
        &[AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> ProgramResult,
) -> ProgramResult {
    if accounts.len() != 5 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let payer = &accounts[0];
    let target = &accounts[1];
    let mint = &accounts[2];
    let token_program = &accounts[3];
    let system_program = &accounts[4];
    let (address, bump) = Pubkey::find_program_address(&[CONFIG_SEED], &ids.master);
    if payer.key != &ids.genesis_authority
        || config.authority != ids.genesis_authority
        || config.pending_authority != Pubkey::default()
        || config.revision != 0
        || config.transfer_nonce != 0
        || !config.paused
        || config.relayer_enabled
    {
        return Err(ProgramError::InvalidArgument);
    }
    if !payer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if !payer.is_writable
        || payer.owner != &solana_sdk_ids::system_program::ID
        || payer.executable
        || !payer.data_is_empty()
        || target.key != &address
        || target.is_signer
        || !target.is_writable
        || target.executable
        || target.owner != &solana_sdk_ids::system_program::ID
        || !target.data_is_empty()
        || mint.key != &config.wm_mint
        || mint.owner != &spl_token::ID
        || mint.is_writable
        || mint.is_signer
        || mint.executable
        || token_program.key != &spl_token::ID
        || !token_program.executable
        || token_program.is_writable
        || system_program.key != &solana_sdk_ids::system_program::ID
        || !system_program.executable
        || system_program.is_writable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    for (index, account) in accounts.iter().enumerate() {
        if accounts[..index]
            .iter()
            .any(|previous| previous.key == account.key)
        {
            return Err(ProgramError::InvalidArgument);
        }
    }
    let mint_data = mint.try_borrow_data()?;
    if mint_data.len() != spl_token::state::Mint::LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    let parsed_mint = spl_token::state::Mint::unpack(&mint_data)?;
    let expected_stake = 10u64
        .checked_pow(u32::from(parsed_mint.decimals))
        .and_then(|scale| scale.checked_mul(100_000))
        .ok_or(ProgramError::ArithmeticOverflow)?;
    if config.creation_stake_units != expected_stake
        || config.default_tool_stake_units != expected_stake
    {
        return Err(ProgramError::InvalidArgument);
    }
    let encoded = config.encode()?;
    let rent = read_rent()?.minimum_balance(CONFIG_LEN);
    let payer_before = payer.try_lamports()?;
    let target_before = target.try_lamports()?;
    let funding = rent.saturating_sub(target_before);
    let target_after = target_before
        .checked_add(funding)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let payer_after = payer_before
        .checked_sub(funding)
        .ok_or(ProgramError::InsufficientFunds)?;
    let mint_before: [u8; spl_token::state::Mint::LEN] = mint_data.as_ref().try_into().unwrap();
    drop(mint_data);
    {
        let _payer = payer.try_borrow_mut_lamports()?;
        let _target = target.try_borrow_mut_lamports()?;
        let _data = target.try_borrow_mut_data()?;
    }
    let signer_bump = [bump];
    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &signer_bump]];
    if target_before == 0 {
        invoke(
            &solana_system_interface::instruction::create_account(
                payer.key,
                target.key,
                rent,
                CONFIG_LEN as u64,
                &ids.master,
            ),
            &[payer.clone(), target.clone(), system_program.clone()],
            seeds,
        )?;
    } else {
        if funding > 0 {
            invoke(
                &solana_system_interface::instruction::transfer(payer.key, target.key, funding),
                &[payer.clone(), target.clone(), system_program.clone()],
                &[],
            )?;
            if payer.try_lamports()? != payer_after
                || target.try_lamports()? != target_after
                || target.owner != &solana_sdk_ids::system_program::ID
                || !target.data_is_empty()
            {
                return Err(ProgramError::InvalidAccountData);
            }
        }
        invoke(
            &solana_system_interface::instruction::allocate(target.key, CONFIG_LEN as u64),
            &[target.clone(), system_program.clone()],
            seeds,
        )?;
        if payer.try_lamports()? != payer_after
            || target.try_lamports()? != target_after
            || target.owner != &solana_sdk_ids::system_program::ID
            || target.data_len() != CONFIG_LEN
            || target.try_borrow_data()?.iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        invoke(
            &solana_system_interface::instruction::assign(target.key, &ids.master),
            &[target.clone(), system_program.clone()],
            seeds,
        )?;
    }
    if payer.try_lamports()? != payer_after
        || target.try_lamports()? != target_after
        || target.owner != &ids.master
        || target.data_len() != CONFIG_LEN
        || target.try_borrow_data()?.iter().any(|byte| *byte != 0)
        || mint.try_borrow_data()?.as_ref() != mint_before
    {
        return Err(ProgramError::InvalidAccountData);
    }
    target.try_borrow_mut_data()?.copy_from_slice(&encoded);
    Ok(())
}

#[cfg(test)]
mod tests;
