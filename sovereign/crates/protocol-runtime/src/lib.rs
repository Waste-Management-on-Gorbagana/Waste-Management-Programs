#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(any(
    feature = "business-cleanup-fixture",
    feature = "business-settlement-fixture",
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
mod account_close;
mod account_snapshot;
#[cfg(feature = "admin-eligibility")]
pub mod admin_eligibility;
#[cfg(any(feature = "approval-sbf-fixture", feature = "admin-eligibility"))]
pub mod approval;
#[cfg(feature = "production-lifecycle")]
pub mod bin_page_allocation;
pub mod bin_pages;
#[cfg(feature = "business-cleanup-fixture")]
pub mod business_cleanup;
#[cfg(any(
    feature = "business-settlement-fixture",
    all(test, feature = "production-lifecycle")
))]
pub mod business_settlement;
pub mod buy_settlement;
#[cfg(any(
    feature = "business-settlement-fixture",
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod closure_accounting;
pub mod coordinator_buy;
pub mod coordinator_sell;
pub mod cpi;
pub mod creation;
pub mod creation_approval;
#[cfg(feature = "creation-eligibility")]
pub mod creation_eligibility;
pub mod creation_funding;
pub mod dispatch;
pub mod engine_initialization;
#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod fee_claim;
pub mod fee_policy;
pub mod gor_transfer;
pub mod initialization;
pub mod mint;
#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod owner_close;
#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod owner_close_harvest;
#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod owner_final_cleanup;
#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub mod owner_page_cleanup;
pub mod ownership;
pub mod program_boundary;
pub mod sell_settlement;
pub mod sovereign_account;
pub mod sysvars;
pub mod token_transfer;
pub mod token_vault;
pub mod transfer_fee;

use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::account_metas::{AccountMetaView, AccountSchema, MetaError};
use sovereign_protocol_abi::accounts::{EnginePool, GorVault, Sovereign};
use sovereign_protocol_abi::instructions::{CoordinatorInstruction, EngineInstruction};
use sovereign_protocol_abi::pda::{CoordinatorPda, EnginePda, PdaError};
use sovereign_protocol_abi::privileges::Privileges;
use sovereign_protocol_abi::return_data::ReturnError;
use sovereign_protocol_abi::{decode_account, AbiError, AccountLayout, AccountView, PubkeyBytes};

#[inline(always)]
pub(crate) fn swap_profile_checkpoint(label: &str) {
    #[cfg(feature = "swap-profile")]
    {
        solana_program::log::sol_log(label);
        solana_program::log::sol_log_compute_units();
    }
    #[cfg(not(feature = "swap-profile"))]
    let _ = label;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    Abi(AbiError),
    Metas(MetaError),
    Program(ProgramError),
    WrongProgram,
    ExecutableDataAccount,
    Return(ReturnError),
    OperationMismatch,
    Coordinator(sovereign_protocol_abi::errors::CoordinatorError),
    Engine(sovereign_protocol_abi::errors::EngineError),
    Pda(PdaError),
    AccountRelationship,
    TokenAccountPolicy,
    MintPolicy,
    UnsupportedTokenProgram,
    UnsupportedMintExtension,
    UnsafeFreezeAuthority,
    TransferFeeQuoteStale,
    TransferFeeCalculationFailed,
    InverseTransferFeeFailed,
    InsufficientTokenBalance,
    TokenCreditOverflow,
    GorVaultInsolvent,
    TokenVaultInsolvent,
    VaultAccountingMismatch,
    TokenSurplusRequiresSweep,
    TransferFeeBalanceMismatch,
    TokenSettlementMismatch,
    BinAccountingMismatch,
    SellSlippageExceeded,
    BuySlippageExceeded,
    BuyRefundMismatch,
    SwapFeeExceeded,
    SellCursorUnresolved,
    Math(sovereign_engine_math::MathError),
    FeePolicy(sovereign_engine_math::fee_policy::FeePolicyError),
    FeePolicyRevisionMismatch,
    FeePolicyTradingUnavailable,
}

