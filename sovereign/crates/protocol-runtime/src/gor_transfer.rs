use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_system_interface::{instruction as system_instruction, program as system_program};
use solana_sysvar::rent::Rent;
use sovereign_engine_math::{
    buy_amounts, buy_pricing_budget, BuyAmounts, MathError, MAX_SWAP_FEE_BPS,
};
use sovereign_protocol_abi::{
    accounts::{EngineState, VaultState},
    AbiError,
};

use crate::{load_gor_vault_with_rent, sysvars, RuntimeError};

pub struct BuyGorAccounts<'borrow, 'info> {
    pub pool: &'borrow AccountInfo<'info>,
    pub vault: &'borrow AccountInfo<'info>,
    pub trader: &'borrow AccountInfo<'info>,
    pub system_program: &'borrow AccountInfo<'info>,
}

pub struct BuyGorRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub trader: Pubkey,
    pub gor_input: u64,
    pub principal_gor_spent: u64,
    pub effective_fee_bps: u16,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Execute the planned token transfer, refund unused GOR, and complete settlement or roll back"]
pub struct FundedBuyGor {
    engine_program: Pubkey,
    pool_key: Pubkey,
    vault_key: Pubkey,
    trader_key: Pubkey,
    pool_data: alloc::vec::Vec<u8>,
    vault_data: alloc::vec::Vec<u8>,
    pool_lamports: u64,
    trader_before: u64,
    vault_before: u64,
    trader_deposited: u64,
    vault_deposited: u64,
    gor_input: u64,
    amounts: BuyAmounts,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Include the verified GOR movements in complete atomic buy settlement or roll back"]
pub struct BuyGorTransfer {
    pub gross_gor_transferred: u64,
    pub amounts: BuyAmounts,
    pub vault_lamports_after: u64,
    pub trader_lamports_after: u64,
}

impl FundedBuyGor {
    pub fn amounts(&self) -> &BuyAmounts {
        &self.amounts
    }

    fn validate_funded_accounts(
        &self,
        accounts: &BuyGorAccounts<'_, '_>,
    ) -> Result<(), RuntimeError> {
        validate_buy_gor_roles(accounts, &self.engine_program, &self.trader_key)?;
        if accounts.pool.key != &self.pool_key
            || accounts.vault.key != &self.vault_key
            || &**accounts
                .pool
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                != self.pool_data.as_slice()
            || &**accounts
                .vault
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                != self.vault_data.as_slice()
            || accounts
                .pool
                .try_lamports()
                .map_err(RuntimeError::Program)?
                != self.pool_lamports
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if accounts
            .trader
            .try_lamports()
            .map_err(RuntimeError::Program)?
            != self.trader_deposited
            || accounts
                .vault
                .try_lamports()
                .map_err(RuntimeError::Program)?
                != self.vault_deposited
        {
            return Err(RuntimeError::BuyRefundMismatch);
        }
        Ok(())
    }

