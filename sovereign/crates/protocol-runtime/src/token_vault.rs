use solana_account_info::AccountInfo;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::accounts::EnginePool;
use sovereign_protocol_abi::pda::{
    associated_token_address, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM,
};
use sovereign_protocol_abi::AbiError;
use spl_token_2022::{
    extension::{
        immutable_owner::ImmutableOwner, transfer_fee::TransferFeeAmount, BaseStateWithExtensions,
        ExtensionType, StateWithExtensions,
    },
    state::{Account, AccountState},
};

use crate::{load_engine_pool, mint::load_mint, transfer_fee::TokenAccountSnapshot, RuntimeError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenVaultBalances {
    pub spendable_tokens: u64,
    pub withheld_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedTokenVault {
    pub pool: EnginePool,
    pub balances: TokenVaultBalances,
    pub unsolicited_surplus: u64,
}

impl LoadedTokenVault {
    pub fn snapshot(&self) -> TokenAccountSnapshot {
        TokenAccountSnapshot {
            address: Pubkey::new_from_array(self.pool.token_vault),
            balances: self.balances,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletTokenAccountKind {
    Associated,
    Trader,
}

pub struct ExpectedWalletTokenAccount {
    pub address: Pubkey,
    pub mint: Pubkey,
    pub authority: Pubkey,
    pub token_program: Pubkey,
    pub kind: WalletTokenAccountKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenAccountRole {
    Vault,
    ImmutableWallet,
    Wallet,
}

pub fn load_wallet_token_snapshot(
    account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    expected: &ExpectedWalletTokenAccount,
) -> Result<TokenAccountSnapshot, RuntimeError> {
    load_wallet_token_snapshot_with(account, expected, || {
        load_mint(mint_account, &expected.mint, &expected.token_program)
    })
}

pub(crate) fn load_mint_and_wallet_token_snapshot(
    account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    expected: &ExpectedWalletTokenAccount,
) -> Result<(crate::mint::ValidatedMint, TokenAccountSnapshot), RuntimeError> {
    let mint = load_mint(mint_account, &expected.mint, &expected.token_program)?;
    let snapshot = load_wallet_token_snapshot_with(account, expected, || {
        let _data = mint_account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?;
        Ok(mint.clone())
    })?;
    Ok((mint, snapshot))
}

fn load_wallet_token_snapshot_with(
    account: &AccountInfo<'_>,
    expected: &ExpectedWalletTokenAccount,
    load: impl FnOnce() -> Result<crate::mint::ValidatedMint, RuntimeError>,
) -> Result<TokenAccountSnapshot, RuntimeError> {
    if expected.token_program != LEGACY_TOKEN_PROGRAM
        && expected.token_program != TOKEN_2022_PROGRAM
    {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    let associated = associated_token_address(
        &expected.authority.to_bytes(),
        &expected.mint.to_bytes(),
        &expected.token_program.to_bytes(),
    )
    .map_err(RuntimeError::Pda)?;
    if account.key != &expected.address
        || (expected.kind == WalletTokenAccountKind::Associated
            && account.key.to_bytes() != associated.address)
    {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if account.owner != &expected.token_program {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    let mint = load()?;
    let role = if account.key.to_bytes() == associated.address {
        TokenAccountRole::ImmutableWallet
    } else {
        TokenAccountRole::Wallet
    };
    let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
    let balances = decode_token_account(
        &data,
        &expected.token_program,
        &expected.mint,
        &expected.authority,
        mint.transfer_fee_config.is_some(),
        role,
    )?;
    Ok(TokenAccountSnapshot {
        address: *account.key,
        balances,
    })
}

pub fn load_token_vault(
    pool_account: &AccountInfo<'_>,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
    mint_account: &AccountInfo<'_>,
) -> Result<LoadedTokenVault, RuntimeError> {
    let pool = load_engine_pool(pool_account, engine_program, coordinator_program, sovereign)?;
    load_token_vault_for_validated_pool(pool_account.key, vault_account, mint_account, &pool)
}

#[inline(never)]
pub(super) fn load_token_vault_for_validated_pool(
    pool_address: &Pubkey,
    vault_account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    pool: &EnginePool,
) -> Result<LoadedTokenVault, RuntimeError> {
    let snapshot = load_authenticated_vault_for_validated_pool(
        pool_address,
        vault_account,
        mint_account,
        pool,
    )?;
    let balances = snapshot.balances;
    let unsolicited_surplus = balances
        .spendable_tokens
        .checked_sub(pool.spendable_token_reserve)
        .ok_or(RuntimeError::TokenVaultInsolvent)?;
    Ok(LoadedTokenVault {
        pool: pool.clone(),
        balances,
        unsolicited_surplus,
    })
}

pub fn load_token_vault_snapshot(
    pool_account: &AccountInfo<'_>,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
    mint_account: &AccountInfo<'_>,
) -> Result<TokenAccountSnapshot, RuntimeError> {
    load_authenticated_vault(
        pool_account,
        vault_account,
        engine_program,
        coordinator_program,
        sovereign,
        mint_account,
    )
    .map(|(_, snapshot)| snapshot)
}

fn load_authenticated_vault(
    pool_account: &AccountInfo<'_>,
    vault_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
    mint_account: &AccountInfo<'_>,
) -> Result<(EnginePool, TokenAccountSnapshot), RuntimeError> {
    let pool = load_engine_pool(pool_account, engine_program, coordinator_program, sovereign)?;
    let snapshot = load_authenticated_vault_for_validated_pool(
        pool_account.key,
        vault_account,
        mint_account,
        &pool,
    )?;
    Ok((pool, snapshot))
}

fn load_authenticated_vault_for_validated_pool(
    pool_address: &Pubkey,
    vault_account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    pool: &EnginePool,
) -> Result<TokenAccountSnapshot, RuntimeError> {
    let token_program = Pubkey::new_from_array(pool.token_program);
    if token_program != LEGACY_TOKEN_PROGRAM && token_program != TOKEN_2022_PROGRAM {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    if vault_account.key.to_bytes() != pool.token_vault {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if vault_account.owner != &token_program {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if vault_account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    let mint = load_mint(
        mint_account,
        &Pubkey::new_from_array(pool.token_mint),
        &token_program,
    )?;
    if mint.base.decimals != pool.token_decimals {
        return Err(RuntimeError::AccountRelationship);
    }
    let data = vault_account
        .try_borrow_data()
        .map_err(RuntimeError::Program)?;
    let balances = decode_vault(
        &data,
        &token_program,
        &Pubkey::new_from_array(pool.token_mint),
        pool_address,
        mint.transfer_fee_config.is_some(),
    )?;
    Ok(TokenAccountSnapshot {
        address: *vault_account.key,
        balances,
    })
}

pub(crate) fn decode_vault(
    data: &[u8],
    token_program: &Pubkey,
    mint: &Pubkey,
    authority: &Pubkey,
    mint_has_transfer_fee: bool,
) -> Result<TokenVaultBalances, RuntimeError> {
    decode_token_account(
        data,
        token_program,
        mint,
        authority,
        mint_has_transfer_fee,
        TokenAccountRole::Vault,
    )
}

#[cfg(feature = "production-lifecycle")]
pub(crate) fn decode_vault_with_inferred_transfer_fee(
    data: &[u8],
    token_program: &Pubkey,
    mint: &Pubkey,
    authority: &Pubkey,
) -> Result<TokenVaultBalances, RuntimeError> {
    let mint_has_transfer_fee = if *token_program == LEGACY_TOKEN_PROGRAM {
        false
    } else if *token_program == TOKEN_2022_PROGRAM {
        StateWithExtensions::<Account>::unpack(data)
            .map_err(RuntimeError::Program)?
            .get_extension_types()
            .map_err(RuntimeError::Program)?
            .contains(&ExtensionType::TransferFeeAmount)
    } else {
        return Err(RuntimeError::UnsupportedTokenProgram);
    };
    decode_vault(data, token_program, mint, authority, mint_has_transfer_fee)
}

fn decode_token_account(
    data: &[u8],
    token_program: &Pubkey,
    mint: &Pubkey,
    authority: &Pubkey,
    mint_has_transfer_fee: bool,
    role: TokenAccountRole,
) -> Result<TokenVaultBalances, RuntimeError> {
    let (base, withheld_tokens) = if *token_program == LEGACY_TOKEN_PROGRAM {
        if mint_has_transfer_fee || data.len() != Account::LEN {
            return Err(RuntimeError::TokenAccountPolicy);
        }
        (Account::unpack(data).map_err(RuntimeError::Program)?, 0)
    } else if *token_program == TOKEN_2022_PROGRAM {
        let mut expected = alloc::vec![];
        if mint_has_transfer_fee {
            expected.push(ExtensionType::TransferFeeAmount);
        }
        let without_immutable_length =
            ExtensionType::try_calculate_account_len::<Account>(&expected)
                .map_err(RuntimeError::Program)?;
        let has_immutable =
            role != TokenAccountRole::Wallet || data.len() != without_immutable_length;
        if has_immutable {
            expected.push(ExtensionType::ImmutableOwner);
        }
        let length = ExtensionType::try_calculate_account_len::<Account>(&expected)
            .map_err(RuntimeError::Program)?;
        if data.len() != length {
            return Err(RuntimeError::TokenAccountPolicy);
        }
        let state = StateWithExtensions::<Account>::unpack(data).map_err(RuntimeError::Program)?;
        let mut extensions = state.get_extension_types().map_err(RuntimeError::Program)?;
        extensions.sort_unstable_by_key(|extension| *extension as u16);
        if extensions != expected {
            return Err(RuntimeError::TokenAccountPolicy);
        }
        if has_immutable {
            state
                .get_extension::<ImmutableOwner>()
                .map_err(RuntimeError::Program)?;
        }
        let withheld = if mint_has_transfer_fee {
            u64::from(
                state
                    .get_extension::<TransferFeeAmount>()
                    .map_err(RuntimeError::Program)?
                    .withheld_amount,
            )
        } else {
            0
        };
        (state.base, withheld)
    } else {
        return Err(RuntimeError::UnsupportedTokenProgram);
    };
    if base.mint != *mint || base.owner != *authority {
        return Err(RuntimeError::AccountRelationship);
    }
    if base.state != AccountState::Initialized
        || (role == TokenAccountRole::Vault
            && (base.delegate.is_some()
                || base.delegated_amount != 0
                || base.close_authority.is_some()))
    {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    Ok(TokenVaultBalances {
        spendable_tokens: base.amount,
        withheld_tokens,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mint::tests::{base_mint, mint_bytes};
    use alloc::vec::Vec;
    use solana_program_error::ProgramError;
    use solana_program_option::COption;
    use sovereign_protocol_abi::{accounts::EngineState, encode_account, pda::EnginePda};
    use spl_token_2022::extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut};
    use spl_token_2022::{extension::transfer_fee::TransferFeeConfig, state::Mint};

    fn base_account() -> Account {
        Account {
            mint: Pubkey::new_from_array([1; 32]),
            owner: Pubkey::new_from_array([2; 32]),
            amount: 100,
            delegate: COption::None,
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 0,
            close_authority: COption::None,
        }
    }

    pub(crate) fn account_bytes(base: Account, token_2022: bool, fee: Option<u64>) -> Vec<u8> {
        account_bytes_with_immutable(base, token_2022, fee, true)
    }

    fn account_bytes_with_immutable(
        base: Account,
        token_2022: bool,
        fee: Option<u64>,
        immutable: bool,
    ) -> Vec<u8> {
        if !token_2022 || (!immutable && fee.is_none()) {
            let mut data = alloc::vec![0; Account::LEN];
            Account::pack(base, &mut data).unwrap();
            return data;
        }
        let mut extensions = alloc::vec![];
        if fee.is_some() {
            extensions.push(ExtensionType::TransferFeeAmount);
        }
        if immutable {
            extensions.push(ExtensionType::ImmutableOwner);
        }
        let mut data = alloc::vec![0; ExtensionType::try_calculate_account_len::<Account>(&extensions).unwrap()];
        let mut state = StateWithExtensionsMut::<Account>::unpack_uninitialized(&mut data).unwrap();
        if immutable {
            state.init_extension::<ImmutableOwner>(true).unwrap();
        }
        if let Some(withheld) = fee {
            state
                .init_extension::<TransferFeeAmount>(true)
                .unwrap()
                .withheld_amount = withheld.into();
        }
        state.base = base;
        state.pack_base();
        state.init_account_type().unwrap();
        data
    }

    #[test]
    fn trader_extension_policy_allows_optional_immutable_owner_without_weakening_vaults() {
        let base = base_account();
        for fee in [None, Some(7)] {
            for immutable in [false, true] {
                let data = account_bytes_with_immutable(base, true, fee, immutable);
                for role in [
                    TokenAccountRole::Vault,
                    TokenAccountRole::ImmutableWallet,
                    TokenAccountRole::Wallet,
                ] {
                    let result = decode_token_account(
                        &data,
                        &TOKEN_2022_PROGRAM,
                        &base.mint,
                        &base.owner,
                        fee.is_some(),
                        role,
                    );
                    assert_eq!(
                        result.is_ok(),
                        immutable || role == TokenAccountRole::Wallet
                    );
                    if let Ok(balances) = result {
                        assert_eq!(
                            balances,
                            TokenVaultBalances {
                                spendable_tokens: 100,
                                withheld_tokens: fee.unwrap_or(0)
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn wallet_authority_binding_does_not_apply_engine_vault_override_rules() {
        let base = base_account();
        let other = Pubkey::new_from_array([4; 32]);
        let delegated = Account {
            delegate: COption::Some(other),
            delegated_amount: 50,
            close_authority: COption::Some(other),
            ..base
        };
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let data = account_bytes(delegated, program == TOKEN_2022_PROGRAM, None);
            for role in [TokenAccountRole::Wallet, TokenAccountRole::ImmutableWallet] {
                assert!(decode_token_account(
                    &data,
                    &program,
                    &base.mint,
                    &base.owner,
                    false,
                    role
                )
                .is_ok());
                assert_eq!(
                    decode_token_account(&data, &program, &base.mint, &other, false, role),
                    Err(RuntimeError::AccountRelationship)
                );
            }
            assert_eq!(
                decode_vault(&data, &program, &base.mint, &base.owner, false),
                Err(RuntimeError::TokenAccountPolicy)
            );
        }
    }

    fn assert_paired_loader_parity(
        account: &AccountInfo<'_>,
        mint_account: &AccountInfo<'_>,
        expected: &ExpectedWalletTokenAccount,
    ) {
        let previous =
            load_mint(mint_account, &expected.mint, &expected.token_program).and_then(|mint| {
                load_wallet_token_snapshot(account, mint_account, expected)
                    .map(|snapshot| (mint, snapshot))
            });
        assert_eq!(
            load_mint_and_wallet_token_snapshot(account, mint_account, expected),
            previous
        );
    }

    #[test]
    fn wallet_snapshots_enforce_ata_identity_and_cannot_bypass_immutable_owner() {
        let base = base_account();
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let associated = associated_token_address(
                &base.owner.to_bytes(),
                &base.mint.to_bytes(),
                &program.to_bytes(),
            )
            .unwrap();
            for fee in [None, Some(7)] {
                if program == LEGACY_TOKEN_PROGRAM && fee.is_some() {
                    continue;
                }
                for is_associated in [false, true] {
                    let key = if is_associated {
                        Pubkey::new_from_array(associated.address)
                    } else {
                        Pubkey::new_from_array([8; 32])
                    };
                    for kind in [
                        WalletTokenAccountKind::Associated,
                        WalletTokenAccountKind::Trader,
                    ] {
                        for immutable in [false, true] {
                            let mut data = account_bytes_with_immutable(
                                base,
                                program == TOKEN_2022_PROGRAM,
                                fee,
                                immutable,
                            );
                            let mut mint_data =
                                mint_bytes(base_mint(), fee.map(|_| TransferFeeConfig::default()));
                            let mut lamports = 1;
                            let mut mint_lamports = 1;
                            let account = AccountInfo::new(
                                &key,
                                false,
                                false,
                                &mut lamports,
                                &mut data,
                                &program,
                                false,
                                0,
                            );
                            let mint_account = AccountInfo::new(
                                &base.mint,
                                false,
                                false,
                                &mut mint_lamports,
                                &mut mint_data,
                                &program,
                                false,
                                0,
                            );
                            let expected = ExpectedWalletTokenAccount {
                                address: key,
                                mint: base.mint,
                                authority: base.owner,
                                token_program: program,
                                kind,
                            };
                            let result =
                                load_wallet_token_snapshot(&account, &mint_account, &expected);
                            assert_paired_loader_parity(&account, &mint_account, &expected);
                            let accepted = (kind == WalletTokenAccountKind::Trader
                                || is_associated)
                                && (program == LEGACY_TOKEN_PROGRAM || !is_associated || immutable);
                            assert_eq!(result.is_ok(), accepted);
                            if accepted {
                                assert_eq!(
                                    result.unwrap(),
                                    TokenAccountSnapshot {
                                        address: key,
                                        balances: TokenVaultBalances {
                                            spendable_tokens: 100,
                                            withheld_tokens: fee.unwrap_or(0)
                                        }
                                    }
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wallet_snapshot_preflight_authenticates_accounts_before_borrowing() {
        let base = base_account();
        let program = TOKEN_2022_PROGRAM;
        let key = Pubkey::new_from_array([8; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        let mut data = account_bytes_with_immutable(base, true, None, false);
        let mut mint_data = mint_bytes(base_mint(), None);
        let mut lamports = 1;
        let mut mint_lamports = 1;
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &program,
            false,
            0,
        );
        let mint_account = AccountInfo::new(
            &base.mint,
            false,
            false,
            &mut mint_lamports,
            &mut mint_data,
            &program,
            false,
            0,
        );
        let expected = ExpectedWalletTokenAccount {
            address: key,
            mint: base.mint,
            authority: base.owner,
            token_program: program,
            kind: WalletTokenAccountKind::Trader,
        };
        let held = account.try_borrow_mut_data().unwrap();
        for (address, owner, executable, error) in [
            (
                &wrong,
                &wrong,
                true,
                RuntimeError::Abi(AbiError::AddressMismatch),
            ),
            (
                &key,
                &wrong,
                true,
                RuntimeError::Abi(AbiError::OwnerMismatch),
            ),
            (&key, &program, true, RuntimeError::ExecutableDataAccount),
            (
                &key,
                &program,
                false,
                RuntimeError::Program(ProgramError::AccountBorrowFailed),
            ),
        ] {
            let mut mutated = account.clone();
            mutated.key = address;
            mutated.owner = owner;
            mutated.executable = executable;
            assert_paired_loader_parity(&mutated, &mint_account, &expected);
            assert_eq!(
                load_wallet_token_snapshot(&mutated, &mint_account, &expected),
                Err(error)
            );
        }
        assert_eq!(
            load_wallet_token_snapshot(
                &account,
                &mint_account,
                &ExpectedWalletTokenAccount {
                    kind: WalletTokenAccountKind::Associated,
                    ..expected
                }
            ),
            Err(RuntimeError::Abi(AbiError::AddressMismatch))
        );
        assert_eq!(
            load_wallet_token_snapshot(
                &account,
                &mint_account,
                &ExpectedWalletTokenAccount {
                    token_program: wrong,
                    ..expected
                }
            ),
            Err(RuntimeError::UnsupportedTokenProgram)
        );
        let mut substituted_mint = mint_account.clone();
        substituted_mint.key = &wrong;
        assert_paired_loader_parity(&account, &substituted_mint, &expected);
        assert_eq!(
            load_wallet_token_snapshot(&account, &substituted_mint, &expected),
            Err(RuntimeError::Abi(AbiError::AddressMismatch))
        );
        drop(held);
        for target in [&account, &mint_account] {
            for index in 0..target.data_len() {
                target.try_borrow_mut_data().unwrap()[index] ^= 1;
                assert_paired_loader_parity(&account, &mint_account, &expected);
                target.try_borrow_mut_data().unwrap()[index] ^= 1;
            }
            let _held = target.try_borrow_mut_data().unwrap();
            assert_paired_loader_parity(&account, &mint_account, &expected);
        }
        assert!(load_wallet_token_snapshot(&account, &mint_account, &expected).is_ok());
        assert_eq!(
            load_wallet_token_snapshot(
                &account,
                &mint_account,
                &ExpectedWalletTokenAccount {
                    authority: wrong,
                    ..expected
                }
            ),
            Err(RuntimeError::AccountRelationship)
        );
    }

    #[test]
    fn freshly_loaded_wallet_snapshots_drive_transfer_plan_validation() {
        let base = base_account();
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let source_key = Pubkey::new_from_array([8; 32]);
            let destination_owner = Pubkey::new_from_array([3; 32]);
            let destination_key = Pubkey::new_from_array(
                associated_token_address(
                    &destination_owner.to_bytes(),
                    &base.mint.to_bytes(),
                    &program.to_bytes(),
                )
                .unwrap()
                .address,
            );
            let destination_base = Account {
                owner: destination_owner,
                amount: 10,
                ..base
            };
            let mut source_data = account_bytes(base, program == TOKEN_2022_PROGRAM, None);
            let mut destination_data =
                account_bytes(destination_base, program == TOKEN_2022_PROGRAM, None);
            let mut mint_data = mint_bytes(base_mint(), None);
            let mut source_lamports = 1;
            let mut destination_lamports = 1;
            let mut mint_lamports = 1;
            let source = AccountInfo::new(
                &source_key,
                false,
                true,
                &mut source_lamports,
                &mut source_data,
                &program,
                false,
                0,
            );
            let destination = AccountInfo::new(
                &destination_key,
                false,
                true,
                &mut destination_lamports,
                &mut destination_data,
                &program,
                false,
                0,
            );
            let mint_account = AccountInfo::new(
                &base.mint,
                false,
                false,
                &mut mint_lamports,
                &mut mint_data,
                &program,
                false,
                0,
            );
            let source_identity = ExpectedWalletTokenAccount {
                address: source_key,
                mint: base.mint,
                authority: base.owner,
                token_program: program,
                kind: WalletTokenAccountKind::Trader,
            };
            let destination_identity = ExpectedWalletTokenAccount {
                address: destination_key,
                mint: base.mint,
                authority: destination_owner,
                token_program: program,
                kind: WalletTokenAccountKind::Associated,
            };
            let source_before =
                load_wallet_token_snapshot(&source, &mint_account, &source_identity).unwrap();
            let destination_before =
                load_wallet_token_snapshot(&destination, &mint_account, &destination_identity)
                    .unwrap();
            let fee = crate::transfer_fee::load_transfer_fee(&mint_account, &base.mint, &program)
                .unwrap();
            let plan = fee
                .plan_transfer(25, source_before, destination_before)
                .unwrap();
            assert_eq!(
                plan.validate_post_transfer(source_before, destination_before),
                Err(RuntimeError::TransferFeeBalanceMismatch)
            );
            Account::pack(
                Account { amount: 75, ..base },
                &mut source.try_borrow_mut_data().unwrap()[..Account::LEN],
            )
            .unwrap();
            Account::pack(
                Account {
                    amount: 35,
                    ..destination_base
                },
                &mut destination.try_borrow_mut_data().unwrap()[..Account::LEN],
            )
            .unwrap();
            let source_after =
                load_wallet_token_snapshot(&source, &mint_account, &source_identity).unwrap();
            let destination_after =
                load_wallet_token_snapshot(&destination, &mint_account, &destination_identity)
                    .unwrap();
            assert_eq!(
                plan.validate_post_transfer(source_after, destination_after),
                Ok(plan.amounts())
            );
            Account::pack(
                Account {
                    owner: base.owner,
                    amount: 35,
                    ..destination_base
                },
                &mut destination.try_borrow_mut_data().unwrap()[..Account::LEN],
            )
            .unwrap();
            assert_eq!(
                load_wallet_token_snapshot(&destination, &mint_account, &destination_identity),
                Err(RuntimeError::AccountRelationship)
            );
        }
    }

    #[test]
    fn token_vault_decodes_both_programs_without_subtracting_withheld_fees() {
        let base = base_account();
        for (program, fee) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(7)),
            (TOKEN_2022_PROGRAM, Some(u64::MAX)),
        ] {
            let data = account_bytes(base, program == TOKEN_2022_PROGRAM, fee);
            assert_eq!(
                decode_vault(&data, &program, &base.mint, &base.owner, fee.is_some()),
                Ok(TokenVaultBalances {
                    spendable_tokens: 100,
                    withheld_tokens: fee.unwrap_or(0)
                })
            );
        }
    }

    #[test]
    fn token_vault_rejects_wrong_identity_authorities_and_unusable_state() {
        let base = base_account();
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for (mutated, error) in [
                (
                    Account {
                        mint: Pubkey::default(),
                        ..base
                    },
                    RuntimeError::AccountRelationship,
                ),
                (
                    Account {
                        owner: Pubkey::default(),
                        ..base
                    },
                    RuntimeError::AccountRelationship,
                ),
                (
                    Account {
                        state: AccountState::Frozen,
                        ..base
                    },
                    RuntimeError::TokenAccountPolicy,
                ),
                (
                    Account {
                        state: AccountState::Uninitialized,
                        ..base
                    },
                    RuntimeError::Program(ProgramError::UninitializedAccount),
                ),
                (
                    Account {
                        delegate: COption::Some(base.owner),
                        ..base
                    },
                    RuntimeError::TokenAccountPolicy,
                ),
                (
                    Account {
                        delegated_amount: 1,
                        ..base
                    },
                    RuntimeError::TokenAccountPolicy,
                ),
                (
                    Account {
                        close_authority: COption::Some(base.owner),
                        ..base
                    },
                    RuntimeError::TokenAccountPolicy,
                ),
            ] {
                let data = account_bytes(mutated, program == TOKEN_2022_PROGRAM, None);
                assert_eq!(
                    decode_vault(&data, &program, &base.mint, &base.owner, false),
                    Err(error)
                );
            }
        }
    }

    #[test]
    fn token_vault_rejects_noncanonical_lengths_and_extension_sets() {
        let base = base_account();
        for (program, fee) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(7)),
        ] {
            let data = account_bytes(base, program == TOKEN_2022_PROGRAM, fee);
            for length in 0..data.len() {
                assert!(decode_vault(
                    &data[..length],
                    &program,
                    &base.mint,
                    &base.owner,
                    fee.is_some()
                )
                .is_err());
            }
            let mut padded = data.clone();
            padded.push(0);
            assert!(
                decode_vault(&padded, &program, &base.mint, &base.owner, fee.is_some()).is_err()
            );
            assert!(decode_vault(&data, &program, &base.mint, &base.owner, fee.is_none()).is_err());
        }
        let data = account_bytes(base, true, Some(7));
        for (offset, replacement) in [
            (165, 0),
            (166, 0),
            (166, 255),
            (166, ExtensionType::MemoTransfer as u8),
            (168, 1),
            (170, ExtensionType::ImmutableOwner as u8),
            (172, 7),
            (172, 9),
        ] {
            let mut mutated = data.clone();
            mutated[offset] = replacement;
            assert!(
                decode_vault(&mutated, &TOKEN_2022_PROGRAM, &base.mint, &base.owner, true).is_err(),
                "offset {offset}"
            );
        }
        assert_eq!(
            decode_vault(&[], &Pubkey::default(), &base.mint, &base.owner, false),
            Err(RuntimeError::UnsupportedTokenProgram)
        );
    }

    #[test]
    fn canonical_token_vault_preflight_precedes_data_borrowing() {
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array([7; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM, Pubkey::default()] {
            let (pool_key, pool) = pool_fixture(&engine, &coordinator, &sovereign, &program);
            let vault_key = Pubkey::new_from_array(pool.token_vault);
            let mint_key = Pubkey::new_from_array(pool.token_mint);
            let mut mint_data = mint_bytes(base_mint(), None);
            let mut mint_lamports = 1;
            let mint_account = AccountInfo::new(
                &mint_key,
                false,
                false,
                &mut mint_lamports,
                &mut mint_data,
                &program,
                false,
                0,
            );
            let mut pool_data = encode_account(&pool).unwrap();
            let mut data = account_bytes(
                Account {
                    owner: pool_key,
                    ..base_account()
                },
                program == TOKEN_2022_PROGRAM,
                None,
            );
            let mut pool_lamports = 1;
            let mut lamports = 1;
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
                &mut data,
                &program,
                false,
                0,
            );
            let held = vault_account.try_borrow_mut_data().unwrap();
            if program == Pubkey::default() {
                assert_eq!(
                    load_token_vault(
                        &pool_account,
                        &vault_account,
                        &engine,
                        &coordinator,
                        &sovereign,
                        &mint_account
                    ),
                    Err(RuntimeError::UnsupportedTokenProgram)
                );
                continue;
            }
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
                    &program,
                    true,
                    RuntimeError::ExecutableDataAccount,
                ),
                (
                    &vault_key,
                    &program,
                    false,
                    RuntimeError::Program(ProgramError::AccountBorrowFailed),
                ),
            ] {
                let mut mutated = vault_account.clone();
                mutated.key = key;
                mutated.owner = owner;
                mutated.executable = executable;
                assert_eq!(
                    load_token_vault(
                        &pool_account,
                        &mutated,
                        &engine,
                        &coordinator,
                        &sovereign,
                        &mint_account
                    ),
                    Err(error)
                );
            }
            let mut wrong_pool = pool_account.clone();
            wrong_pool.key = &wrong;
            assert_eq!(
                load_token_vault(
                    &wrong_pool,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &mint_account
                ),
                Err(RuntimeError::Abi(AbiError::AddressMismatch))
            );
            drop(held);
            assert!(load_token_vault(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign,
                &mint_account
            )
            .is_ok());
        }
    }

    pub(crate) fn pool_fixture(
        engine: &Pubkey,
        coordinator: &Pubkey,
        sovereign: &Pubkey,
        token_program: &Pubkey,
    ) -> (Pubkey, EnginePool) {
        let canonical = EnginePda::EnginePool {
            sovereign: &sovereign.to_bytes(),
        }
        .derive(&engine.to_bytes())
        .unwrap();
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
        let pool = EnginePool {
            account_version: 1,
            bump: canonical.bump,
            gor_vault_bump: gor.bump,
            pool_state: EngineState::Trading,
            token_decimals: 9,
            open_vault_count: 2,
            sovereign: sovereign.to_bytes(),
            coordinator_program: coordinator.to_bytes(),
            creator: [4; 32],
            token_mint: base_account().mint.to_bytes(),
            token_program: token_program.to_bytes(),
            gor_vault: gor.address,
            token_vault: token.address,
            rent_refund_recipient: [4; 32],
            initial_spendable_inventory: 100,
            spendable_token_reserve: 100,
            virtual_gor_offset: 1,
            principal_gor_reserve: 0,
            outstanding_settled_tokens: 0,
            unclaimed_creator_fees: 0,
            cumulative_creator_fees_accrued: 0,
            cumulative_creator_fees_claimed: 0,
            base_price: 1,
            bin_zero_capacity: 1,
            cumulative_gross_buy_token_debits: 0,
            cumulative_net_sell_token_credits: 0,
            core_bins: 5000,
            extension_bins: 1250,
            total_bins: 6250,
            active_bin: 0,
            highest_allocated_page: 0,
            open_bin_array_count: 1,
            creator_swap_fee_bps: 100,
        };
        (Pubkey::new_from_array(canonical.address), pool)
    }

    #[test]
    fn canonical_token_vault_loader_checks_reserves_without_mutating_accounts() {
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array([7; 32]);
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let (pool_key, pool) = pool_fixture(&engine, &coordinator, &sovereign, &program);
            let vault_key = Pubkey::new_from_array(pool.token_vault);
            let fee = (program == TOKEN_2022_PROGRAM).then_some(u64::MAX);
            let mint_key = Pubkey::new_from_array(pool.token_mint);
            let mut mint_data = mint_bytes(base_mint(), fee.map(|_| TransferFeeConfig::default()));
            let mut mint_lamports = 1;
            let mint_account = AccountInfo::new(
                &mint_key,
                false,
                false,
                &mut mint_lamports,
                &mut mint_data,
                &program,
                false,
                0,
            );
            for amount in [99, 100, 107, u64::MAX] {
                let base = Account {
                    owner: pool_key,
                    amount,
                    ..base_account()
                };
                let mut data = account_bytes(base, program == TOKEN_2022_PROGRAM, fee);
                let original = data.clone();
                let mut pool_data = encode_account(&pool).unwrap();
                let mut pool_lamports = 1;
                let mut lamports = 1;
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
                    &mut data,
                    &program,
                    false,
                    0,
                );
                let result = load_token_vault(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &mint_account,
                );
                if amount < 100 {
                    assert_eq!(result, Err(RuntimeError::TokenVaultInsolvent));
                } else {
                    let loaded = result.unwrap();
                    assert_eq!(loaded.pool, pool);
                    assert_eq!(
                        loaded.snapshot(),
                        TokenAccountSnapshot {
                            address: vault_key,
                            balances: loaded.balances
                        }
                    );
                    assert_eq!(loaded.balances.spendable_tokens, amount);
                    assert_eq!(loaded.balances.withheld_tokens, fee.unwrap_or(0));
                    assert_eq!(loaded.unsolicited_surplus, amount - 100);
                }
                assert_eq!(&**vault_account.try_borrow_data().unwrap(), original);
                assert_eq!(vault_account.try_lamports().unwrap(), 1);
                let before = load_token_vault_snapshot(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &mint_account,
                )
                .unwrap();
                assert_eq!(before.address, vault_key);
                assert_eq!(before.balances.spendable_tokens, amount);
                assert_eq!(before.balances.withheld_tokens, fee.unwrap_or(0));
                if amount == 107 {
                    let reduced = Account { amount: 82, ..base };
                    Account::pack(
                        reduced,
                        &mut vault_account.try_borrow_mut_data().unwrap()[..Account::LEN],
                    )
                    .unwrap();
                    let after = load_token_vault_snapshot(
                        &pool_account,
                        &vault_account,
                        &engine,
                        &coordinator,
                        &sovereign,
                        &mint_account,
                    )
                    .unwrap();
                    assert_eq!(before.balances.spendable_tokens, 107);
                    assert_eq!(after.balances.spendable_tokens, 82);
                    assert_eq!(
                        after.balances.withheld_tokens,
                        before.balances.withheld_tokens
                    );
                    assert_eq!(
                        load_token_vault(
                            &pool_account,
                            &vault_account,
                            &engine,
                            &coordinator,
                            &sovereign,
                            &mint_account,
                        ),
                        Err(RuntimeError::TokenVaultInsolvent)
                    );
                    assert_eq!(
                        &**pool_account.try_borrow_data().unwrap(),
                        encode_account(&pool).unwrap()
                    );
                    for invalid in [
                        Account {
                            owner: sovereign,
                            ..reduced
                        },
                        Account {
                            delegate: COption::Some(sovereign),
                            ..reduced
                        },
                        Account {
                            close_authority: COption::Some(sovereign),
                            ..reduced
                        },
                        Account {
                            state: AccountState::Frozen,
                            ..reduced
                        },
                    ] {
                        Account::pack(
                            invalid,
                            &mut vault_account.try_borrow_mut_data().unwrap()[..Account::LEN],
                        )
                        .unwrap();
                        assert!(load_token_vault_snapshot(
                            &pool_account,
                            &vault_account,
                            &engine,
                            &coordinator,
                            &sovereign,
                            &mint_account,
                        )
                        .is_err());
                    }
                    Account::pack(
                        reduced,
                        &mut vault_account.try_borrow_mut_data().unwrap()[..Account::LEN],
                    )
                    .unwrap();
                    let mut settled_pool = pool.clone();
                    settled_pool.spendable_token_reserve = 75;
                    pool_account
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&encode_account(&settled_pool).unwrap());
                    let settled = load_token_vault(
                        &pool_account,
                        &vault_account,
                        &engine,
                        &coordinator,
                        &sovereign,
                        &mint_account,
                    )
                    .unwrap();
                    assert_eq!(settled.snapshot(), after);
                    assert_eq!(settled.unsolicited_surplus, 7);
                }
            }
        }
    }

    #[test]
    fn vault_fee_policy_and_decimals_are_derived_from_the_canonical_mint() {
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array([7; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        let program = TOKEN_2022_PROGRAM;
        let (pool_key, pool) = pool_fixture(&engine, &coordinator, &sovereign, &program);
        let vault_key = Pubkey::new_from_array(pool.token_vault);
        let mint_key = Pubkey::new_from_array(pool.token_mint);
        for (mint_fee, vault_fee, decimals, accepted) in [
            (false, None, 9, true),
            (true, Some(7), 9, true),
            (true, None, 9, false),
            (false, Some(7), 9, false),
            (false, None, 8, false),
        ] {
            let mut pool_data = encode_account(&pool).unwrap();
            let mut data = account_bytes(
                Account {
                    owner: pool_key,
                    ..base_account()
                },
                true,
                vault_fee,
            );
            let mut mint_data = mint_bytes(
                Mint {
                    decimals,
                    ..base_mint()
                },
                mint_fee.then_some(TransferFeeConfig::default()),
            );
            let mut pool_lamports = 1;
            let mut vault_lamports = 1;
            let mut mint_lamports = 1;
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
                &mut data,
                &program,
                false,
                0,
            );
            let mint_account = AccountInfo::new(
                &mint_key,
                false,
                false,
                &mut mint_lamports,
                &mut mint_data,
                &program,
                false,
                0,
            );
            let result = load_token_vault(
                &pool_account,
                &vault_account,
                &engine,
                &coordinator,
                &sovereign,
                &mint_account,
            );
            assert_eq!(result.is_ok(), accepted);
            assert_eq!(
                load_token_vault_snapshot(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &mint_account,
                )
                .is_ok(),
                accepted
            );
            let mut substituted = mint_account.clone();
            substituted.key = &wrong;
            assert_eq!(
                load_token_vault_snapshot(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &substituted,
                ),
                Err(RuntimeError::Abi(AbiError::AddressMismatch))
            );
            assert_eq!(
                load_token_vault(
                    &pool_account,
                    &vault_account,
                    &engine,
                    &coordinator,
                    &sovereign,
                    &substituted
                ),
                Err(RuntimeError::Abi(AbiError::AddressMismatch))
            );
        }
    }
}