fn validate_runtime_account_identity(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    expected_owner: &Pubkey,
) -> Result<(), RuntimeError> {
    if account.key != expected_address {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if account.owner != expected_owner {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    Ok(())
}

#[inline(never)]
pub fn decode_runtime_account<Account: AccountLayout>(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    expected_owner: &Pubkey,
) -> Result<Account, RuntimeError> {
    validate_runtime_account_identity(account, expected_address, expected_owner)?;
    let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
    decode_account(
        AccountView {
            address: &account.key.to_bytes(),
            owner: &account.owner.to_bytes(),
            data: &data,
        },
        &expected_address.to_bytes(),
        &expected_owner.to_bytes(),
    )
    .map_err(RuntimeError::Abi)
}

pub(crate) fn decode_runtime_bin_array_buffer(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    expected_owner: &Pubkey,
) -> Result<sovereign_protocol_abi::BinArrayBuffer, RuntimeError> {
    validate_runtime_account_identity(account, expected_address, expected_owner)?;
    let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
    sovereign_protocol_abi::decode_bin_array_buffer(
        AccountView {
            address: &account.key.to_bytes(),
            owner: &account.owner.to_bytes(),
            data: &data,
        },
        &expected_address.to_bytes(),
        &expected_owner.to_bytes(),
    )
    .map_err(RuntimeError::Abi)
}

pub fn load_engine_authority(
    authority: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
) -> Result<Sovereign, RuntimeError> {
    if !authority.is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    load_linked_sovereign(authority, pool_account, engine_program, coordinator_program)
}

pub(crate) fn load_linked_sovereign(
    authority: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
) -> Result<Sovereign, RuntimeError> {
    let sovereign: Sovereign =
        decode_runtime_account(authority, authority.key, coordinator_program)?;
    let canonical = CoordinatorPda::Sovereign {
        sovereign_id: sovereign.sovereign_id,
    }
    .derive(&coordinator_program.to_bytes())
    .map_err(RuntimeError::Pda)?;
    canonical
        .validate(&authority.key.to_bytes(), sovereign.bump)
        .map_err(RuntimeError::Pda)?;
    let pool = load_engine_pool(
        pool_account,
        engine_program,
        coordinator_program,
        authority.key,
    )?;
    if sovereign.engine_pool != pool_account.key.to_bytes()
        || sovereign.engine_gor_vault != pool.gor_vault
        || sovereign.engine_token_vault != pool.token_vault
        || sovereign.creator != pool.creator
        || sovereign.token_mint != pool.token_mint
        || sovereign.token_program != pool.token_program
        || sovereign.token_decimals != pool.token_decimals
        || sovereign.base_price != pool.base_price
        || sovereign.initial_spendable_inventory != pool.initial_spendable_inventory
        || sovereign.creator_swap_fee_bps != pool.creator_swap_fee_bps
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(sovereign)
}

pub fn load_engine_pool(
    account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<EnginePool, RuntimeError> {
    let sovereign_bytes = sovereign.to_bytes();
    let engine_bytes = engine_program.to_bytes();
    let canonical = EnginePda::EnginePool {
        sovereign: &sovereign_bytes,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    let pool: EnginePool = decode_runtime_account(
        account,
        &Pubkey::new_from_array(canonical.address),
        engine_program,
    )?;
    canonical
        .validate(&account.key.to_bytes(), pool.bump)
        .map_err(RuntimeError::Pda)?;
    if pool.sovereign != sovereign_bytes
        || pool.coordinator_program != coordinator_program.to_bytes()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let gor_vault = EnginePda::GorVault {
        engine_pool: &canonical.address,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    gor_vault
        .validate(&pool.gor_vault, pool.gor_vault_bump)
        .map_err(RuntimeError::Pda)?;
    let token_vault = EnginePda::TokenVault {
        engine_pool: &canonical.address,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    if pool.token_vault != token_vault.address {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(pool)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedGorVault {
    pub pool: EnginePool,
    pub vault: GorVault,
    pub lamports: u64,
    pub rent_exempt_minimum: u64,
    pub transferable_lamports: u64,
    pub unsolicited_surplus: u64,
}

pub fn load_gor_vault(
    pool_account: &AccountInfo<'_>,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<LoadedGorVault, RuntimeError> {
    load_gor_vault_with_rent(
        pool_account,
        vault_account,
        engine_program,
        coordinator_program,
        sovereign,
        sysvars::read_rent,
    )
}

fn load_gor_vault_with_rent(
    pool_account: &AccountInfo<'_>,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<LoadedGorVault, RuntimeError> {
    let pool = load_engine_pool(pool_account, engine_program, coordinator_program, sovereign)?;
    load_gor_vault_for_validated_pool(
        pool_account.key,
        vault_account,
        engine_program,
        sovereign,
        &pool,
        read_rent,
    )
}

#[inline(never)]
fn load_gor_vault_for_validated_pool(
    pool_address: &Pubkey,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    sovereign: &Pubkey,
    pool: &EnginePool,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<LoadedGorVault, RuntimeError> {
    let pool_address = pool_address.to_bytes();
    let canonical = sovereign_protocol_abi::pda::CanonicalPda {
        address: pool.gor_vault,
        bump: pool.gor_vault_bump,
    };
    let vault: GorVault = decode_runtime_account(
        vault_account,
        &Pubkey::new_from_array(canonical.address),
        engine_program,
    )?;
    canonical
        .validate(&vault_account.key.to_bytes(), vault.bump)
        .map_err(RuntimeError::Pda)?;
    if vault.sovereign != sovereign.to_bytes() || vault.engine_pool != pool_address {
        return Err(RuntimeError::AccountRelationship);
    }
    if vault.accounted_principal_gor != pool.principal_gor_reserve
        || vault.accounted_creator_fees != pool.unclaimed_creator_fees
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    let accounted = pool
        .principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or(RuntimeError::Math(
            sovereign_engine_math::MathError::ArithmeticOverflow,
        ))?;
    let lamports = vault_account
        .try_lamports()
        .map_err(RuntimeError::Program)?;
    let rent_exempt_minimum = read_rent()?.minimum_balance(GorVault::LEN);
    let transferable_lamports = lamports
        .checked_sub(rent_exempt_minimum)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    let unsolicited_surplus = transferable_lamports
        .checked_sub(accounted)
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    Ok(LoadedGorVault {
        pool: pool.clone(),
        vault,
        lamports,
        rent_exempt_minimum,
        transferable_lamports,
        unsolicited_surplus,
    })
}

pub fn validate_runtime_metas(
    schema: AccountSchema,
    accounts: &[AccountInfo<'_>],
    expected_addresses: &[PubkeyBytes],
) -> Result<(), RuntimeError> {
    let metas: Vec<_> = accounts
        .iter()
        .map(|account| AccountMetaView {
            address: account.key.to_bytes(),
            privileges: Privileges {
                signer: account.is_signer,
                writable: account.is_writable,
            },
            executable: account.executable,
        })
        .collect();
    schema
        .validate(&metas, expected_addresses)
        .map_err(RuntimeError::Metas)
}

pub fn decode_coordinator_instruction(
    program_id: &Pubkey,
    expected_coordinator: &Pubkey,
    data: &[u8],
) -> Result<CoordinatorInstruction, RuntimeError> {
    if program_id != expected_coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    CoordinatorInstruction::decode(data).map_err(RuntimeError::Abi)
}

pub fn decode_engine_instruction(
    program_id: &Pubkey,
    expected_engine: &Pubkey,
    data: &[u8],
) -> Result<EngineInstruction, RuntimeError> {
    if program_id != expected_engine {
        return Err(RuntimeError::WrongProgram);
    }
    EngineInstruction::decode(data).map_err(RuntimeError::Abi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sysvar::rent::Rent;
    use sovereign_protocol_abi::accounts::VaultState;
    use sovereign_protocol_abi::{discriminator, encode_account};

    fn pool_bytes() -> Vec<u8> {
        let mut data = alloc::vec![0; EnginePool::LEN];
        data[..8].copy_from_slice(&discriminator("account", "EnginePool"));
        data[8] = 1;
        data
    }

    #[test]
    fn engine_authority_requires_canonical_owned_signer_and_matching_pool() {
        let engine = Pubkey::new_from_array([1; 32]);
        let coordinator = Pubkey::new_from_array([2; 32]);
        let wrong = Pubkey::new_from_array([3; 32]);
        let canonical = CoordinatorPda::Sovereign { sovereign_id: 7 }
            .derive(&coordinator.to_bytes())
            .unwrap();
        let sovereign_key = Pubkey::new_from_array(canonical.address);
        let pool_pda = EnginePda::EnginePool {
            sovereign: &canonical.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let pool_key = Pubkey::new_from_array(pool_pda.address);
        let gor = EnginePda::GorVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let token = EnginePda::TokenVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let mut pool_data = pool_bytes();
        let mut pool_lamports = 1;
        let pool_account = AccountInfo::new(
            &pool_key,
            false,
            true,
            &mut pool_lamports,
            &mut pool_data,
            &engine,
            false,
            0,
        );
        let mut pool: EnginePool =
            decode_runtime_account(&pool_account, &pool_key, &engine).unwrap();
        pool.bump = pool_pda.bump;
        pool.gor_vault_bump = gor.bump;
        pool.sovereign = canonical.address;
        pool.coordinator_program = coordinator.to_bytes();
        pool.gor_vault = gor.address;
        pool.token_vault = token.address;
        pool_account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&pool).unwrap());
        let mut sovereign_data = alloc::vec![0; Sovereign::LEN];
        sovereign_data[..8].copy_from_slice(&discriminator("account", "Sovereign"));
        sovereign_data[8] = 1;
        let mut sovereign_lamports = 1;
        let authority = AccountInfo::new(
            &sovereign_key,
            true,
            false,
            &mut sovereign_lamports,
            &mut sovereign_data,
            &coordinator,
            false,
            0,
        );
        let mut sovereign: Sovereign =
            decode_runtime_account(&authority, &sovereign_key, &coordinator).unwrap();
        sovereign.sovereign_id = 7;
        sovereign.bump = canonical.bump;
        sovereign.engine_pool = pool_pda.address;
        sovereign.engine_gor_vault = gor.address;
        sovereign.engine_token_vault = token.address;
        let original = encode_account(&sovereign).unwrap();
        authority
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&original);
        assert_eq!(
            load_engine_authority(&authority, &pool_account, &engine, &coordinator),
            Ok(sovereign.clone())
        );

        let mut unsigned = authority.clone();
        unsigned.is_signer = false;
        assert_eq!(
            load_engine_authority(&unsigned, &pool_account, &engine, &coordinator),
            Err(RuntimeError::Program(
                ProgramError::MissingRequiredSignature
            ))
        );
        let mut forged = authority.clone();
        forged.owner = &wrong;
        let borrowed = authority.try_borrow_mut_data().unwrap();
        assert_eq!(
            load_engine_authority(&forged, &pool_account, &engine, &coordinator),
            Err(RuntimeError::Abi(AbiError::OwnerMismatch))
        );
        forged.owner = &coordinator;
        forged.executable = true;
        assert_eq!(
            load_engine_authority(&forged, &pool_account, &engine, &coordinator),
            Err(RuntimeError::ExecutableDataAccount)
        );
        drop(borrowed);
        forged.executable = false;
        forged.key = &wrong;
        assert_eq!(
            load_engine_authority(&forged, &pool_account, &engine, &coordinator),
            Err(RuntimeError::Pda(PdaError::AddressMismatch))
        );

        for field in 0..12 {
            let mut changed = sovereign.clone();
            match field {
                0 => changed.bump = changed.bump.wrapping_sub(1),
                1 => changed.engine_pool = [9; 32],
                2 => changed.engine_gor_vault = [9; 32],
                3 => changed.engine_token_vault = [9; 32],
                4 => changed.creator = [9; 32],
                5 => changed.token_mint = [9; 32],
                6 => changed.token_program = [9; 32],
                7 => changed.token_decimals = 1,
                8 => changed.base_price = 1,
                9 => changed.initial_spendable_inventory = 1,
                10 => changed.creator_swap_fee_bps = 10,
                _ => changed.sovereign_id += 1,
            }
            authority
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&changed).unwrap());
            assert!(
                load_engine_authority(&authority, &pool_account, &engine, &coordinator).is_err(),
                "field {field}"
            );
        }
        assert_eq!(
            &**pool_account.try_borrow_data().unwrap(),
            encode_account(&pool).unwrap()
        );
    }

    #[test]
    fn runtime_checks_identity_before_borrowing_data() {
        let address = Pubkey::new_from_array([1; 32]);
        let owner = Pubkey::new_from_array([2; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        let mut lamports = 1;
        let mut data = pool_bytes();
        let account = AccountInfo::new(
            &address,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            false,
            0,
        );
        let borrowed = account.try_borrow_mut_data().unwrap();
        assert_eq!(
            decode_runtime_account::<EnginePool>(&account, &wrong, &wrong),
            Err(RuntimeError::Abi(AbiError::AddressMismatch))
        );
        assert_eq!(
            decode_runtime_account::<EnginePool>(&account, &address, &wrong),
            Err(RuntimeError::Abi(AbiError::OwnerMismatch))
        );
        assert_eq!(
            decode_runtime_account::<EnginePool>(&account, &address, &owner),
            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
        );
        drop(borrowed);
        assert_eq!(
            decode_runtime_account::<EnginePool>(&account, &address, &owner)
                .unwrap()
                .account_version,
            1
        );
        assert!(account.try_borrow_mut_data().is_ok());
    }

    #[test]
    fn runtime_decoder_rejects_bad_layouts_and_executable_state() {
        let address = Pubkey::new_from_array([1; 32]);
        let owner = Pubkey::new_from_array([2; 32]);
        for (length, version, state, error) in [
            (391, 1, 0, AbiError::LengthMismatch),
            (393, 1, 0, AbiError::LengthMismatch),
            (392, 2, 0, AbiError::UnsupportedVersion),
            (392, 1, 3, AbiError::InvalidEncoding),
        ] {
            let mut lamports = 1;
            let mut data = pool_bytes();
            data.resize(length, 0);
            data[8] = version;
            data[11] = state;
            let account = AccountInfo::new(
                &address,
                false,
                false,
                &mut lamports,
                &mut data,
                &owner,
                false,
                0,
            );
            assert_eq!(
                decode_runtime_account::<EnginePool>(&account, &address, &owner),
                Err(RuntimeError::Abi(error))
            );
        }
        let mut lamports = 1;
        let mut data = pool_bytes();
        let account = AccountInfo::new(
            &address,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            true,
            0,
        );
        let _borrowed = account.try_borrow_mut_data().unwrap();
        assert_eq!(
            decode_runtime_account::<EnginePool>(&account, &address, &owner),
            Err(RuntimeError::ExecutableDataAccount)
        );
    }

    #[test]
    fn runtime_instruction_decoders_bind_the_program_before_the_bytes() {
        let coordinator = Pubkey::new_from_array([1; 32]);
        let engine = Pubkey::new_from_array([2; 32]);
        let bytes = CoordinatorInstruction::ClaimCreatorFees {}
            .encode()
            .unwrap();
        assert_eq!(
            bytes,
            EngineInstruction::ClaimCreatorFees {}.encode().unwrap()
        );
        assert_eq!(
            decode_coordinator_instruction(&engine, &coordinator, &bytes),
            Err(RuntimeError::WrongProgram)
        );
        assert_eq!(
            decode_engine_instruction(&coordinator, &engine, &[]),
            Err(RuntimeError::WrongProgram)
        );
        assert_eq!(
            decode_coordinator_instruction(&coordinator, &coordinator, &bytes),
            Ok(CoordinatorInstruction::ClaimCreatorFees {})
        );
        assert_eq!(
            decode_engine_instruction(&engine, &engine, &bytes),
            Ok(EngineInstruction::ClaimCreatorFees {})
        );
    }

    #[test]
    fn engine_pool_loader_derives_and_checks_all_pool_address_links() {
        let engine = Pubkey::new_from_array([1; 32]);
        let coordinator = Pubkey::new_from_array([2; 32]);
        let sovereign = Pubkey::new_from_array([3; 32]);
        let canonical = EnginePda::EnginePool {
            sovereign: &sovereign.to_bytes(),
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let key = Pubkey::new_from_array(canonical.address);
        let gor = EnginePda::GorVault {
            engine_pool: &canonical.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let token = EnginePda::TokenVault {
            engine_pool: &canonical.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let mut original = pool_bytes();
        original[9] = canonical.bump;
        original[10] = gor.bump;
        original[14..46].copy_from_slice(&sovereign.to_bytes());
        original[46..78].copy_from_slice(&coordinator.to_bytes());
        original[174..206].copy_from_slice(&gor.address);
        original[206..238].copy_from_slice(&token.address);
        let mut lamports = 1;
        let mut valid = original.clone();
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut valid,
            &engine,
            false,
            0,
        );
        assert!(load_engine_pool(&account, &engine, &coordinator, &sovereign).is_ok());
        for (offset, error) in [
            (9, RuntimeError::Pda(PdaError::NonCanonicalBump)),
            (10, RuntimeError::Pda(PdaError::NonCanonicalBump)),
            (14, RuntimeError::AccountRelationship),
            (46, RuntimeError::AccountRelationship),
            (174, RuntimeError::Pda(PdaError::AddressMismatch)),
            (206, RuntimeError::AccountRelationship),
        ] {
            let mut mutated = original.clone();
            mutated[offset] ^= 1;
            let mut balance = 1;
            let account = AccountInfo::new(
                &key,
                false,
                false,
                &mut balance,
                &mut mutated,
                &engine,
                false,
                0,
            );
            assert_eq!(
                load_engine_pool(&account, &engine, &coordinator, &sovereign),
                Err(error)
            );
        }
    }

    pub(crate) fn gor_fixture(
        principal: u64,
        fees: u64,
    ) -> (Pubkey, Pubkey, Pubkey, Pubkey, Pubkey, EnginePool, GorVault) {
        let engine = Pubkey::new_from_array([1; 32]);
        let coordinator = Pubkey::new_from_array([2; 32]);
        let sovereign = Pubkey::new_from_array([3; 32]);
        let canonical = EnginePda::EnginePool {
            sovereign: &sovereign.to_bytes(),
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let pool_key = Pubkey::new_from_array(canonical.address);
        let gor = EnginePda::GorVault {
            engine_pool: &canonical.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let token = EnginePda::TokenVault {
            engine_pool: &canonical.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let mut pool: EnginePool = decode_account(
            AccountView {
                address: &canonical.address,
                owner: &engine.to_bytes(),
                data: &pool_bytes(),
            },
            &canonical.address,
            &engine.to_bytes(),
        )
        .unwrap();
        pool.bump = canonical.bump;
        pool.gor_vault_bump = gor.bump;
        pool.sovereign = sovereign.to_bytes();
        pool.coordinator_program = coordinator.to_bytes();
        pool.gor_vault = gor.address;
        pool.token_vault = token.address;
        pool.principal_gor_reserve = principal;
        pool.unclaimed_creator_fees = fees;
        let vault = GorVault {
            account_version: 1,
            bump: gor.bump,
            vault_state: VaultState::Active,
            sovereign: sovereign.to_bytes(),
            engine_pool: canonical.address,
            rent_refund_recipient: [4; 32],
            accounted_principal_gor: principal,
            accounted_creator_fees: fees,
        };
        (
            engine,
            coordinator,
            sovereign,
            pool_key,
            Pubkey::new_from_array(gor.address),
            pool,
            vault,
        )
    }

    #[test]
    fn gor_vault_loader_excludes_rent_and_donations_and_rejects_insolvency() {
        let rent = Rent::default();
        let minimum = rent.minimum_balance(GorVault::LEN);
        for (principal, fees, lamports, surplus) in [
            (100, 7, minimum + 107, Some(0)),
            (100, 7, minimum + 116, Some(9)),
            (100, 7, minimum + 106, None),
            (0, 0, minimum - 1, None),
            (0, 0, minimum, Some(0)),
            (u64::MAX, 1, u64::MAX, None),
            (u64::MAX, 0, u64::MAX, None),
            (0, 0, u64::MAX, Some(u64::MAX - minimum)),
        ] {
            let (engine, coordinator, sovereign, pool_key, vault_key, pool, vault) =
                gor_fixture(principal, fees);
            let mut pool_data = encode_account(&pool).unwrap();
            let mut vault_data = encode_account(&vault).unwrap();
            let mut pool_lamports = 1;
            let mut vault_lamports = lamports;
            let pool_account = AccountInfo::new(
                &pool_key,
                false,
                false,
                &mut pool_lamports,
                &mut pool_data,
                &engine,
                false,
                0,
            );
            let vault_account = AccountInfo::new(
                &vault_key,
                false,
                false,
                &mut vault_lamports,
                &mut vault_data,
                &engine,
                false,
                0,
            );
            let result = load_gor_vault_with_rent(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign,
                || Ok(rent.clone()),
            );
            match surplus {
                Some(surplus) => {
                    let loaded = result.unwrap();
                    assert_eq!(loaded.pool, pool);
                    assert_eq!(loaded.vault, vault);
                    assert_eq!(loaded.lamports, lamports);
                    assert_eq!(loaded.rent_exempt_minimum, minimum);
                    assert_eq!(loaded.transferable_lamports, lamports - minimum);
                    assert_eq!(loaded.unsolicited_surplus, surplus);
                }
                None => assert_eq!(
                    result,
                    Err(if principal.checked_add(fees).is_none() {
                        RuntimeError::Math(sovereign_engine_math::MathError::ArithmeticOverflow)
                    } else {
                        RuntimeError::GorVaultInsolvent
                    })
                ),
            }
            assert_eq!(
                &**vault_account.try_borrow_data().unwrap(),
                encode_account(&vault).unwrap()
            );
            assert_eq!(vault_account.try_lamports().unwrap(), lamports);
        }
    }

    #[test]
    fn gor_vault_loader_rejects_stored_links_bumps_and_accounting_drift() {
        let (engine, coordinator, sovereign, pool_key, vault_key, pool, vault) =
            gor_fixture(100, 7);
        let mut pool_data = encode_account(&pool).unwrap();
        let mut pool_lamports = 1;
        let pool_account = AccountInfo::new(
            &pool_key,
            false,
            false,
            &mut pool_lamports,
            &mut pool_data,
            &engine,
            false,
            0,
        );
        for (mutated, error) in [
            (
                GorVault {
                    bump: vault.bump ^ 1,
                    ..vault.clone()
                },
                RuntimeError::Pda(PdaError::NonCanonicalBump),
            ),
            (
                GorVault {
                    sovereign: [9; 32],
                    ..vault.clone()
                },
                RuntimeError::AccountRelationship,
            ),
            (
                GorVault {
                    engine_pool: [9; 32],
                    ..vault.clone()
                },
                RuntimeError::AccountRelationship,
            ),
            (
                GorVault {
                    accounted_principal_gor: 99,
                    ..vault.clone()
                },
                RuntimeError::VaultAccountingMismatch,
            ),
            (
                GorVault {
                    accounted_creator_fees: 8,
                    ..vault.clone()
                },
                RuntimeError::VaultAccountingMismatch,
            ),
        ] {
            let mut vault_data = encode_account(&mutated).unwrap();
            let mut lamports = u64::MAX;
            let vault_account = AccountInfo::new(
                &vault_key,
                false,
                false,
                &mut lamports,
                &mut vault_data,
                &engine,
                false,
                0,
            );
            assert_eq!(
                load_gor_vault_with_rent(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    || panic!("invalid vault must fail before rent retrieval")
                ),
                Err(error)
            );
        }
    }

    #[test]
    fn gor_vault_loader_checks_metadata_before_borrows_and_propagates_runtime_errors() {
        let (engine, coordinator, sovereign, pool_key, vault_key, pool, vault) =
            gor_fixture(100, 7);
        let mut pool_data = encode_account(&pool).unwrap();
        let mut vault_data = encode_account(&vault).unwrap();
        let mut pool_lamports = 1;
        let mut lamports = u64::MAX;
        let wrong = Pubkey::new_from_array([9; 32]);
        let pool_account = AccountInfo::new(
            &pool_key,
            false,
            false,
            &mut pool_lamports,
            &mut pool_data,
            &engine,
            false,
            0,
        );
        let vault_account = AccountInfo::new(
            &vault_key,
            false,
            false,
            &mut lamports,
            &mut vault_data,
            &engine,
            false,
            0,
        );
        let held_data = vault_account.try_borrow_mut_data().unwrap();
        for (key, owner, executable, error) in [
            (
                &wrong,
                &wrong,
                true,
                RuntimeError::Abi(AbiError::AddressMismatch),
            ),
            (
                &vault_key,
                &wrong,
                true,
                RuntimeError::Abi(AbiError::OwnerMismatch),
            ),
            (
                &vault_key,
                &engine,
                true,
                RuntimeError::ExecutableDataAccount,
            ),
            (
                &vault_key,
                &engine,
                false,
                RuntimeError::Program(ProgramError::AccountBorrowFailed),
            ),
        ] {
            let mut mutated = vault_account.clone();
            mutated.key = key;
            mutated.owner = owner;
            mutated.executable = executable;
            assert_eq!(
                load_gor_vault_with_rent(
                    &pool_account,
                    &mutated,
                    &engine,
                    &coordinator,
                    &sovereign,
                    || panic!("preflight must fail before rent retrieval")
                ),
                Err(error)
            );
        }
        drop(held_data);
        let held_lamports = vault_account.try_borrow_mut_lamports().unwrap();
        assert_eq!(
            load_gor_vault_with_rent(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign,
                || panic!("borrow failure must precede rent retrieval")
            ),
            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
        );
        drop(held_lamports);
        assert_eq!(
            load_gor_vault_with_rent(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign,
                || Err(RuntimeError::Program(ProgramError::InvalidArgument))
            ),
            Err(RuntimeError::Program(ProgramError::InvalidArgument))
        );
        assert_eq!(
            load_gor_vault(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign
            ),
            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
        );
    }

    #[test]
    fn gor_vault_loader_uses_current_rent_for_the_exact_vault_length() {
        let (engine, coordinator, sovereign, pool_key, vault_key, pool, vault) =
            gor_fixture(100, 7);
        let mut pool_data = encode_account(&pool).unwrap();
        let mut vault_data = encode_account(&vault).unwrap();
        let mut pool_lamports = 1;
        let rent = Rent {
            lamports_per_byte_year: 1234,
            exemption_threshold: 3.0,
            ..Rent::default()
        };
        let minimum = rent.minimum_balance(GorVault::LEN);
        let mut lamports = minimum + 107;
        let pool_account = AccountInfo::new(
            &pool_key,
            false,
            false,
            &mut pool_lamports,
            &mut pool_data,
            &engine,
            false,
            0,
        );
        let vault_account = AccountInfo::new(
            &vault_key,
            false,
            false,
            &mut lamports,
            &mut vault_data,
            &engine,
            false,
            0,
        );
        let loaded = load_gor_vault_with_rent(
            &pool_account,
            &vault_account,
            &engine,
            &coordinator,
            &sovereign,
            || Ok(rent),
        )
        .unwrap();
        assert_eq!(loaded.rent_exempt_minimum, minimum);
        assert_eq!(loaded.transferable_lamports, 107);
        assert_eq!(loaded.unsolicited_surplus, 0);
    }

    #[test]
    fn runtime_meta_adapter_uses_real_flags_without_borrowing_account_data() {
        let schema = EngineInstruction::SetSwapFee { new_fee_bps: 10 }.account_schema();
        let keys: Vec<_> = (1..=4)
            .map(|value| Pubkey::new_from_array([value; 32]))
            .collect();
        let expected: Vec<_> = keys.iter().copied().map(Pubkey::to_bytes).collect();
        let owner = Pubkey::new_from_array([9; 32]);
        let mut balances = [0; 4];
        let mut buffers = [[0_u8; 1]; 4];
        let accounts: Vec<_> = keys
            .iter()
            .zip(balances.iter_mut())
            .zip(buffers.iter_mut())
            .zip(schema.declared)
            .map(|(((key, balance), bytes), spec)| {
                AccountInfo::new(
                    key,
                    spec.privileges.signer,
                    spec.privileges.writable,
                    balance,
                    bytes,
                    &owner,
                    false,
                    0,
                )
            })
            .collect();
        let _held = accounts[0].try_borrow_mut_data().unwrap();
        assert_eq!(validate_runtime_metas(schema, &accounts, &expected), Ok(()));
        let mut mutated = accounts.clone();
        mutated[0].is_signer = false;
        assert!(matches!(
            validate_runtime_metas(schema, &mutated, &expected),
            Err(RuntimeError::Metas(_))
        ));
        mutated[0].is_signer = true;
        mutated[1].is_writable = false;
        assert!(matches!(
            validate_runtime_metas(schema, &mutated, &expected),
            Err(RuntimeError::Metas(_))
        ));
    }
}