    pub fn refund(
        self,
        executing_program: &Pubkey,
        accounts: &BuyGorAccounts<'_, '_>,
    ) -> Result<BuyGorTransfer, RuntimeError> {
        if executing_program != &self.engine_program {
            return Err(RuntimeError::WrongProgram);
        }
        self.validate_funded_accounts(accounts)?;
        let vault_after = self
            .vault_deposited
            .checked_sub(self.amounts.refunded_gor_input)
            .ok_or(RuntimeError::BuyRefundMismatch)?;
        let trader_after = self
            .trader_deposited
            .checked_add(self.amounts.refunded_gor_input)
            .ok_or(RuntimeError::BuyRefundMismatch)?;
        if vault_after.checked_sub(self.vault_before) != Some(self.amounts.consumed_gor_input)
            || self.trader_before.checked_sub(trader_after) != Some(self.amounts.consumed_gor_input)
        {
            return Err(RuntimeError::BuyRefundMismatch);
        }
        let mut vault_balance = accounts
            .vault
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        let mut trader_balance = accounts
            .trader
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        if **vault_balance != self.vault_deposited || **trader_balance != self.trader_deposited {
            return Err(RuntimeError::BuyRefundMismatch);
        }
        **vault_balance = vault_after;
        **trader_balance = trader_after;
        Ok(BuyGorTransfer {
            gross_gor_transferred: self.gor_input,
            amounts: self.amounts,
            vault_lamports_after: vault_after,
            trader_lamports_after: trader_after,
        })
    }
}

pub(crate) fn validate_buy_gor_roles(
    accounts: &BuyGorAccounts<'_, '_>,
    engine_program: &Pubkey,
    trader: &Pubkey,
) -> Result<(), RuntimeError> {
    if accounts.system_program.key != &system_program::ID || !accounts.system_program.executable {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.trader.key != trader {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    let keys = [
        accounts.pool.key,
        accounts.vault.key,
        accounts.trader.key,
        accounts.system_program.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if accounts.pool.owner != engine_program
        || accounts.vault.owner != engine_program
        || accounts.trader.owner != &system_program::ID
    {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if accounts.pool.executable || accounts.vault.executable || accounts.trader.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    if !accounts.trader.is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    if !accounts.pool.is_writable
        || !accounts.vault.is_writable
        || !accounts.trader.is_writable
        || !accounts
            .trader
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    Ok(())
}

pub fn deposit_buy_gor_checked(
    executing_program: &Pubkey,
    accounts: &BuyGorAccounts<'_, '_>,
    request: &BuyGorRequest,
) -> Result<FundedBuyGor, RuntimeError> {
    deposit_buy_gor_with(
        executing_program,
        accounts,
        request,
        sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

pub(crate) fn deposit_buy_gor_with(
    executing_program: &Pubkey,
    accounts: &BuyGorAccounts<'_, '_>,
    request: &BuyGorRequest,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<FundedBuyGor, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    validate_buy_gor_roles(accounts, &request.engine_program, &request.trader)?;
    let loaded = load_gor_vault_with_rent(
        accounts.pool,
        accounts.vault,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        read_rent,
    )?;
    if loaded.pool.pool_state != EngineState::Trading
        || loaded.vault.vault_state != VaultState::Active
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if [
        loaded.pool.token_vault,
        loaded.pool.token_mint,
        loaded.pool.sovereign,
        loaded.pool.token_program,
        request.engine_program.to_bytes(),
        request.coordinator_program.to_bytes(),
    ]
    .contains(&request.trader.to_bytes())
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if !(10..=MAX_SWAP_FEE_BPS).contains(&request.effective_fee_bps)
        || !request.effective_fee_bps.is_multiple_of(10)
        || request.effective_fee_bps > loaded.pool.creator_swap_fee_bps
    {
        return Err(RuntimeError::Math(MathError::InvalidFee));
    }
    let unused_budget = buy_pricing_budget(request.gor_input, request.effective_fee_bps)
        .map_err(RuntimeError::Math)?
        .checked_sub(request.principal_gor_spent)
        .ok_or(RuntimeError::Math(MathError::InvalidAmount))?;
    let amounts = buy_amounts(request.gor_input, unused_budget, request.effective_fee_bps)
        .map_err(RuntimeError::Math)?;
    let principal_after = loaded
        .pool
        .principal_gor_reserve
        .checked_add(amounts.principal_gor_spent)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let fees_after = loaded
        .pool
        .unclaimed_creator_fees
        .checked_add(amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    principal_after
        .checked_add(fees_after)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    deposit_buy_gor_amounts_with(
        accounts,
        &request.engine_program,
        request.gor_input,
        amounts,
        invoke,
    )
}

pub(crate) fn deposit_buy_gor_amounts_with(
    accounts: &BuyGorAccounts<'_, '_>,
    engine_program: &Pubkey,
    gor_input: u64,
    amounts: BuyAmounts,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<FundedBuyGor, RuntimeError> {
    validate_buy_gor_roles(accounts, engine_program, accounts.trader.key)?;
    if gor_input == 0
        || amounts.principal_gor_spent == 0
        || amounts.engine_fee == 0
        || amounts.principal_gor_spent.checked_add(amounts.engine_fee)
            != Some(amounts.consumed_gor_input)
        || amounts
            .consumed_gor_input
            .checked_add(amounts.refunded_gor_input)
            != Some(gor_input)
    {
        return Err(RuntimeError::Math(MathError::InvalidAmount));
    }
    let vault_before = accounts
        .vault
        .try_lamports()
        .map_err(RuntimeError::Program)?;
    let trader_before = accounts
        .trader
        .try_lamports()
        .map_err(RuntimeError::Program)?;
    let trader_deposited = trader_before
        .checked_sub(gor_input)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let vault_deposited = vault_before
        .checked_add(gor_input)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let funded = FundedBuyGor {
        engine_program: *engine_program,
        pool_key: *accounts.pool.key,
        vault_key: *accounts.vault.key,
        trader_key: *accounts.trader.key,
        pool_data: accounts
            .pool
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .to_vec(),
        vault_data: accounts
            .vault
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .to_vec(),
        pool_lamports: accounts
            .pool
            .try_lamports()
            .map_err(RuntimeError::Program)?,
        trader_before,
        vault_before,
        trader_deposited,
        vault_deposited,
        gor_input,
        amounts,
    };
    let instruction =
        system_instruction::transfer(accounts.trader.key, accounts.vault.key, gor_input);
    invoke(
        &instruction,
        &[
            accounts.trader.clone(),
            accounts.vault.clone(),
            accounts.system_program.clone(),
        ],
    )
    .map_err(RuntimeError::Program)?;
    funded.validate_funded_accounts(accounts)?;
    Ok(funded)
}

pub struct GorPayoutAccounts<'borrow, 'info> {
    pub pool: &'borrow AccountInfo<'info>,
    pub vault: &'borrow AccountInfo<'info>,
    pub recipient: &'borrow AccountInfo<'info>,
}

pub struct GorPayoutRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub recipient: Pubkey,
    pub amount: u64,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Include this payout in complete settlement or propagate an error for rollback"]
pub struct GorPayout {
    pub amount: u64,
    pub vault_lamports_after: u64,
    pub recipient_lamports_after: u64,
}

pub fn pay_gor_principal_checked(
    executing_program: &Pubkey,
    accounts: GorPayoutAccounts<'_, '_>,
    request: &GorPayoutRequest,
) -> Result<GorPayout, RuntimeError> {
    pay_gor_principal_with_rent(executing_program, accounts, request, sysvars::read_rent)
}

fn pay_gor_principal_with_rent(
    executing_program: &Pubkey,
    accounts: GorPayoutAccounts<'_, '_>,
    request: &GorPayoutRequest,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
) -> Result<GorPayout, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.recipient.key != &request.recipient {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    let keys = [
        accounts.pool.key,
        accounts.vault.key,
        accounts.recipient.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if accounts.recipient.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    if !accounts.vault.is_writable || !accounts.recipient.is_writable {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    if request.amount == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let loaded = load_gor_vault_with_rent(
        accounts.pool,
        accounts.vault,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        read_rent,
    )?;
    if loaded.pool.pool_state != EngineState::Trading
        || loaded.vault.vault_state != VaultState::Active
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if [
        loaded.pool.token_vault,
        loaded.pool.token_mint,
        loaded.pool.sovereign,
        request.engine_program.to_bytes(),
        request.coordinator_program.to_bytes(),
    ]
    .contains(&request.recipient.to_bytes())
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if request.amount > loaded.pool.principal_gor_reserve {
        return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
    }
    let vault_after = loaded
        .lamports
        .checked_sub(request.amount)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let recipient_before = accounts
        .recipient
        .try_lamports()
        .map_err(RuntimeError::Program)?;
    let recipient_after = recipient_before
        .checked_add(request.amount)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let mut vault_balance = accounts
        .vault
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    let mut recipient_balance = accounts
        .recipient
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    if **vault_balance != loaded.lamports || **recipient_balance != recipient_before {
        return Err(RuntimeError::AccountRelationship);
    }
    **vault_balance = vault_after;
    **recipient_balance = recipient_after;
    Ok(GorPayout {
        amount: request.amount,
        vault_lamports_after: vault_after,
        recipient_lamports_after: recipient_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::gor_fixture;
    use sovereign_protocol_abi::{accounts::GorVault, encode_account, AccountLayout};

    fn with_accounts(test: impl FnOnce(GorPayoutAccounts<'_, '_>, GorPayoutRequest, Rent)) {
        let (engine, coordinator, sovereign, pool_key, vault_key, mut pool, vault) =
            gor_fixture(1_000, 100);
        pool.pool_state = EngineState::Trading;
        let recipient_key = Pubkey::new_from_array([9; 32]);
        let owner = Pubkey::default();
        let rent = Rent::default();
        let mut pool_data = encode_account(&pool).unwrap();
        let mut vault_data = encode_account(&vault).unwrap();
        let mut recipient_data = [];
        let mut pool_lamports = 1;
        let mut vault_lamports = rent.minimum_balance(GorVault::LEN) + 1_107;
        let mut recipient_lamports = 10;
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
        let vault_account = AccountInfo::new(
            &vault_key,
            false,
            true,
            &mut vault_lamports,
            &mut vault_data,
            &engine,
            false,
            0,
        );
        let recipient = AccountInfo::new(
            &recipient_key,
            false,
            true,
            &mut recipient_lamports,
            &mut recipient_data,
            &owner,
            false,
            0,
        );
        test(
            GorPayoutAccounts {
                pool: &pool_account,
                vault: &vault_account,
                recipient: &recipient,
            },
            GorPayoutRequest {
                engine_program: engine,
                coordinator_program: coordinator,
                sovereign,
                recipient: recipient_key,
                amount: 250,
            },
            rent,
        );
    }

    #[test]
    fn buy_gor_deposits_full_input_then_refunds_exact_unused_amount() {
        with_buy_accounts(|accounts, request, rent| {
            let vault_before = accounts.vault.lamports();
            let pool_data = accounts.pool.try_borrow_data().unwrap().to_vec();
            let vault_data = accounts.vault.try_borrow_data().unwrap().to_vec();
            let funded = deposit_buy_gor_with(
                &request.engine_program,
                accounts,
                &request,
                || Ok(rent.clone()),
                |instruction, infos| {
                    assert_eq!(instruction.program_id, system_program::ID);
                    assert_eq!(instruction.data, [2, 0, 0, 0, 232, 3, 0, 0, 0, 0, 0, 0]);
                    assert_eq!(instruction.accounts.len(), 2);
                    assert!(instruction.accounts[0].is_signer);
                    assert!(instruction.accounts[0].is_writable);
                    assert!(!instruction.accounts[1].is_signer);
                    assert!(instruction.accounts[1].is_writable);
                    assert_eq!(instruction.accounts[0].pubkey, *accounts.trader.key);
                    assert_eq!(instruction.accounts[1].pubkey, *accounts.vault.key);
                    assert_eq!(infos.len(), 3);
                    **infos[0].try_borrow_mut_lamports()? -= 1_000;
                    **infos[1].try_borrow_mut_lamports()? += 1_000;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                funded.amounts(),
                &BuyAmounts {
                    principal_gor_spent: 251,
                    engine_fee: 2,
                    consumed_gor_input: 253,
                    refunded_gor_input: 747,
                }
            );
            assert_eq!(accounts.trader.lamports(), 1_000);
            assert_eq!(accounts.vault.lamports(), vault_before + 1_000);
            let result = funded.refund(&request.engine_program, accounts).unwrap();
            assert_eq!(result.gross_gor_transferred, 1_000);
            assert_eq!(result.trader_lamports_after, 1_747);
            assert_eq!(result.vault_lamports_after, vault_before + 253);
            assert_eq!(accounts.trader.lamports(), result.trader_lamports_after);
            assert_eq!(accounts.vault.lamports(), result.vault_lamports_after);
            assert_eq!(
                accounts.vault.lamports() - rent.minimum_balance(GorVault::LEN) - 1_000 - 100 - 253,
                7
            );
            assert_eq!(&**accounts.pool.try_borrow_data().unwrap(), pool_data);
            assert_eq!(&**accounts.vault.try_borrow_data().unwrap(), vault_data);
        });
    }

    fn with_buy_accounts(test: impl FnOnce(&BuyGorAccounts<'_, '_>, BuyGorRequest, Rent)) {
        let (engine, coordinator, sovereign, pool_key, vault_key, mut pool, vault) =
            gor_fixture(1_000, 100);
        pool.pool_state = EngineState::Trading;
        pool.creator_swap_fee_bps = 100;
        let trader_key = Pubkey::new_from_array([9; 32]);
        let system_key = system_program::ID;
        let rent = Rent::default();
        let keys = [pool_key, vault_key, trader_key, system_key];
        let mut buffers = [
            encode_account(&pool).unwrap(),
            encode_account(&vault).unwrap(),
            alloc::vec![],
            alloc::vec![],
        ];
        let mut balances = [1, rent.minimum_balance(GorVault::LEN) + 1_107, 2_000, 1];
        let infos: alloc::vec::Vec<_> = keys
            .iter()
            .zip(buffers.iter_mut())
            .zip(balances.iter_mut())
            .enumerate()
            .map(|(index, ((key, data), balance))| {
                AccountInfo::new(
                    key,
                    index == 2,
                    index != 3,
                    balance,
                    data,
                    if index < 2 { &engine } else { &system_key },
                    index == 3,
                    0,
                )
            })
            .collect();
        test(
            &BuyGorAccounts {
                pool: &infos[0],
                vault: &infos[1],
                trader: &infos[2],
                system_program: &infos[3],
            },
            BuyGorRequest {
                engine_program: engine,
                coordinator_program: coordinator,
                sovereign,
                trader: trader_key,
                gor_input: 1_000,
                principal_gor_spent: 251,
                effective_fee_bps: 100,
            },
            rent,
        );
    }

    #[test]
    fn buy_gor_preflight_rejects_invalid_sources_and_full_input_overflow() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "trader",
            "unsigned",
            "owner",
            "data",
            "executable",
            "readonly_trader",
            "readonly_vault",
            "readonly_pool",
            "system_key",
            "system_executable",
            "alias",
            "vault_owner",
            "only_consumed_funds",
            "deposit_overflow",
            "zero",
            "fee_dust",
            "fee_zero",
            "fee_step",
            "fee_cap",
            "budget",
            "insolvent",
            "paused",
            "drained",
            "mint_alias",
            "rent",
        ] {
            with_buy_accounts(|accounts, mut request, rent| {
                let mut pool = accounts.pool.clone();
                let mut vault = accounts.vault.clone();
                let mut trader = accounts.trader.clone();
                let mut system = accounts.system_program.clone();
                let mut executing = request.engine_program;
                match case {
                    "caller" => executing = request.coordinator_program,
                    "trader" => request.trader = WRONG,
                    "unsigned" => trader.is_signer = false,
                    "owner" => trader.owner = &WRONG,
                    "data" => trader.data = pool.data.clone(),
                    "executable" => trader.executable = true,
                    "readonly_trader" => trader.is_writable = false,
                    "readonly_vault" => vault.is_writable = false,
                    "readonly_pool" => pool.is_writable = false,
                    "system_key" => system.key = &WRONG,
                    "system_executable" => system.executable = false,
                    "alias" => {
                        trader = vault.clone();
                        request.trader = *vault.key;
                    }
                    "vault_owner" => vault.owner = &WRONG,
                    "only_consumed_funds" => **trader.try_borrow_mut_lamports().unwrap() = 253,
                    "deposit_overflow" => {
                        **vault.try_borrow_mut_lamports().unwrap() = u64::MAX - 500
                    }
                    "zero" => {
                        request.gor_input = 0;
                        request.principal_gor_spent = 0;
                    }
                    "fee_dust" => request.principal_gor_spent = 1,
                    "fee_zero" => request.effective_fee_bps = 0,
                    "fee_step" => request.effective_fee_bps = 15,
                    "fee_cap" => request.effective_fee_bps = 110,
                    "budget" => request.principal_gor_spent = 991,
                    "insolvent" => {
                        **vault.try_borrow_mut_lamports().unwrap() =
                            rent.minimum_balance(GorVault::LEN) + 1_099
                    }
                    "paused" | "mint_alias" => {
                        let mut state = crate::load_engine_pool(
                            &pool,
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign,
                        )
                        .unwrap();
                        if case == "paused" {
                            state.pool_state = EngineState::Paused;
                        } else {
                            state.token_mint = request.trader.to_bytes();
                        }
                        pool.try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                    }
                    "drained" => {
                        let mut state: GorVault = crate::decode_runtime_account(
                            &vault,
                            vault.key,
                            &request.engine_program,
                        )
                        .unwrap();
                        state.vault_state = VaultState::Drained;
                        vault
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                    }
                    _ => {}
                }
                let source_before = trader.lamports();
                let vault_before = vault.lamports();
                let result = deposit_buy_gor_with(
                    &executing,
                    &BuyGorAccounts {
                        pool: &pool,
                        vault: &vault,
                        trader: &trader,
                        system_program: &system,
                    },
                    &request,
                    || {
                        if case == "rent" {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(rent)
                        }
                    },
                    |_, _| panic!("invalid funding must not invoke: {case}"),
                );
                assert!(result.is_err(), "{case}");
                if case == "only_consumed_funds" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                    );
                }
                if case == "deposit_overflow" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::ArithmeticOverflow))
                    );
                }
                assert_eq!(trader.lamports(), source_before, "{case}");
                assert_eq!(vault.lamports(), vault_before, "{case}");
            });
        }
    }

    fn move_buy_gor(infos: &[AccountInfo<'_>], amount: u64) -> Result<(), ProgramError> {
        let mut source = infos[0].try_borrow_mut_lamports()?;
        let mut destination = infos[1].try_borrow_mut_lamports()?;
        let source_after = source
            .checked_sub(amount)
            .ok_or(ProgramError::InsufficientFunds)?;
        let destination_after = destination
            .checked_add(amount)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        **source = source_after;
        **destination = destination_after;
        Ok(())
    }

    #[test]
    fn buy_gor_deposit_rejects_noop_partial_or_corrupt_cpi_results() {
        for case in [
            "error",
            "noop",
            "consumed_only",
            "debit",
            "credit",
            "vault_data",
            "pool_data",
            "pool_balance",
        ] {
            with_buy_accounts(|accounts, request, rent| {
                let result = deposit_buy_gor_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    || Ok(rent),
                    |_, infos| {
                        if case == "error" {
                            return Err(ProgramError::Custom(6_704));
                        }
                        if case == "noop" {
                            return Ok(());
                        }
                        move_buy_gor(infos, if case == "consumed_only" { 253 } else { 1_000 })?;
                        match case {
                            "debit" => **infos[0].try_borrow_mut_lamports()? += 1,
                            "credit" => **infos[1].try_borrow_mut_lamports()? -= 1,
                            "vault_data" => infos[1].try_borrow_mut_data()?[0] ^= 1,
                            "pool_data" => accounts.pool.try_borrow_mut_data()?[0] ^= 1,
                            "pool_balance" => **accounts.pool.try_borrow_mut_lamports()? += 1,
                            _ => {}
                        }
                        Ok(())
                    },
                );
                let expected = match case {
                    "error" => RuntimeError::Program(ProgramError::Custom(6_704)),
                    "vault_data" | "pool_data" | "pool_balance" => {
                        RuntimeError::AccountRelationship
                    }
                    _ => RuntimeError::BuyRefundMismatch,
                };
                assert_eq!(result, Err(expected), "{case}");
            });
        }
    }

    #[test]
    fn buy_gor_refund_rejects_changed_state_and_acquires_both_borrows_before_writes() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "trader_key",
            "trader_owner",
            "unsigned",
            "vault_data",
            "pool_data",
            "source_balance",
            "vault_balance",
            "trader_borrow",
            "vault_borrow",
        ] {
            with_buy_accounts(|accounts, request, rent| {
                let funded = deposit_buy_gor_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    || Ok(rent),
                    |_, infos| move_buy_gor(infos, 1_000),
                )
                .unwrap();
                let mut trader = accounts.trader.clone();
                let mut executing = request.engine_program;
                match case {
                    "caller" => executing = request.coordinator_program,
                    "trader_key" => trader.key = &WRONG,
                    "trader_owner" => trader.owner = &WRONG,
                    "unsigned" => trader.is_signer = false,
                    "vault_data" => accounts.vault.try_borrow_mut_data().unwrap()[0] ^= 1,
                    "pool_data" => accounts.pool.try_borrow_mut_data().unwrap()[0] ^= 1,
                    "source_balance" => **trader.try_borrow_mut_lamports().unwrap() += 1,
                    "vault_balance" => **accounts.vault.try_borrow_mut_lamports().unwrap() += 1,
                    _ => {}
                }
                let source_before = trader.lamports();
                let vault_before = accounts.vault.lamports();
                let held_source =
                    (case == "trader_borrow").then(|| trader.try_borrow_lamports().unwrap());
                let held_vault =
                    (case == "vault_borrow").then(|| accounts.vault.try_borrow_lamports().unwrap());
                let result = funded.refund(
                    &executing,
                    &BuyGorAccounts {
                        pool: accounts.pool,
                        vault: accounts.vault,
                        trader: &trader,
                        system_program: accounts.system_program,
                    },
                );
                assert!(result.is_err(), "{case}");
                if case.ends_with("borrow") {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                }
                drop(held_source);
                drop(held_vault);
                assert_eq!(trader.lamports(), source_before, "{case}");
                assert_eq!(accounts.vault.lamports(), vault_before, "{case}");
            });
        }
    }

    #[test]
    fn buy_gor_zero_refund_still_checks_full_deposit() {
        with_buy_accounts(|accounts, mut request, rent| {
            request.gor_input = 1_010;
            request.principal_gor_spent = 1_000;
            let funded = deposit_buy_gor_with(
                &request.engine_program,
                accounts,
                &request,
                || Ok(rent),
                |_, infos| move_buy_gor(infos, 1_010),
            )
            .unwrap();
            assert_eq!(funded.amounts().refunded_gor_input, 0);
            let before = (accounts.trader.lamports(), accounts.vault.lamports());
            let result = funded.refund(&request.engine_program, accounts).unwrap();
            assert_eq!(result.gross_gor_transferred, 1_010);
            assert_eq!(result.amounts.consumed_gor_input, 1_010);
            assert_eq!(result.amounts.engine_fee, 10);
            assert_eq!(
                (result.trader_lamports_after, result.vault_lamports_after),
                before
            );
        });
    }

    #[test]
    fn payout_preflight_errors_never_change_balances() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "recipient",
            "alias",
            "owner",
            "readonly_vault",
            "readonly_recipient",
            "executable",
            "zero",
            "principal",
            "overflow",
            "insolvent",
            "drained",
            "paused",
            "mint_alias",
        ] {
            with_accounts(|accounts, mut request, rent| {
                let mut vault = accounts.vault.clone();
                let mut recipient = accounts.recipient.clone();
                let mut executing = request.engine_program;
                let expected = match case {
                    "caller" => {
                        executing = request.coordinator_program;
                        RuntimeError::WrongProgram
                    }
                    "recipient" => {
                        request.recipient = WRONG;
                        RuntimeError::Abi(AbiError::AddressMismatch)
                    }
                    "alias" => {
                        recipient = vault.clone();
                        request.recipient = *vault.key;
                        RuntimeError::AccountRelationship
                    }
                    "owner" => {
                        vault.owner = &WRONG;
                        RuntimeError::Abi(AbiError::OwnerMismatch)
                    }
                    "readonly_vault" => {
                        vault.is_writable = false;
                        RuntimeError::Program(ProgramError::InvalidAccountData)
                    }
                    "readonly_recipient" => {
                        recipient.is_writable = false;
                        RuntimeError::Program(ProgramError::InvalidAccountData)
                    }
                    "executable" => {
                        recipient.executable = true;
                        RuntimeError::ExecutableDataAccount
                    }
                    "zero" => {
                        request.amount = 0;
                        RuntimeError::Program(ProgramError::InvalidArgument)
                    }
                    "principal" => {
                        request.amount = 1_001;
                        RuntimeError::Program(ProgramError::InsufficientFunds)
                    }
                    "overflow" => {
                        **recipient.try_borrow_mut_lamports().unwrap() = u64::MAX - 249;
                        RuntimeError::Program(ProgramError::ArithmeticOverflow)
                    }
                    "insolvent" => {
                        **vault.try_borrow_mut_lamports().unwrap() =
                            rent.minimum_balance(GorVault::LEN) + 1_099;
                        RuntimeError::GorVaultInsolvent
                    }
                    "drained" => {
                        let mut state: GorVault = crate::decode_runtime_account(
                            &vault,
                            vault.key,
                            &request.engine_program,
                        )
                        .unwrap();
                        state.vault_state = VaultState::Drained;
                        vault
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                        RuntimeError::AccountRelationship
                    }
                    "paused" => {
                        let mut state = crate::load_engine_pool(
                            accounts.pool,
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign,
                        )
                        .unwrap();
                        state.pool_state = EngineState::Paused;
                        accounts
                            .pool
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                        RuntimeError::AccountRelationship
                    }
                    "mint_alias" => {
                        let mut state = crate::load_engine_pool(
                            accounts.pool,
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign,
                        )
                        .unwrap();
                        state.token_mint = request.recipient.to_bytes();
                        accounts
                            .pool
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                        RuntimeError::AccountRelationship
                    }
                    _ => unreachable!(),
                };
                let vault_before = vault.try_lamports().unwrap();
                let recipient_before = recipient.try_lamports().unwrap();
                let result = pay_gor_principal_with_rent(
                    &executing,
                    GorPayoutAccounts {
                        pool: accounts.pool,
                        vault: &vault,
                        recipient: &recipient,
                    },
                    &request,
                    || Ok(rent),
                );
                assert_eq!(result, Err(expected), "{case}");
                assert_eq!(vault.try_lamports().unwrap(), vault_before, "{case}");
                assert_eq!(
                    recipient.try_lamports().unwrap(),
                    recipient_before,
                    "{case}"
                );
            });
        }
    }

    #[test]
    fn payout_acquires_both_balances_before_writing_either() {
        for hold_vault in [true, false] {
            with_accounts(|accounts, request, rent| {
                let vault = accounts.vault.clone();
                let recipient = accounts.recipient.clone();
                let before_vault = vault.try_lamports().unwrap();
                let before_recipient = recipient.try_lamports().unwrap();
                let held = if hold_vault {
                    vault.try_borrow_lamports().unwrap()
                } else {
                    recipient.try_borrow_lamports().unwrap()
                };
                let result = pay_gor_principal_with_rent(
                    &request.engine_program,
                    accounts,
                    &request,
                    || Ok(rent),
                );
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
                assert_eq!(vault.try_lamports().unwrap(), before_vault);
                assert_eq!(recipient.try_lamports().unwrap(), before_recipient);
            });
        }
    }

    #[test]
    fn payout_requires_runtime_rent_and_accepts_exact_recipient_limit() {
        with_accounts(|accounts, request, _| {
            let vault = accounts.vault.clone();
            let recipient = accounts.recipient.clone();
            let before_vault = vault.try_lamports().unwrap();
            assert_eq!(
                pay_gor_principal_checked(&request.engine_program, accounts, &request),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            assert_eq!(vault.try_lamports().unwrap(), before_vault);
            assert_eq!(recipient.try_lamports().unwrap(), 10);
        });
        with_accounts(|accounts, request, _| {
            let vault = accounts.vault.clone();
            let recipient = accounts.recipient.clone();
            let before_vault = vault.try_lamports().unwrap();
            assert_eq!(
                pay_gor_principal_with_rent(&request.engine_program, accounts, &request, || Err(
                    RuntimeError::Program(ProgramError::InvalidArgument)
                )),
                Err(RuntimeError::Program(ProgramError::InvalidArgument))
            );
            assert_eq!(vault.try_lamports().unwrap(), before_vault);
            assert_eq!(recipient.try_lamports().unwrap(), 10);
        });
        with_accounts(|accounts, request, rent| {
            **accounts.recipient.try_borrow_mut_lamports().unwrap() = u64::MAX - request.amount;
            let recipient = accounts.recipient.clone();
            let payout =
                pay_gor_principal_with_rent(&request.engine_program, accounts, &request, || {
                    Ok(rent)
                })
                .unwrap();
            assert_eq!(payout.recipient_lamports_after, u64::MAX);
            assert_eq!(recipient.try_lamports().unwrap(), u64::MAX);
        });
        with_accounts(|accounts, request, mut rent| {
            let vault = accounts.vault.clone();
            let before = vault.try_lamports().unwrap();
            rent.lamports_per_byte_year *= 2;
            assert_eq!(
                pay_gor_principal_with_rent(&request.engine_program, accounts, &request, || Ok(
                    rent
                )),
                Err(RuntimeError::GorVaultInsolvent)
            );
            assert_eq!(vault.try_lamports().unwrap(), before);
        });
    }

    #[test]
    fn principal_payout_preserves_rent_fees_surplus_and_account_data() {
        for amount in [1, 250, 1_000] {
            with_accounts(|accounts, mut request, rent| {
                request.amount = amount;
                let vault = accounts.vault.clone();
                let recipient = accounts.recipient.clone();
                let pool = accounts.pool.clone();
                let pool_before = pool.try_borrow_data().unwrap().to_vec();
                let vault_before = vault.try_borrow_data().unwrap().to_vec();
                let floor = rent.minimum_balance(GorVault::LEN);
                let result = pay_gor_principal_with_rent(
                    &request.engine_program,
                    accounts,
                    &request,
                    || Ok(rent),
                )
                .unwrap();
                assert_eq!(result.amount, amount);
                assert_eq!(vault.try_lamports().unwrap(), floor + 1_107 - amount);
                assert_eq!(recipient.try_lamports().unwrap(), 10 + amount);
                assert_eq!(result.vault_lamports_after, vault.try_lamports().unwrap());
                assert_eq!(
                    result.recipient_lamports_after,
                    recipient.try_lamports().unwrap()
                );
                assert_eq!(&**pool.try_borrow_data().unwrap(), pool_before);
                assert_eq!(&**vault.try_borrow_data().unwrap(), vault_before);
                assert_eq!(
                    vault.try_lamports().unwrap() - floor - (1_000 - amount),
                    107
                );
            });
        }
    }
}
