use alloc::vec::Vec;
use core::cell::Cell;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use sovereign_engine_math::{price, BuyPlan};
use sovereign_protocol_abi::{
    accounts::{EnginePool, VaultState},
    encode_account,
};

use crate::{
    gor_transfer::{deposit_buy_gor_with, BuyGorAccounts, BuyGorRequest},
    load_gor_vault_with_rent, sysvars,
    token_transfer::{
        prepare_outbound_token_settlement, transfer_planned_buy_preflight_with, PlannedBuyRequest,
        VaultTransferAccounts,
    },
    transfer_fee::{validate_transfer_fee_quote, TokenTransferAmounts},
    RuntimeError,
};

pub struct BuySettlementAccounts<'borrow, 'info> {
    pub outbound: VaultTransferAccounts<'borrow, 'info>,
    pub gor_vault: &'borrow AccountInfo<'info>,
    pub trader: &'borrow AccountInfo<'info>,
    pub system_program: &'borrow AccountInfo<'info>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SettledBuy {
    pub plan: BuyPlan,
    pub tokens: TokenTransferAmounts,
    pub gross_gor_transferred: u64,
    pub gor_vault_lamports: u64,
    pub trader_lamports: u64,
    pub pre_fee_price: u64,
    pub effective_price: u64,
}

struct AccountWrite {
    before: Vec<u8>,
    after: Vec<u8>,
}

struct PreparedBuy {
    pool: AccountWrite,
    gor_vault: AccountWrite,
    pages: Vec<Option<Vec<u8>>>,
    token_pool: EnginePool,
    gor_after: u64,
    trader_after: u64,
    pre_fee_price: u64,
    effective_price: u64,
}

struct BuyCommitContext<'borrow, 'info> {
    gor_accounts: BuyGorAccounts<'borrow, 'info>,
    mint_account: &'borrow AccountInfo<'info>,
    token_vault_account: &'borrow AccountInfo<'info>,
    rent: Rent,
}

pub fn settle_engine_buy(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SettledBuy, RuntimeError> {
    let (settled, returned) = settle_engine_buy_with(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
        sysvars::read_rent,
        solana_cpi::invoke_signed,
    )?;
    solana_cpi::set_return_data(&returned);
    Ok(settled)
}

fn settle_engine_buy_with(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<(SettledBuy, Vec<u8>), RuntimeError> {
    let request = prepare_engine_buy(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
    )?;
    let before = crate::load_engine_pool(
        &accounts[1],
        expected_engine,
        expected_coordinator,
        &request.sovereign,
    )?;
    let rent = read_rent()?;
    let settled = settle_buy_with(
        executing_program,
        BuySettlementAccounts {
            outbound: VaultTransferAccounts {
                pool: &accounts[1],
                source: &accounts[5],
                mint: &accounts[3],
                destination: &accounts[6],
                token_program: &accounts[7],
            },
            gor_vault: &accounts[4],
            trader: &accounts[2],
            system_program: &accounts[8],
        },
        &accounts[9..],
        &request,
        || Ok(rent.clone()),
        invoke,
    )
    .map_err(|error| match error {
        RuntimeError::Math(sovereign_engine_math::MathError::BuyNoFill) => {
            RuntimeError::Engine(sovereign_protocol_abi::errors::EngineError::BuyNoFill)
        }
        other => other,
    })?;
    let gor = load_gor_vault_with_rent(
        &accounts[1],
        &accounts[4],
        expected_engine,
        expected_coordinator,
        &request.sovereign,
        || Ok(rent),
    )?;
    let tokens = crate::token_vault::load_token_vault_for_validated_pool(
        accounts[1].key,
        &accounts[5],
        &accounts[3],
        &gor.pool,
    )?;
    let returned = encode_buy_return(&request, &settled, before.active_bin, &gor, &tokens)?;
    Ok((settled, returned))
}

#[inline(never)]
fn prepare_engine_buy(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PlannedBuyRequest, RuntimeError> {
    use sovereign_protocol_abi::{accounts::Lifecycle, instructions::EngineInstruction};
    let instruction = crate::decode_engine_instruction(executing_program, expected_engine, data)?;
    let EngineInstruction::Buy {
        gor_input,
        min_tokens_out,
        effective_fee_bps,
        transfer_fee_quote,
    } = instruction
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    if accounts.len() < 9 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let sovereign = crate::load_engine_authority(
        &accounts[0],
        &accounts[1],
        expected_engine,
        expected_coordinator,
    )?;
    if sovereign.lifecycle != Lifecycle::Open {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut expected = alloc::vec![
        accounts[0].key.to_bytes(),
        sovereign.engine_pool,
        accounts[2].key.to_bytes(),
        sovereign.token_mint,
        sovereign.engine_gor_vault,
        sovereign.engine_token_vault,
        accounts[6].key.to_bytes(),
        sovereign.token_program,
        [0; 32],
    ];
    expected.extend(accounts[9..].iter().map(|page| page.key.to_bytes()));
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)?;
    if gor_input == 0 {
        return Err(RuntimeError::Engine(
            sovereign_protocol_abi::errors::EngineError::BuyZeroInput,
        ));
    }
    Ok(PlannedBuyRequest {
        engine_program: *expected_engine,
        coordinator_program: *expected_coordinator,
        sovereign: *accounts[0].key,
        destination: crate::token_vault::ExpectedWalletTokenAccount {
            address: *accounts[6].key,
            mint: Pubkey::new_from_array(sovereign.token_mint),
            authority: *accounts[2].key,
            token_program: Pubkey::new_from_array(sovereign.token_program),
            kind: crate::token_vault::WalletTokenAccountKind::Trader,
        },
        gor_input,
        minimum_token_output: min_tokens_out,
        effective_fee_bps,
        maximum_swap_fee_bps: effective_fee_bps,
        quote: transfer_fee_quote,
    })
}

#[inline(never)]
fn encode_buy_return(
    request: &PlannedBuyRequest,
    settled: &SettledBuy,
    start_bin: u32,
    gor: &crate::LoadedGorVault,
    tokens: &crate::token_vault::LoadedTokenVault,
) -> Result<Vec<u8>, RuntimeError> {
    use sovereign_protocol_abi::return_data::{
        encode_engine_return, reconcile_live_snapshot, Buy, EngineStateSnapshot,
        ObservedVaultBalances,
    };
    let pool = &gor.pool;
    if tokens.pool != *pool || gor.lamports != settled.gor_vault_lamports {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    let snapshot = EngineStateSnapshot {
        principal_gor_reserve: pool.principal_gor_reserve,
        spendable_token_reserve: pool.spendable_token_reserve,
        unclaimed_creator_fees: pool.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: pool.outstanding_settled_tokens,
        actual_gor_vault_balance: gor.transferable_lamports,
        actual_spendable_token_vault_balance: tokens.balances.spendable_tokens,
        token_vault_withheld_amount: tokens.balances.withheld_tokens,
        active_bin: pool.active_bin,
        active_page: pool.active_bin / 128,
        open_bin_array_count: pool.open_bin_array_count,
        open_vault_count: pool.open_vault_count,
        pool_state: pool.pool_state,
    };
    reconcile_live_snapshot(
        &snapshot,
        pool,
        &gor.vault,
        ObservedVaultBalances {
            gor_lamports: gor.lamports,
            gor_rent_exempt_minimum: gor.rent_exempt_minimum,
            spendable_tokens: tokens.balances.spendable_tokens,
            withheld_tokens: tokens.balances.withheld_tokens,
        },
    )
    .map_err(RuntimeError::Return)?;
    let payload = Buy {
        requested_gor: request.gor_input,
        gross_gor_transferred: settled.gross_gor_transferred,
        principal_spent: settled.plan.amounts.principal_gor_spent,
        engine_fee: settled.plan.amounts.engine_fee,
        gor_refunded: settled.plan.amounts.refunded_gor_input,
        net_gor_consumed: settled.plan.amounts.consumed_gor_input,
        gross_tokens_debited: settled.tokens.gross,
        token_transfer_fee: settled.tokens.withheld,
        net_tokens_received: settled.tokens.net,
        fee_epoch: request.quote.epoch,
        fee_bps: request.quote.basis_points,
        maximum_fee: request.quote.maximum_fee,
        pre_fee_price: settled.pre_fee_price,
        effective_price: settled.effective_price,
        start_bin,
        end_bin: pool.active_bin,
        start_page: start_bin / 128,
        end_page: pool.active_bin / 128,
        is_partial: settled.plan.amounts.consumed_gor_input < request.gor_input,
        snapshot,
    };
    encode_engine_return(
        &request.sovereign.to_bytes(),
        &gor.vault.engine_pool,
        &payload,
    )
    .map_err(RuntimeError::Return)
}

pub fn settle_buy(
    executing_program: &Pubkey,
    accounts: BuySettlementAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedBuyRequest,
) -> Result<SettledBuy, RuntimeError> {
    settle_buy_with(
        executing_program,
        accounts,
        pages,
        request,
        sysvars::read_rent,
        solana_cpi::invoke_signed,
    )
}

#[inline(never)]
fn settle_buy_with(
    executing_program: &Pubkey,
    accounts: BuySettlementAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedBuyRequest,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<SettledBuy, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.trader.key != &request.destination.authority {
        return Err(RuntimeError::AccountRelationship);
    }
    let pool_account = accounts.outbound.pool;
    let gor_account = accounts.gor_vault;
    let keys = [
        pool_account.key,
        gor_account.key,
        accounts.trader.key,
        accounts.system_program.key,
        accounts.outbound.source.key,
        accounts.outbound.destination.key,
        accounts.outbound.mint.key,
        accounts.outbound.token_program.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) || pages.iter().any(|page| page.key == *key) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let rent = read_rent()?;
    let gor_accounts = BuyGorAccounts {
        pool: pool_account,
        vault: gor_account,
        trader: accounts.trader,
        system_program: accounts.system_program,
    };
    let mint_account = accounts.outbound.mint;
    let token_vault_account = accounts.outbound.source;
    let principal = Cell::new(None);
    let mut prepared = None;
    let mut funded = None;
    let mut funding_error = None;
    let mut verified_result = transfer_planned_buy_preflight_with(
        executing_program,
        accounts.outbound,
        pages,
        request,
        |pool, plan| {
            let loaded = load_gor_vault_with_rent(
                pool_account,
                gor_account,
                &request.engine_program,
                &request.coordinator_program,
                &request.sovereign,
                || Ok(rent.clone()),
            )?;
            if loaded.pool != *pool || loaded.vault.vault_state != VaultState::Active {
                return Err(RuntimeError::AccountRelationship);
            }
            let token_pool = prepare_outbound_token_settlement(pool, plan.gross_tokens)?;
            if token_pool.spendable_token_reserve != plan.spendable_token_reserve {
                return Err(RuntimeError::TokenSettlementMismatch);
            }
            let mut next = token_pool.clone();
            next.principal_gor_reserve = pool
                .principal_gor_reserve
                .checked_add(plan.amounts.principal_gor_spent)
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            if next.principal_gor_reserve != plan.principal_gor_reserve {
                return Err(RuntimeError::BinAccountingMismatch);
            }
            next.unclaimed_creator_fees = pool
                .unclaimed_creator_fees
                .checked_add(plan.amounts.engine_fee)
                .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
            next.cumulative_creator_fees_accrued = pool
                .cumulative_creator_fees_accrued
                .saturating_add(plan.amounts.engine_fee);
            next.active_bin = u32::from(plan.next_active_bin);
            let mut vault = loaded.vault;
            vault.accounted_principal_gor = next.principal_gor_reserve;
            vault.accounted_creator_fees = next.unclaimed_creator_fees;
            let gor_after = loaded
                .lamports
                .checked_add(plan.amounts.consumed_gor_input)
                .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
            let trader_after = accounts
                .trader
                .try_lamports()
                .map_err(RuntimeError::Program)?
                .checked_sub(plan.amounts.consumed_gor_input)
                .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
            let expected_gor = loaded
                .rent_exempt_minimum
                .checked_add(next.principal_gor_reserve)
                .and_then(|value| value.checked_add(next.unclaimed_creator_fees))
                .and_then(|value| value.checked_add(loaded.unsolicited_surplus))
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            if gor_after != expected_gor {
                return Err(RuntimeError::BinAccountingMismatch);
            }
            let active = validate_transfer_fee_quote(
                mint_account,
                &request.destination.mint,
                &request.destination.token_program,
                &request.quote,
            )?;
            let net = active.for_gross(plan.gross_tokens)?.net;
            let pre_fee_price = price(
                u128::from(plan.amounts.principal_gor_spent),
                plan.gross_tokens,
                pool.token_decimals,
            )
            .map_err(RuntimeError::Math)?;
            let effective_price = price(
                u128::from(plan.amounts.consumed_gor_input),
                net,
                pool.token_decimals,
            )
            .map_err(RuntimeError::Math)?;
            let mut writes = Vec::with_capacity(pages.len());
            let mut changes = plan.changes.iter().peekable();
            let mut applied = 0;
            for (distance, account) in pages.iter().enumerate() {
                let page_index = pool.active_bin / 128 + distance as u32;
                if changes
                    .peek()
                    .is_none_or(|change| u32::from(change.before.index) / 128 != page_index)
                {
                    writes.push(None);
                    continue;
                }
                let mut page = crate::decode_runtime_bin_array_buffer(
                    account,
                    account.key,
                    &request.engine_program,
                )?;
                while let Some(change) = changes.peek() {
                    if u32::from(change.before.index) / 128 != page.page_index() {
                        break;
                    }
                    let bin_index = usize::from(change.before.index % 128);
                    let mut bin = page
                        .bin(bin_index)
                        .ok_or(RuntimeError::BinAccountingMismatch)?;
                    if bin.original_capacity != change.before.original_capacity
                        || bin.tokens_remaining != change.before.tokens_remaining
                        || bin.gor_locked != change.before.gor_locked
                    {
                        return Err(RuntimeError::BinAccountingMismatch);
                    }
                    bin.tokens_remaining = change.after.tokens_remaining;
                    bin.gor_locked = change.after.gor_locked;
                    page.set_bin(bin_index, &bin).map_err(RuntimeError::Abi)?;
                    applied += 1;
                    changes.next();
                }
                writes.push(Some(page.into_bytes()));
            }
            if applied != plan.changes.len() {
                return Err(RuntimeError::BinAccountingMismatch);
            }
            prepared = Some(PreparedBuy {
                pool: AccountWrite {
                    before: pool_account
                        .try_borrow_data()
                        .map_err(RuntimeError::Program)?
                        .to_vec(),
                    after: encode_account(&next).map_err(RuntimeError::Abi)?,
                },
                gor_vault: AccountWrite {
                    before: gor_account
                        .try_borrow_data()
                        .map_err(RuntimeError::Program)?
                        .to_vec(),
                    after: encode_account(&vault).map_err(RuntimeError::Abi)?,
                },
                pages: writes,
                token_pool,
                gor_after,
                trader_after,
                pre_fee_price,
                effective_price,
            });
            principal.set(Some(plan.amounts.principal_gor_spent));
            Ok(())
        },
        |instruction, infos, seeds| {
            let selected_principal = principal.get().ok_or(ProgramError::InvalidAccountData)?;
            let deposit = deposit_buy_gor_with(
                executing_program,
                &gor_accounts,
                &BuyGorRequest {
                    engine_program: request.engine_program,
                    coordinator_program: request.coordinator_program,
                    sovereign: request.sovereign,
                    trader: *accounts.trader.key,
                    gor_input: request.gor_input,
                    principal_gor_spent: selected_principal,
                    effective_fee_bps: request.effective_fee_bps,
                },
                || Ok(rent.clone()),
                |deposit_instruction, deposit_infos| {
                    invoke(deposit_instruction, deposit_infos, &[])
                },
            );
            match deposit {
                Ok(receipt) => funded = Some(receipt),
                Err(error) => {
                    funding_error = Some(error);
                    return Err(ProgramError::InvalidAccountData);
                }
            }
            invoke(instruction, infos, seeds)
        },
    );
    if let Some(error) = funding_error {
        return Err(error);
    }
    if let Err(error) = verified_result {
        return Err(error);
    }
    let prepared = prepared
        .as_ref()
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    commit_buy_settlement(
        executing_program,
        BuyCommitContext {
            gor_accounts,
            mint_account,
            token_vault_account,
            rent,
        },
        pages,
        request,
        prepared,
        &mut verified_result,
        &mut funded,
    )
}

#[inline(never)]
fn commit_buy_settlement(
    executing_program: &Pubkey,
    context: BuyCommitContext<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedBuyRequest,
    prepared: &PreparedBuy,
    verified: &mut Result<crate::token_transfer::VerifiedBuyTransfer, RuntimeError>,
    funded: &mut Option<crate::gor_transfer::FundedBuyGor>,
) -> Result<SettledBuy, RuntimeError> {
    let BuyCommitContext {
        gor_accounts,
        mint_account,
        token_vault_account,
        rent,
    } = context;
    let pool_account = gor_accounts.pool;
    let gor_account = gor_accounts.vault;
    let verified = core::mem::replace(verified, Err(RuntimeError::BinAccountingMismatch))?;
    let (plan, tokens, page_before) = verified.into_settlement_parts();
    if page_before.len() != pages.len() || prepared.pages.len() != pages.len() {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    let mut token_pool = crate::load_engine_pool(
        pool_account,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
    )?;
    let amounts = tokens.apply_to(&mut token_pool)?;
    if token_pool != prepared.token_pool {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    let funded = funded.take().ok_or(RuntimeError::BuyRefundMismatch)?;
    if funded.amounts() != &plan.amounts {
        return Err(RuntimeError::BuyRefundMismatch);
    }
    let movement = funded.refund(executing_program, &gor_accounts)?;
    if movement.vault_lamports_after != prepared.gor_after
        || movement.trader_lamports_after != prepared.trader_after
    {
        return Err(RuntimeError::BuyRefundMismatch);
    }
    {
        let mut pool_data = pool_account
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        let mut gor_data = gor_account
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        let mut page_data = Vec::with_capacity(pages.len());
        for page in pages {
            page_data.push(page.try_borrow_mut_data().map_err(RuntimeError::Program)?);
        }
        if &**pool_data != prepared.pool.before.as_slice()
            || &**gor_data != prepared.gor_vault.before.as_slice()
        {
            return Err(RuntimeError::AccountRelationship);
        }
        for (data, before) in page_data.iter().zip(&page_before) {
            if &***data != before.as_slice() {
                return Err(RuntimeError::BinAccountingMismatch);
            }
        }
        pool_data.copy_from_slice(&prepared.pool.after);
        gor_data.copy_from_slice(&prepared.gor_vault.after);
        for (data, write) in page_data.iter_mut().zip(&prepared.pages) {
            if let Some(after) = write {
                data.copy_from_slice(after);
            }
        }
    }
    let gor = load_gor_vault_with_rent(
        pool_account,
        gor_account,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        || Ok(rent),
    )?;
    let tokens = crate::token_vault::load_token_vault_for_validated_pool(
        pool_account.key,
        token_vault_account,
        mint_account,
        &gor.pool,
    )?;
    if gor.pool != tokens.pool || gor.lamports != movement.vault_lamports_after {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    Ok(SettledBuy {
        plan,
        tokens: amounts,
        gross_gor_transferred: movement.gross_gor_transferred,
        gor_vault_lamports: movement.vault_lamports_after,
        trader_lamports: movement.trader_lamports_after,
        pre_fee_price: prepared.pre_fee_price,
        effective_price: prepared.effective_price,
    })
}

#[cfg(test)]
use crate::decode_runtime_account;
#[cfg(test)]
use sovereign_protocol_abi::accounts::BinArray;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::token_transfer::tests::{set_token_amount, with_planned_buy};
    use solana_program_pack::Pack;
    use solana_system_interface::program as system_program;
    use sovereign_protocol_abi::{
        accounts::GorVault,
        pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        AccountLayout,
    };
    use spl_token_2022::{instruction::TokenInstruction, state::Account};

    fn with_settlement(
        program: Pubkey,
        test: impl FnOnce(&[AccountInfo<'_>], PlannedBuyRequest, Rent),
    ) {
        with_planned_buy(program, |outbound, page, request| {
            let mut pool = crate::load_engine_pool(
                outbound.pool,
                &request.engine_program,
                &request.coordinator_program,
                &request.sovereign,
            )
            .unwrap();
            pool.unclaimed_creator_fees = 100;
            pool.cumulative_creator_fees_accrued = u64::MAX - 1;
            pool.cumulative_gross_buy_token_debits = u64::MAX - 1;
            let vault = GorVault {
                account_version: 1,
                bump: pool.gor_vault_bump,
                vault_state: VaultState::Active,
                sovereign: pool.sovereign,
                engine_pool: outbound.pool.key.to_bytes(),
                rent_refund_recipient: pool.rent_refund_recipient,
                accounted_principal_gor: pool.principal_gor_reserve,
                accounted_creator_fees: pool.unclaimed_creator_fees,
            };
            let keys = [
                *outbound.pool.key,
                *outbound.source.key,
                *outbound.mint.key,
                *outbound.destination.key,
                *outbound.token_program.key,
                *page.key,
                Pubkey::new_from_array(pool.gor_vault),
                request.destination.authority,
                system_program::ID,
            ];
            let engine = request.engine_program;
            let owners = [
                engine,
                program,
                program,
                program,
                *outbound.token_program.owner,
                engine,
                engine,
                system_program::ID,
                system_program::ID,
            ];
            let mut buffers = [
                encode_account(&pool).unwrap(),
                outbound.source.try_borrow_data().unwrap().to_vec(),
                outbound.mint.try_borrow_data().unwrap().to_vec(),
                outbound.destination.try_borrow_data().unwrap().to_vec(),
                alloc::vec![],
                page.try_borrow_data().unwrap().to_vec(),
                encode_account(&vault).unwrap(),
                alloc::vec![],
                alloc::vec![],
            ];
            let rent = Rent::default();
            let mut balances = [
                1,
                1,
                1,
                1,
                1,
                1,
                rent.minimum_balance(GorVault::LEN) + 1_607,
                2_000,
                1,
            ];
            let infos: Vec<_> = keys
                .iter()
                .zip(owners.iter())
                .zip(buffers.iter_mut())
                .zip(balances.iter_mut())
                .enumerate()
                .map(|(index, (((key, owner), data), balance))| {
                    AccountInfo::new(
                        key,
                        index == 7,
                        ![2, 4, 8].contains(&index),
                        balance,
                        data,
                        owner,
                        [4, 8].contains(&index),
                        0,
                    )
                })
                .collect();
            test(&infos, request, rent);
        });
    }

    fn accounts<'borrow, 'info>(
        infos: &'borrow [AccountInfo<'info>],
    ) -> BuySettlementAccounts<'borrow, 'info> {
        BuySettlementAccounts {
            outbound: VaultTransferAccounts {
                pool: &infos[0],
                source: &infos[1],
                mint: &infos[2],
                destination: &infos[3],
                token_program: &infos[4],
            },
            gor_vault: &infos[6],
            trader: &infos[7],
            system_program: &infos[8],
        }
    }

    pub(crate) fn simulate_no_fee_engine_buy(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        coordinator: &Pubkey,
    ) -> Result<sovereign_protocol_abi::return_data::Buy, RuntimeError> {
        let mut inner = infos[..instruction.accounts.len()].to_vec();
        for (account, meta) in inner.iter_mut().zip(&instruction.accounts) {
            assert_eq!(*account.key, meta.pubkey);
            account.is_signer = meta.is_signer;
            account.is_writable = meta.is_writable;
        }
        let (_, data) = settle_engine_buy_with(
            &instruction.program_id,
            &instruction.program_id,
            coordinator,
            &inner,
            &instruction.data,
            || Ok(Rent::default()),
            simulate_cpi,
        )?;
        sovereign_protocol_abi::return_data::decode_engine_return(
            Some(sovereign_protocol_abi::return_data::RuntimeReturn {
                program: &instruction.program_id.to_bytes(),
                data: &data,
            }),
            &instruction.program_id.to_bytes(),
            &inner[0].key.to_bytes(),
            &inner[1].key.to_bytes(),
        )
        .map_err(RuntimeError::Return)
    }

    fn simulate_cpi(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> Result<(), ProgramError> {
        if instruction.program_id == system_program::ID {
            assert!(seeds.is_empty());
            assert_eq!(&instruction.data[..4], &[2, 0, 0, 0]);
            let amount = u64::from_le_bytes(instruction.data[4..12].try_into().unwrap());
            let mut source = infos[0].try_borrow_mut_lamports()?;
            let mut destination = infos[1].try_borrow_mut_lamports()?;
            let debit = source
                .checked_sub(amount)
                .ok_or(ProgramError::InsufficientFunds)?;
            let credit = destination
                .checked_add(amount)
                .ok_or(ProgramError::ArithmeticOverflow)?;
            **source = debit;
            **destination = credit;
            return Ok(());
        }
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            Pubkey::create_program_address(seeds[0], infos[3].owner).unwrap(),
            *infos[3].key
        );
        if instruction.program_id == TOKEN_2022_PROGRAM {
            let mut signed = infos.to_vec();
            signed[3].is_signer = true;
            return spl_token_2022::processor::Processor::process(
                &instruction.program_id,
                &signed,
                &instruction.data,
            );
        }
        let TokenInstruction::TransferChecked { amount, .. } =
            TokenInstruction::unpack(&instruction.data)?
        else {
            return Err(ProgramError::InvalidInstructionData);
        };
        let source = Account::unpack(&infos[0].try_borrow_data()?)?.amount;
        let destination = Account::unpack(&infos[2].try_borrow_data()?)?.amount;
        set_token_amount(
            &infos[0],
            source
                .checked_sub(amount)
                .ok_or(ProgramError::InsufficientFunds)?,
        )?;
        set_token_amount(
            &infos[2],
            destination
                .checked_add(amount)
                .ok_or(ProgramError::ArithmeticOverflow)?,
        )
    }

    pub(crate) fn with_engine_accounts(
        program: Pubkey,
        scenario: &str,
        test: impl FnOnce(&[AccountInfo<'_>], PlannedBuyRequest, Rent),
    ) {
        use sovereign_protocol_abi::{
            accounts::{Lifecycle, Sovereign},
            discriminator,
            pda::CoordinatorPda,
        };
        with_settlement(program, |accounts, mut request, rent| {
            let mut pool = crate::load_engine_pool(
                &accounts[0],
                &request.engine_program,
                &request.coordinator_program,
                &request.sovereign,
            )
            .unwrap();
            pool.creator_swap_fee_bps = 2_000;
            request.effective_fee_bps = if scenario == "zero_refund" { 2_000 } else { 50 };
            request.maximum_swap_fee_bps = request.effective_fee_bps;
            if scenario == "zero_refund" {
                request.gor_input = 1_152;
            }
            if scenario == "multi_bin" {
                let mut page: BinArray =
                    decode_runtime_account(&accounts[5], accounts[5].key, &request.engine_program)
                        .unwrap();
                page.bins[1].tokens_remaining = 1;
                pool.outstanding_settled_tokens = 101;
                pool.initial_spendable_inventory = 201;
                accounts[5]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&encode_account(&page).unwrap());
            }
            accounts[0]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&pool).unwrap());
            let canonical = CoordinatorPda::Sovereign { sovereign_id: 7 }
                .derive(&request.coordinator_program.to_bytes())
                .unwrap();
            let mut bytes = alloc::vec![0; Sovereign::LEN];
            bytes[..8].copy_from_slice(&discriminator("account", "Sovereign"));
            bytes[8] = 1;
            let mut sovereign: Sovereign = sovereign_protocol_abi::decode_account(
                sovereign_protocol_abi::AccountView {
                    address: &canonical.address,
                    owner: &request.coordinator_program.to_bytes(),
                    data: &bytes,
                },
                &canonical.address,
                &request.coordinator_program.to_bytes(),
            )
            .unwrap();
            sovereign.bump = canonical.bump;
            sovereign.sovereign_id = 7;
            sovereign.lifecycle = Lifecycle::Open;
            sovereign.engine_pool = accounts[0].key.to_bytes();
            sovereign.engine_gor_vault = pool.gor_vault;
            sovereign.engine_token_vault = pool.token_vault;
            sovereign.creator = pool.creator;
            sovereign.token_mint = pool.token_mint;
            sovereign.token_program = pool.token_program;
            sovereign.token_decimals = pool.token_decimals;
            sovereign.base_price = pool.base_price;
            sovereign.initial_spendable_inventory = pool.initial_spendable_inventory;
            sovereign.creator_swap_fee_bps = pool.creator_swap_fee_bps;
            let mut snapshots = alloc::vec![(
                request.sovereign,
                request.coordinator_program,
                true,
                false,
                false,
                1,
                encode_account(&sovereign).unwrap()
            )];
            for index in [0, 7, 2, 6, 1, 3, 4, 8, 5] {
                let account = &accounts[index];
                snapshots.push((
                    *account.key,
                    *account.owner,
                    account.is_signer,
                    account.is_writable,
                    account.executable,
                    account.lamports(),
                    account.try_borrow_data().unwrap().to_vec(),
                ));
            }
            let infos: Vec<_> = snapshots
                .iter_mut()
                .map(
                    |(key, owner, signer, writable, executable, balance, data)| {
                        AccountInfo::new(
                            key,
                            *signer,
                            *writable,
                            balance,
                            data,
                            owner,
                            *executable,
                            0,
                        )
                    },
                )
                .collect();
            test(&infos, request, rent);
        });
    }

    fn buy_wire(request: &PlannedBuyRequest) -> Vec<u8> {
        sovereign_protocol_abi::instructions::EngineInstruction::Buy {
            gor_input: request.gor_input,
            min_tokens_out: request.minimum_token_output,
            effective_fee_bps: request.effective_fee_bps,
            transfer_fee_quote: request.quote,
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn engine_buy_adapter_returns_all_measured_fields_with_canonical_identity() {
        use sovereign_protocol_abi::return_data::{
            decode_engine_return, Buy, EngineStateSnapshot, RuntimeReturn,
        };
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for scenario in ["normal", "multi_bin", "zero_refund"] {
                with_engine_accounts(program, scenario, |infos, request, rent| {
                    let sovereign_before = infos[0].try_borrow_data().unwrap().to_vec();
                    let initial = crate::load_engine_pool(
                        &infos[1],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap();
                    let plan = crate::bin_pages::load_buy_bins(
                        &infos[1],
                        &infos[9..],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap()
                    .plan_with_fee(request.gor_input, request.effective_fee_bps)
                    .unwrap();
                    let mut calls = 0;
                    let (settled, bytes) = settle_engine_buy_with(
                        &request.engine_program,
                        &request.engine_program,
                        &request.coordinator_program,
                        infos,
                        &buy_wire(&request),
                        || Ok(rent.clone()),
                        |instruction, cpi_infos, seeds| {
                            calls += 1;
                            simulate_cpi(instruction, cpi_infos, seeds)
                        },
                    )
                    .unwrap();
                    assert_eq!(calls, 2);
                    assert_eq!(bytes.len(), 285);
                    let decoded: Buy = decode_engine_return(
                        Some(RuntimeReturn {
                            program: &request.engine_program.to_bytes(),
                            data: &bytes,
                        }),
                        &request.engine_program.to_bytes(),
                        &request.sovereign.to_bytes(),
                        &infos[1].key.to_bytes(),
                    )
                    .unwrap();
                    assert_eq!(
                        decoded,
                        Buy {
                            requested_gor: request.gor_input,
                            gross_gor_transferred: request.gor_input,
                            principal_spent: plan.amounts.principal_gor_spent,
                            engine_fee: plan.amounts.engine_fee,
                            gor_refunded: plan.amounts.refunded_gor_input,
                            net_gor_consumed: plan.amounts.consumed_gor_input,
                            gross_tokens_debited: plan.gross_tokens,
                            token_transfer_fee: 0,
                            net_tokens_received: plan.gross_tokens,
                            fee_epoch: 0,
                            fee_bps: 0,
                            maximum_fee: 0,
                            pre_fee_price: price(
                                u128::from(plan.amounts.principal_gor_spent),
                                plan.gross_tokens,
                                initial.token_decimals
                            )
                            .unwrap(),
                            effective_price: price(
                                u128::from(plan.amounts.consumed_gor_input),
                                plan.gross_tokens,
                                initial.token_decimals
                            )
                            .unwrap(),
                            start_bin: 1,
                            end_bin: u32::from(plan.next_active_bin),
                            start_page: 0,
                            end_page: 0,
                            is_partial: scenario != "zero_refund",
                            snapshot: EngineStateSnapshot {
                                principal_gor_reserve: initial.principal_gor_reserve
                                    + plan.amounts.principal_gor_spent,
                                spendable_token_reserve: 100 - plan.gross_tokens,
                                unclaimed_creator_fees: 100 + plan.amounts.engine_fee,
                                cumulative_creator_fees_accrued: u64::MAX,
                                cumulative_creator_fees_claimed: initial
                                    .cumulative_creator_fees_claimed,
                                outstanding_settled_tokens: initial.outstanding_settled_tokens
                                    + plan.gross_tokens,
                                actual_gor_vault_balance: 1_607 + plan.amounts.consumed_gor_input,
                                actual_spendable_token_vault_balance: 107 - plan.gross_tokens,
                                token_vault_withheld_amount: 0,
                                active_bin: u32::from(plan.next_active_bin),
                                active_page: 0,
                                open_bin_array_count: 1,
                                open_vault_count: 2,
                                pool_state: sovereign_protocol_abi::accounts::EngineState::Trading,
                            },
                        }
                    );
                    assert_eq!(settled.plan, plan);
                    assert_eq!(infos[2].lamports(), 2_000 - decoded.net_gor_consumed);
                    assert_eq!(
                        infos[4].lamports() - rent.minimum_balance(GorVault::LEN),
                        decoded.snapshot.actual_gor_vault_balance
                    );
                    assert_eq!(
                        decoded.net_gor_consumed + decoded.gor_refunded,
                        decoded.requested_gor
                    );
                    assert_eq!(
                        decoded.principal_spent + decoded.engine_fee,
                        decoded.net_gor_consumed
                    );
                    assert_eq!(&**infos[0].try_borrow_data().unwrap(), sovereign_before);
                    let pool = crate::load_engine_pool(
                        &infos[1],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap();
                    assert_eq!(pool.creator_swap_fee_bps, 2_000);
                    if scenario == "normal" {
                        assert_eq!(decoded.gor_refunded, 36);
                        assert_eq!(decoded.engine_fee, 4);
                    }
                });
            }
        }
    }

    #[test]
    fn engine_buy_adapter_rejects_unauthorized_accounts_before_rent_or_cpi() {
        use sovereign_protocol_abi::{
            accounts::{Lifecycle, Sovereign},
            instructions::EngineInstruction,
        };
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "coordinator",
            "unsigned",
            "owner",
            "address",
            "bump",
            "sovereign_id",
            "closed",
            "paused",
            "link",
            "mint",
            "vault",
            "system",
            "system_executable",
            "token_executable",
            "readonly_pool",
            "readonly_vault",
            "trader_unsigned",
            "authority_writable",
            "mint_writable",
            "alias",
            "count",
            "operation",
            "truncated",
            "trailing",
        ] {
            with_engine_accounts(LEGACY_TOKEN_PROGRAM, "normal", |original, request, _| {
                let mut infos = original.to_vec();
                let mut wire = buy_wire(&request);
                let mut executing = request.engine_program;
                let mut coordinator = request.coordinator_program;
                match case {
                    "caller" => executing = WRONG,
                    "coordinator" => coordinator = WRONG,
                    "unsigned" => infos[0].is_signer = false,
                    "owner" => infos[0].owner = &WRONG,
                    "address" => infos[0].key = &WRONG,
                    "mint" => infos[3].key = &WRONG,
                    "vault" => infos[4].key = &WRONG,
                    "system" => infos[8].key = &WRONG,
                    "system_executable" => infos[8].executable = false,
                    "token_executable" => infos[7].executable = false,
                    "readonly_pool" => infos[1].is_writable = false,
                    "readonly_vault" => infos[5].is_writable = false,
                    "trader_unsigned" => infos[2].is_signer = false,
                    "authority_writable" => infos[0].is_writable = true,
                    "mint_writable" => infos[3].is_writable = true,
                    "alias" => infos[6] = infos[2].clone(),
                    "count" => infos.truncate(8),
                    "operation" => wire = EngineInstruction::ClaimCreatorFees {}.encode().unwrap(),
                    "truncated" => {
                        wire.pop();
                    }
                    "trailing" => wire.push(0),
                    "bump" | "sovereign_id" | "closed" | "paused" | "link" => {
                        let mut state: Sovereign = decode_runtime_account(
                            &infos[0],
                            infos[0].key,
                            &request.coordinator_program,
                        )
                        .unwrap();
                        match case {
                            "bump" => state.bump ^= 1,
                            "sovereign_id" => state.sovereign_id += 1,
                            "closed" => state.lifecycle = Lifecycle::Closed,
                            "paused" => state.lifecycle = Lifecycle::Paused,
                            "link" => state.engine_token_vault[0] ^= 1,
                            _ => unreachable!(),
                        }
                        infos[0]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&state).unwrap());
                    }
                    _ => unreachable!(),
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                let result = settle_engine_buy_with(
                    &executing,
                    &request.engine_program,
                    &coordinator,
                    &infos,
                    &wire,
                    || panic!("{case} must reject before Rent"),
                    |_, _, _| panic!("{case} must reject before CPI"),
                );
                assert!(result.is_err(), "{case}");
                for (account, (lamports, bytes)) in infos.iter().zip(before) {
                    assert_eq!(account.lamports(), lamports);
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes);
                }
            });
        }
    }

    #[test]
    fn engine_buy_adapter_propagates_runtime_failures_without_return_payload() {
        for case in ["rent", "deposit", "token", "noop"] {
            with_engine_accounts(LEGACY_TOKEN_PROGRAM, "normal", |infos, request, rent| {
                let wire = buy_wire(&request);
                if case == "rent" {
                    assert_eq!(
                        settle_engine_buy(
                            &request.engine_program,
                            &request.engine_program,
                            &request.coordinator_program,
                            infos,
                            &wire
                        ),
                        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    );
                    return;
                }
                let mut calls = 0;
                let result = settle_engine_buy_with(
                    &request.engine_program,
                    &request.engine_program,
                    &request.coordinator_program,
                    infos,
                    &wire,
                    || Ok(rent),
                    |instruction, cpi_infos, seeds| {
                        calls += 1;
                        if (case == "deposit" && calls == 1) || (case == "token" && calls == 2) {
                            return Err(ProgramError::Custom(6_704));
                        }
                        if case == "noop" && calls == 2 {
                            return Ok(());
                        }
                        simulate_cpi(instruction, cpi_infos, seeds)
                    },
                );
                assert_eq!(
                    result,
                    Err(if case == "noop" {
                        RuntimeError::TransferFeeBalanceMismatch
                    } else {
                        RuntimeError::Program(ProgramError::Custom(6_704))
                    })
                );
                assert_eq!(calls, if case == "deposit" { 1 } else { 2 });
            });
        }
    }

    #[test]
    fn buy_settlement_preflight_rejects_invalid_state_before_funding() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "trader",
            "unsigned",
            "owner",
            "readonly",
            "system",
            "gor_alias",
            "page_alias",
            "funds",
            "deposit_overflow",
            "insolvent",
            "rent",
            "slippage",
            "fee",
            "quote",
            "token_deficit",
            "token_overflow",
            "price_overflow",
        ] {
            with_settlement(LEGACY_TOKEN_PROGRAM, |original, mut request, rent| {
                let mut infos = original.to_vec();
                let mut executing = request.engine_program;
                match case {
                    "caller" => executing = request.coordinator_program,
                    "trader" => request.destination.authority = WRONG,
                    "unsigned" => infos[7].is_signer = false,
                    "owner" => infos[7].owner = &WRONG,
                    "readonly" => infos[6].is_writable = false,
                    "system" => infos[8].executable = false,
                    "gor_alias" => infos[6] = infos[1].clone(),
                    "page_alias" => infos[6] = infos[5].clone(),
                    "funds" => **infos[7].try_borrow_mut_lamports().unwrap() = 969,
                    "deposit_overflow" => {
                        **infos[6].try_borrow_mut_lamports().unwrap() = u64::MAX - 999
                    }
                    "insolvent" => {
                        **infos[6].try_borrow_mut_lamports().unwrap() =
                            rent.minimum_balance(GorVault::LEN) + 1_599
                    }
                    "slippage" => request.minimum_token_output = 40,
                    "fee" => request.maximum_swap_fee_bps = 90,
                    "quote" => request.quote.epoch = 1,
                    "token_deficit" => set_token_amount(&infos[1], 99).unwrap(),
                    "token_overflow" => set_token_amount(&infos[3], u64::MAX).unwrap(),
                    "price_overflow" => {
                        let mut pool = crate::load_engine_pool(
                            &infos[0],
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign,
                        )
                        .unwrap();
                        pool.token_decimals = 19;
                        infos[0]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&pool).unwrap());
                        let mut mint = spl_token_2022::state::Mint::unpack(
                            &infos[2].try_borrow_data().unwrap(),
                        )
                        .unwrap();
                        mint.decimals = 19;
                        spl_token_2022::state::Mint::pack(
                            mint,
                            &mut infos[2].try_borrow_mut_data().unwrap(),
                        )
                        .unwrap();
                    }
                    _ => {}
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                let result = settle_buy_with(
                    &executing,
                    accounts(&infos),
                    &infos[5..6],
                    &request,
                    || {
                        if case == "rent" {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(rent)
                        }
                    },
                    |_, _, _| panic!("invalid preflight must not transfer: {case}"),
                );
                assert!(result.is_err(), "{case}");
                let expected = match case {
                    "funds" => Some(RuntimeError::Program(ProgramError::InsufficientFunds)),
                    "deposit_overflow" => {
                        Some(RuntimeError::Program(ProgramError::ArithmeticOverflow))
                    }
                    "price_overflow" => Some(RuntimeError::Math(
                        sovereign_engine_math::MathError::ArithmeticOverflow,
                    )),
                    "token_overflow" => Some(RuntimeError::TokenCreditOverflow),
                    "slippage" => Some(RuntimeError::BuySlippageExceeded),
                    _ => None,
                };
                if let Some(error) = expected {
                    assert_eq!(result, Err(error), "{case}");
                }
                for (account, (lamports, data)) in infos.iter().zip(before) {
                    assert_eq!(account.lamports(), lamports, "{case}");
                    assert_eq!(&**account.try_borrow_data().unwrap(), data, "{case}");
                }
            });
        }
    }

    #[test]
    fn buy_settlement_rejects_unused_page_corruption_during_cpi() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            crate::coordinator_sell::tests::with_page_count(
                program,
                3,
                |infos, coordinator, engine, _| {
                    **infos[0].try_borrow_mut_lamports().unwrap() = 2_000;
                    let wire = sovereign_protocol_abi::instructions::EngineInstruction::Buy {
                        gor_input: 1_000,
                        min_tokens_out: 39,
                        effective_fee_bps: 50,
                        transfer_fee_quote:
                            sovereign_protocol_abi::instructions::TransferFeeQuote {
                                epoch: 0,
                                basis_points: 0,
                                maximum_fee: 0,
                            },
                    };
                    let instruction =
                        crate::coordinator_sell::build_swap_instruction(&engine, infos, &wire)
                            .unwrap();
                    let inner: Vec<_> = instruction
                        .accounts
                        .iter()
                        .map(|meta| {
                            let mut account = infos
                                .iter()
                                .find(|account| *account.key == meta.pubkey)
                                .unwrap()
                                .clone();
                            account.is_signer = meta.is_signer;
                            account.is_writable = meta.is_writable;
                            account
                        })
                        .collect();
                    let before_pool = infos[3].try_borrow_data().unwrap().to_vec();
                    let mut corrupted = false;
                    let result = settle_engine_buy_with(
                        &engine,
                        &engine,
                        &coordinator,
                        &inner,
                        &instruction.data,
                        || Ok(Rent::default()),
                        |instruction, accounts, seeds| {
                            simulate_cpi(instruction, accounts, seeds)?;
                            if instruction.program_id == program {
                                infos[15].try_borrow_mut_data()?[100] ^= 1;
                                corrupted = true;
                            }
                            Ok(())
                        },
                    );
                    assert!(corrupted);
                    assert_eq!(result, Err(RuntimeError::BinAccountingMismatch));
                    assert_eq!(&**infos[3].try_borrow_data().unwrap(), before_pool);
                },
            );
        }
    }

    #[test]
    fn buy_settlement_propagates_cpi_failures_and_refuses_corrupt_post_state() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "deposit_error",
                "deposit_noop",
                "token_error",
                "token_noop",
                "token_credit",
                "page",
                "gor_data",
                "gor_balance",
                "trader_balance",
            ] {
                with_settlement(program, |infos, request, rent| {
                    let before_pool = infos[0].try_borrow_data().unwrap().to_vec();
                    let before_page = infos[5].try_borrow_data().unwrap().to_vec();
                    let before_gor = infos[6].try_borrow_data().unwrap().to_vec();
                    let mut calls = 0;
                    let result = settle_buy_with(
                        &request.engine_program,
                        accounts(infos),
                        &infos[5..6],
                        &request,
                        || Ok(rent),
                        |instruction, cpi_infos, seeds| {
                            calls += 1;
                            if instruction.program_id == system_program::ID {
                                if case == "deposit_error" {
                                    return Err(ProgramError::Custom(6_704));
                                }
                                if case == "deposit_noop" {
                                    return Ok(());
                                }
                            } else {
                                if case == "token_error" {
                                    return Err(ProgramError::Custom(6_705));
                                }
                                if case == "token_noop" {
                                    return Ok(());
                                }
                            }
                            simulate_cpi(instruction, cpi_infos, seeds)?;
                            if instruction.program_id != system_program::ID {
                                match case {
                                    "token_credit" => set_token_amount(&infos[3], 48)?,
                                    "page" => infos[5].try_borrow_mut_data()?[0] ^= 1,
                                    "gor_data" => infos[6].try_borrow_mut_data()?[0] ^= 1,
                                    "gor_balance" => **infos[6].try_borrow_mut_lamports()? += 1,
                                    "trader_balance" => **infos[7].try_borrow_mut_lamports()? += 1,
                                    _ => {}
                                }
                            }
                            Ok(())
                        },
                    );
                    let expected = match case {
                        "deposit_error" => RuntimeError::Program(ProgramError::Custom(6_704)),
                        "token_error" => RuntimeError::Program(ProgramError::Custom(6_705)),
                        "deposit_noop" | "gor_balance" | "trader_balance" => {
                            RuntimeError::BuyRefundMismatch
                        }
                        "page" => RuntimeError::BinAccountingMismatch,
                        "gor_data" => RuntimeError::AccountRelationship,
                        _ => RuntimeError::TransferFeeBalanceMismatch,
                    };
                    assert_eq!(result, Err(expected), "{case}");
                    assert_eq!(calls, if case.starts_with("deposit") { 1 } else { 2 });
                    assert_eq!(&**infos[0].try_borrow_data().unwrap(), before_pool);
                    if case != "page" {
                        assert_eq!(&**infos[5].try_borrow_data().unwrap(), before_page);
                    }
                    if case != "gor_data" {
                        assert_eq!(&**infos[6].try_borrow_data().unwrap(), before_gor);
                    }
                    if !case.starts_with("deposit") {
                        assert_eq!(
                            infos[7].lamports(),
                            1_000 + u64::from(case == "trader_balance")
                        );
                    }
                });
            }
        }
    }

    #[test]
    fn buy_settlement_commit_borrow_failure_leaves_all_accounting_unwritten() {
        for blocked in [0, 5, 6] {
            with_settlement(LEGACY_TOKEN_PROGRAM, |infos, request, rent| {
                let before: Vec<_> = [0, 5, 6]
                    .iter()
                    .map(|index| infos[*index].try_borrow_data().unwrap().to_vec())
                    .collect();
                let held = infos[blocked].try_borrow_data().unwrap();
                let mut calls = 0;
                let result = settle_buy_with(
                    &request.engine_program,
                    accounts(infos),
                    &infos[5..6],
                    &request,
                    || Ok(rent),
                    |instruction, cpi_infos, seeds| {
                        calls += 1;
                        simulate_cpi(instruction, cpi_infos, seeds)
                    },
                );
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                assert_eq!(calls, 2);
                drop(held);
                for (index, data) in [0, 5, 6].iter().zip(before) {
                    assert_eq!(&**infos[*index].try_borrow_data().unwrap(), data);
                }
                assert_eq!(infos[7].lamports(), 1_031);
            });
        }
    }

    #[test]
    fn buy_settlement_commits_ordered_transfers_bins_fees_and_preserves_surplus() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for scenario in ["normal", "multi_bin", "zero_refund"] {
                with_settlement(program, |infos, mut request, rent| {
                    let mut initial = crate::load_engine_pool(
                        &infos[0],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap();
                    let mut page: BinArray =
                        decode_runtime_account(&infos[5], infos[5].key, &request.engine_program)
                            .unwrap();
                    if scenario == "multi_bin" {
                        page.bins[1].tokens_remaining = 1;
                        initial.outstanding_settled_tokens = 101;
                        initial.initial_spendable_inventory = 201;
                        infos[5]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&page).unwrap());
                    }
                    if scenario == "zero_refund" {
                        initial.creator_swap_fee_bps = 2_000;
                        request.effective_fee_bps = 2_000;
                        request.maximum_swap_fee_bps = 2_000;
                        request.gor_input = 1_152;
                    }
                    infos[0]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&encode_account(&initial).unwrap());
                    let expected = crate::bin_pages::load_buy_bins(
                        &infos[0],
                        &infos[5..6],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap()
                    .plan_with_fee(request.gor_input, request.effective_fee_bps)
                    .unwrap();
                    let mut expected_pool =
                        prepare_outbound_token_settlement(&initial, expected.gross_tokens).unwrap();
                    expected_pool.principal_gor_reserve = expected.principal_gor_reserve;
                    expected_pool.unclaimed_creator_fees += expected.amounts.engine_fee;
                    expected_pool.cumulative_creator_fees_accrued = u64::MAX;
                    expected_pool.active_bin = u32::from(expected.next_active_bin);
                    for change in &expected.changes {
                        let bin = &mut page.bins[usize::from(change.after.index)];
                        bin.tokens_remaining = change.after.tokens_remaining;
                        bin.gor_locked = change.after.gor_locked;
                    }
                    let before_pool = infos[0].try_borrow_data().unwrap().to_vec();
                    let before_gor = infos[6].lamports();
                    let mut calls = Vec::new();
                    let settled = settle_buy_with(
                        &request.engine_program,
                        accounts(infos),
                        &infos[5..6],
                        &request,
                        || Ok(rent.clone()),
                        |instruction, cpi_infos, seeds| {
                            assert_eq!(&**infos[0].try_borrow_data().unwrap(), before_pool);
                            if instruction.program_id == system_program::ID {
                                assert!(calls.is_empty());
                                assert_eq!(infos[7].lamports(), 2_000);
                            } else {
                                assert_eq!(calls, [system_program::ID]);
                                assert_eq!(infos[7].lamports(), 2_000 - request.gor_input);
                                assert_eq!(infos[6].lamports(), before_gor + request.gor_input);
                            }
                            calls.push(instruction.program_id);
                            simulate_cpi(instruction, cpi_infos, seeds)
                        },
                    )
                    .unwrap();
                    assert_eq!(calls, [system_program::ID, program]);
                    assert_eq!(settled.plan, expected);
                    assert_eq!(settled.gross_gor_transferred, request.gor_input);
                    assert_eq!(
                        settled.tokens,
                        TokenTransferAmounts {
                            gross: expected.gross_tokens,
                            net: expected.gross_tokens,
                            withheld: 0
                        }
                    );
                    assert_eq!(
                        settled.trader_lamports,
                        2_000 - expected.amounts.consumed_gor_input
                    );
                    assert_eq!(
                        settled.gor_vault_lamports,
                        before_gor + expected.amounts.consumed_gor_input
                    );
                    assert_eq!(
                        &**infos[0].try_borrow_data().unwrap(),
                        encode_account(&expected_pool).unwrap()
                    );
                    assert_eq!(
                        &**infos[5].try_borrow_data().unwrap(),
                        encode_account(&page).unwrap()
                    );
                    let gor = load_gor_vault_with_rent(
                        &infos[0],
                        &infos[6],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        || Ok(rent),
                    )
                    .unwrap();
                    let tokens = crate::token_vault::load_token_vault(
                        &infos[0],
                        &infos[1],
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        &infos[2],
                    )
                    .unwrap();
                    assert_eq!(gor.pool, expected_pool);
                    assert_eq!(gor.unsolicited_surplus, 7);
                    assert_eq!(tokens.unsolicited_surplus, 7);
                    assert_eq!(
                        gor.vault.accounted_creator_fees,
                        expected_pool.unclaimed_creator_fees
                    );
                    assert_eq!(
                        gor.vault.accounted_principal_gor,
                        expected_pool.principal_gor_reserve
                    );
                    assert_eq!(
                        Account::unpack(&infos[3].try_borrow_data().unwrap()[..Account::LEN])
                            .unwrap()
                            .amount,
                        10 + expected.gross_tokens
                    );
                    if scenario == "normal" {
                        assert_eq!(settled.pre_fee_price, 24_615_384_615);
                        assert_eq!(settled.effective_price, 24_846_153_846);
                        assert_eq!(settled.plan.amounts.refunded_gor_input, 31);
                    } else if scenario == "multi_bin" {
                        assert_eq!(settled.plan.changes.len(), 2);
                        assert_eq!(settled.plan.next_active_bin, 2);
                    } else {
                        assert_eq!(settled.plan.amounts.refunded_gor_input, 0);
                    }
                });
            }
        }
    }
}
