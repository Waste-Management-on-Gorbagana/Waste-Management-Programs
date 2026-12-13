use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use sovereign_engine_math::SellPlan;
use sovereign_protocol_abi::{
    accounts::{EnginePool, VaultState},
    encode_account,
};

use crate::{
    load_gor_vault_with_rent, sysvars,
    token_transfer::{
        prepare_inbound_token_settlement, transfer_planned_sell_preflight_with, PlannedSellRequest,
        WalletToVaultAccounts,
    },
    transfer_fee::TokenTransferAmounts,
    RuntimeError,
};

pub struct SellSettlementAccounts<'borrow, 'info, 'gor> {
    pub inbound: WalletToVaultAccounts<'borrow, 'info>,
    pub gor_vault: &'borrow AccountInfo<'gor>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SettledSell {
    pub plan: SellPlan,
    pub tokens: TokenTransferAmounts,
    pub gross_untransferred: u64,
    pub gor_vault_lamports: u64,
    pub trader_lamports: u64,
}

struct AccountWrite {
    before: Vec<u8>,
    after: Vec<u8>,
}

struct PreparedSell {
    pool: AccountWrite,
    gor_vault: AccountWrite,
    pages: Vec<AccountWrite>,
    token_pool: EnginePool,
    gor_before: u64,
    gor_after: u64,
    trader_before: u64,
    trader_after: u64,
}

struct SellPreparationAccounts<'borrow, 'info, 'gor> {
    pool: &'borrow AccountInfo<'info>,
    trader: &'borrow AccountInfo<'info>,
    gor_vault: &'borrow AccountInfo<'gor>,
}

pub fn settle_engine_sell(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SettledSell, RuntimeError> {
    let (settled, returned) = settle_engine_sell_with(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
        sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )?;
    solana_cpi::set_return_data(&returned);
    Ok(settled)
}

fn settle_engine_sell_with(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<(SettledSell, Vec<u8>), RuntimeError> {
    let request = prepare_engine_sell(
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
    let mut observed_rent = None;
    let settled = settle_sell_with(
        executing_program,
        SellSettlementAccounts {
            inbound: WalletToVaultAccounts {
                pool: &accounts[1],
                transfer: crate::token_transfer::WalletTransferAccounts {
                    authority: &accounts[2],
                    mint: &accounts[3],
                    destination: &accounts[5],
                    source: &accounts[6],
                    token_program: &accounts[7],
                },
            },
            gor_vault: &accounts[4],
        },
        &accounts[9..],
        &request,
        || {
            let rent = read_rent()?;
            observed_rent = Some(rent.clone());
            Ok(rent)
        },
        invoke,
    )
    .map_err(|error| match error {
        RuntimeError::Math(sovereign_engine_math::MathError::SellNoFill) => {
            RuntimeError::Engine(sovereign_protocol_abi::errors::EngineError::SellNoFill)
        }
        RuntimeError::Math(sovereign_engine_math::MathError::PriceBelowFloor) => {
            RuntimeError::Engine(sovereign_protocol_abi::errors::EngineError::PriceBelowFloor)
        }
        other => other,
    })?;
    let rent = observed_rent.ok_or(RuntimeError::BinAccountingMismatch)?;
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
    let returned = encode_sell_return(&request, &settled, before.active_bin, &gor, &tokens)?;
    Ok((settled, returned))
}

#[inline(never)]
fn encode_sell_return(
    request: &PlannedSellRequest,
    settled: &SettledSell,
    start_bin: u32,
    gor: &crate::LoadedGorVault,
    tokens: &crate::token_vault::LoadedTokenVault,
) -> Result<Vec<u8>, RuntimeError> {
    use sovereign_protocol_abi::return_data::{
        encode_engine_return, reconcile_live_snapshot, EngineStateSnapshot, ObservedVaultBalances,
        Sell,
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
    let payload = Sell {
        requested_gross_tokens: request.gross_limit,
        gross_tokens_debited: settled.tokens.gross,
        token_transfer_fee: settled.tokens.withheld,
        net_tokens_credited: settled.tokens.net,
        gross_tokens_untransferred: settled.gross_untransferred,
        fee_epoch: request.quote.epoch,
        fee_bps: request.quote.basis_points,
        maximum_fee: request.quote.maximum_fee,
        gross_gor_payout: settled.plan.gross_gor_payout,
        engine_fee: settled.plan.amounts.engine_fee,
        net_gor_received: settled.plan.amounts.net_gor_output,
        pre_fee_price: sovereign_engine_math::price(
            u128::from(settled.plan.gross_gor_payout),
            settled.tokens.net,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        effective_price: sovereign_engine_math::price(
            u128::from(settled.plan.amounts.net_gor_output),
            settled.tokens.gross,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        start_bin,
        end_bin: pool.active_bin,
        start_page: start_bin / 128,
        end_page: pool.active_bin / 128,
        is_partial: settled.tokens.gross < request.gross_limit,
        snapshot,
    };
    encode_engine_return(
        &request.sovereign.to_bytes(),
        &gor.vault.engine_pool,
        &payload,
    )
    .map_err(RuntimeError::Return)
}

#[inline(never)]
fn prepare_engine_sell(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PlannedSellRequest, RuntimeError> {
    use sovereign_protocol_abi::{accounts::Lifecycle, instructions::EngineInstruction};
    let instruction = crate::decode_engine_instruction(executing_program, expected_engine, data)?;
    let EngineInstruction::Sell {
        token_input,
        min_gor_out,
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
    if token_input == 0 {
        return Err(RuntimeError::Engine(
            sovereign_protocol_abi::errors::EngineError::SellZeroInput,
        ));
    }
    Ok(PlannedSellRequest {
        engine_program: *expected_engine,
        coordinator_program: *expected_coordinator,
        sovereign: *accounts[0].key,
        source: crate::token_vault::ExpectedWalletTokenAccount {
            address: *accounts[6].key,
            mint: Pubkey::new_from_array(sovereign.token_mint),
            authority: *accounts[2].key,
            token_program: Pubkey::new_from_array(sovereign.token_program),
            kind: crate::token_vault::WalletTokenAccountKind::Trader,
        },
        gross_limit: token_input,
        minimum_gor_output: min_gor_out,
        effective_fee_bps,
        maximum_swap_fee_bps: effective_fee_bps,
        quote: transfer_fee_quote,
    })
}

pub fn settle_sell(
    executing_program: &Pubkey,
    accounts: SellSettlementAccounts<'_, '_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
) -> Result<SettledSell, RuntimeError> {
    settle_sell_with(
        executing_program,
        accounts,
        pages,
        request,
        sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

#[inline(never)]
fn settle_sell_with(
    executing_program: &Pubkey,
    accounts: SellSettlementAccounts<'_, '_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<SettledSell, RuntimeError> {
    let pool_account = accounts.inbound.pool;
    let trader = accounts.inbound.transfer.authority;
    let gor_account = accounts.gor_vault;
    if !pool_account.is_writable || !gor_account.is_writable || !trader.is_writable {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    let other_keys = [
        pool_account.key,
        trader.key,
        accounts.inbound.transfer.source.key,
        accounts.inbound.transfer.destination.key,
        accounts.inbound.transfer.mint.key,
        accounts.inbound.transfer.token_program.key,
    ];
    if other_keys.contains(&gor_account.key) || pages.iter().any(|page| page.key == gor_account.key)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut prepared = None;
    let mut verified = transfer_planned_sell_preflight_with(
        executing_program,
        accounts.inbound,
        pages,
        request,
        |pool, plan| {
            prepare_sell_settlement(
                SellPreparationAccounts {
                    pool: pool_account,
                    trader,
                    gor_vault: gor_account,
                },
                pages,
                request,
                pool,
                plan,
                read_rent,
                &mut prepared,
            )
        },
        invoke,
    );
    if let Err(error) = verified {
        return Err(error);
    }
    let prepared = prepared
        .as_ref()
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    commit_sell_settlement(
        pool_account,
        gor_account,
        trader,
        pages,
        request,
        prepared,
        &mut verified,
    )
}

#[inline(never)]
fn prepare_sell_settlement(
    accounts: SellPreparationAccounts<'_, '_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
    pool: &EnginePool,
    plan: &SellPlan,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    prepared: &mut Option<PreparedSell>,
) -> Result<(), RuntimeError> {
    let pool_account = accounts.pool;
    let trader = accounts.trader;
    let gor_account = accounts.gor_vault;
    let loaded = load_gor_vault_with_rent(
        pool_account,
        gor_account,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        read_rent,
    )?;
    if loaded.pool != *pool || loaded.vault.vault_state != VaultState::Active {
        return Err(RuntimeError::AccountRelationship);
    }
    let token_pool = prepare_inbound_token_settlement(pool, plan.net_tokens)?;
    let mut next = token_pool.clone();
    next.principal_gor_reserve = pool
        .principal_gor_reserve
        .checked_sub(plan.gross_gor_payout)
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    next.unclaimed_creator_fees = pool
        .unclaimed_creator_fees
        .checked_add(plan.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    next.cumulative_creator_fees_accrued = pool
        .cumulative_creator_fees_accrued
        .saturating_add(plan.amounts.engine_fee);
    next.active_bin = u32::from(
        plan.next_active_bin
            .ok_or(RuntimeError::SellCursorUnresolved)?,
    );
    let mut vault = loaded.vault;
    vault.accounted_principal_gor = next.principal_gor_reserve;
    vault.accounted_creator_fees = next.unclaimed_creator_fees;
    let gor_after = loaded
        .lamports
        .checked_sub(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let trader_before = trader.try_lamports().map_err(RuntimeError::Program)?;
    let trader_after = trader_before
        .checked_add(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let expected_gor = loaded
        .rent_exempt_minimum
        .checked_add(next.principal_gor_reserve)
        .and_then(|value| value.checked_add(next.unclaimed_creator_fees))
        .and_then(|value| value.checked_add(loaded.unsolicited_surplus))
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    if gor_after != expected_gor {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    let mut writes = Vec::with_capacity(pages.len());
    let mut applied = 0;
    let mut changes = plan.changes.iter().peekable();
    for account in pages {
        let mut page =
            crate::decode_runtime_bin_array_buffer(account, account.key, &request.engine_program)?;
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
        writes.push(AccountWrite {
            before: account
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .to_vec(),
            after: page.into_bytes(),
        });
    }
    if applied != plan.changes.len() {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    *prepared = Some(PreparedSell {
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
        gor_before: loaded.lamports,
        gor_after,
        trader_before,
        trader_after,
    });
    Ok(())
}

#[inline(never)]
fn commit_sell_settlement(
    pool_account: &AccountInfo<'_>,
    gor_account: &AccountInfo<'_>,
    trader: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
    prepared: &PreparedSell,
    verified: &mut Result<crate::token_transfer::VerifiedSellTransfer, RuntimeError>,
) -> Result<SettledSell, RuntimeError> {
    let verified = core::mem::replace(verified, Err(RuntimeError::BinAccountingMismatch))?;
    let (plan, tokens) = verified.into_parts();
    let gross_untransferred = tokens.gross_untransferred();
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
    let mut gor_balance = gor_account
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    let mut trader_balance = trader
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)?;
    if &**pool_data != prepared.pool.before.as_slice()
        || &**gor_data != prepared.gor_vault.before.as_slice()
        || **gor_balance != prepared.gor_before
        || **trader_balance != prepared.trader_before
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for (data, write) in page_data.iter().zip(&prepared.pages) {
        if &***data != write.before.as_slice() {
            return Err(RuntimeError::BinAccountingMismatch);
        }
    }
    pool_data.copy_from_slice(&prepared.pool.after);
    gor_data.copy_from_slice(&prepared.gor_vault.after);
    for (data, write) in page_data.iter_mut().zip(&prepared.pages) {
        data.copy_from_slice(&write.after);
    }
    **gor_balance = prepared.gor_after;
    **trader_balance = prepared.trader_after;
    Ok(SettledSell {
        plan,
        tokens: amounts,
        gross_untransferred,
        gor_vault_lamports: prepared.gor_after,
        trader_lamports: prepared.trader_after,
    })
}

#[cfg(test)]
use crate::decode_runtime_account;
#[cfg(test)]
use sovereign_protocol_abi::accounts::BinArray;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        load_engine_pool,
        token_transfer::{
            tests::{set_token_amount, with_planned_sell},
            WalletTransferAccounts,
        },
    };
    use sovereign_protocol_abi::{
        accounts::GorVault,
        pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        AccountLayout,
    };

    pub(crate) fn simulate_no_fee_engine_sell(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        coordinator: &Pubkey,
    ) -> Result<sovereign_protocol_abi::return_data::Sell, RuntimeError> {
        let mut inner = infos[..instruction.accounts.len()].to_vec();
        for (account, meta) in inner.iter_mut().zip(&instruction.accounts) {
            assert_eq!(*account.key, meta.pubkey);
            account.is_signer = meta.is_signer;
            account.is_writable = meta.is_writable;
        }
        let (_, data) = settle_engine_sell_with(
            &instruction.program_id,
            &instruction.program_id,
            coordinator,
            &inner,
            &instruction.data,
            || Ok(Rent::default()),
            |transfer, accounts| {
                if transfer.program_id == TOKEN_2022_PROGRAM {
                    return spl_token_2022::processor::Processor::process(
                        &transfer.program_id,
                        accounts,
                        &transfer.data,
                    );
                }
                let spl_token_2022::instruction::TokenInstruction::TransferChecked {
                    amount, ..
                } = spl_token_2022::instruction::TokenInstruction::unpack(&transfer.data)?
                else {
                    return Err(ProgramError::InvalidInstructionData);
                };
                {
                    use solana_program_pack::Pack;
                    let mut data = accounts[0].try_borrow_mut_data()?;
                    let mut token = spl_token_2022::state::Account::unpack(&data)?;
                    if token.delegate == Some(*accounts[3].key).into() {
                        token.delegated_amount = token
                            .delegated_amount
                            .checked_sub(amount)
                            .ok_or(ProgramError::InsufficientFunds)?;
                        if token.delegated_amount == 0 {
                            token.delegate = None.into();
                        }
                        spl_token_2022::state::Account::pack(token, &mut data)?;
                    }
                }
                use solana_program_pack::Pack;
                let source =
                    spl_token_2022::state::Account::unpack(&accounts[0].try_borrow_data()?)?;
                let destination =
                    spl_token_2022::state::Account::unpack(&accounts[2].try_borrow_data()?)?;
                set_token_amount(
                    &accounts[0],
                    source
                        .amount
                        .checked_sub(amount)
                        .ok_or(ProgramError::InsufficientFunds)?,
                )?;
                set_token_amount(
                    &accounts[2],
                    destination
                        .amount
                        .checked_add(amount)
                        .ok_or(ProgramError::ArithmeticOverflow)?,
                )
            },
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

    fn with_settlement(
        program: Pubkey,
        test: impl FnOnce(
            SellSettlementAccounts<'_, '_, '_>,
            &AccountInfo<'_>,
            PlannedSellRequest,
            Rent,
        ),
    ) {
        with_planned_sell(program, "normal", |inbound, page, request| {
            let mut pool = load_engine_pool(
                inbound.pool,
                &request.engine_program,
                &request.coordinator_program,
                &request.sovereign,
            )
            .unwrap();
            pool.unclaimed_creator_fees = 100;
            pool.cumulative_creator_fees_accrued = u64::MAX - 1;
            pool.cumulative_net_sell_token_credits = u64::MAX - 1;
            inbound
                .pool
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&pool).unwrap());
            let vault = GorVault {
                account_version: 1,
                bump: pool.gor_vault_bump,
                vault_state: VaultState::Active,
                sovereign: pool.sovereign,
                engine_pool: inbound.pool.key.to_bytes(),
                rent_refund_recipient: [9; 32],
                accounted_principal_gor: pool.principal_gor_reserve,
                accounted_creator_fees: pool.unclaimed_creator_fees,
            };
            let key = Pubkey::new_from_array(pool.gor_vault);
            let mut data = encode_account(&vault).unwrap();
            let rent = Rent::default();
            let mut balance = rent.minimum_balance(GorVault::LEN) + 1_607;
            let engine = request.engine_program;
            let gor = AccountInfo::new(
                &key,
                false,
                true,
                &mut balance,
                &mut data,
                &engine,
                false,
                0,
            );
            let mut trader = inbound.transfer.authority.clone();
            trader.is_writable = true;
            test(
                SellSettlementAccounts {
                    inbound: WalletToVaultAccounts {
                        pool: inbound.pool,
                        transfer: WalletTransferAccounts {
                            authority: &trader,
                            ..inbound.transfer
                        },
                    },
                    gor_vault: &gor,
                },
                page,
                request,
                rent,
            );
        });
    }

    #[test]
    fn sell_settlement_commits_tokens_gor_fees_bins_and_preserves_surplus() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for gross_limit in [1, 9] {
                with_settlement(program, |accounts, page, mut request, rent| {
                    request.gross_limit = gross_limit;
                    request.minimum_gor_output = if gross_limit == 1 { 495 } else { 1_485 };
                    let net = gross_limit.min(3);
                    let gross_gor = net * 500;
                    let fee = gross_gor / 100;
                    let pool_account = accounts.inbound.pool.clone();
                    let token_vault = accounts.inbound.transfer.destination.clone();
                    let token_source = accounts.inbound.transfer.source.clone();
                    let token_program = accounts.inbound.transfer.token_program.clone();
                    let mint = accounts.inbound.transfer.mint.clone();
                    let gor = accounts.gor_vault.clone();
                    let trader = accounts.inbound.transfer.authority.clone();
                    let before_trader = trader.try_lamports().unwrap();
                    let mut expected_pool = load_engine_pool(
                        &pool_account,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap();
                    let mut expected_page: BinArray =
                        decode_runtime_account(page, page.key, &request.engine_program).unwrap();
                    let rent_minimum = rent.minimum_balance(GorVault::LEN);
                    let result = settle_sell_with(
                        &request.engine_program,
                        accounts,
                        core::slice::from_ref(page),
                        &request,
                        || Ok(rent.clone()),
                        |_, infos| {
                            set_token_amount(&infos[0], 10 - net)?;
                            set_token_amount(&infos[2], 107 + net)
                        },
                    )
                    .unwrap();
                    assert_eq!(result.tokens.net, net);
                    assert_eq!(result.gross_untransferred, gross_limit - net);
                    assert_eq!(
                        trader.try_lamports().unwrap(),
                        before_trader + gross_gor - fee
                    );
                    assert_eq!(result.trader_lamports, trader.try_lamports().unwrap());
                    expected_pool.spendable_token_reserve += net;
                    expected_pool.outstanding_settled_tokens -= net;
                    expected_pool.principal_gor_reserve -= gross_gor;
                    expected_pool.unclaimed_creator_fees += fee;
                    expected_pool.cumulative_creator_fees_accrued = u64::MAX;
                    expected_pool.cumulative_net_sell_token_credits = u64::MAX;
                    expected_pool.active_bin = 0;
                    assert_eq!(
                        load_engine_pool(
                            &pool_account,
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign
                        )
                        .unwrap(),
                        expected_pool
                    );
                    for change in &result.plan.changes {
                        let bin = &mut expected_page.bins[usize::from(change.before.index)];
                        bin.tokens_remaining = change.after.tokens_remaining;
                        bin.gor_locked = change.after.gor_locked;
                    }
                    assert_eq!(
                        &**page.try_borrow_data().unwrap(),
                        encode_account(&expected_page).unwrap()
                    );
                    let settled_gor = load_gor_vault_with_rent(
                        &pool_account,
                        &gor,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        || Ok(rent),
                    )
                    .unwrap();
                    assert_eq!(settled_gor.unsolicited_surplus, 7);
                    assert_eq!(settled_gor.lamports, rent_minimum + 1_607 - gross_gor + fee);
                    assert_eq!(result.gor_vault_lamports, settled_gor.lamports);
                    let settled_tokens = crate::token_vault::load_token_vault(
                        &pool_account,
                        &token_vault,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        &mint,
                    )
                    .unwrap();
                    assert_eq!(settled_tokens.unsolicited_surplus, 7);
                    use sovereign_protocol_abi::return_data::{
                        decode_engine_return, reconcile_live_snapshot, ObservedVaultBalances,
                        RuntimeReturn, Sell,
                    };
                    let returned =
                        encode_sell_return(&request, &result, 1, &settled_gor, &settled_tokens)
                            .unwrap();
                    let decode = |data: &[u8]| {
                        decode_engine_return::<Sell>(
                            Some(RuntimeReturn {
                                program: &request.engine_program.to_bytes(),
                                data,
                            }),
                            &request.engine_program.to_bytes(),
                            &request.sovereign.to_bytes(),
                            &pool_account.key.to_bytes(),
                        )
                        .unwrap()
                    };
                    let payload = decode(&returned);
                    assert_eq!(payload.is_partial, gross_limit > net);
                    assert_eq!(
                        payload.requested_gross_tokens,
                        payload.gross_tokens_debited + payload.gross_tokens_untransferred
                    );
                    assert_eq!(
                        payload.net_tokens_credited,
                        payload.gross_tokens_debited - payload.token_transfer_fee
                    );
                    assert_eq!(payload.pre_fee_price, 500_000_000_000);
                    assert_eq!(payload.effective_price, 495_000_000_000);
                    assert_eq!(
                        (payload.start_bin, payload.end_bin),
                        (1, expected_pool.active_bin)
                    );
                    reconcile_live_snapshot(
                        &payload.snapshot,
                        &expected_pool,
                        &settled_gor.vault,
                        ObservedVaultBalances {
                            gor_lamports: gor.try_lamports().unwrap(),
                            gor_rent_exempt_minimum: rent_minimum,
                            spendable_tokens: 107 + net,
                            withheld_tokens: 0,
                        },
                    )
                    .unwrap();
                    let mut mismatched = settled_tokens.clone();
                    mismatched.pool.principal_gor_reserve += 1;
                    assert_eq!(
                        encode_sell_return(&request, &result, 1, &settled_gor, &mismatched),
                        Err(RuntimeError::TokenSettlementMismatch)
                    );
                    let mut insolvent = settled_gor.clone();
                    insolvent.lamports = rent_minimum - 1;
                    insolvent.transferable_lamports = 0;
                    let insolvent_result = SettledSell {
                        plan: result.plan.clone(),
                        gor_vault_lamports: insolvent.lamports,
                        ..result
                    };
                    assert_eq!(
                        encode_sell_return(
                            &request,
                            &insolvent_result,
                            1,
                            &insolvent,
                            &settled_tokens
                        ),
                        Err(RuntimeError::Return(
                            sovereign_protocol_abi::return_data::ReturnError::VaultBalanceMismatch
                        ))
                    );
                    crate::bin_pages::load_sell_bins(
                        &pool_account,
                        core::slice::from_ref(page),
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                    )
                    .unwrap();
                    if net == 3 {
                        let replay = settle_sell_with(
                            &request.engine_program,
                            SellSettlementAccounts {
                                inbound: WalletToVaultAccounts {
                                    pool: &pool_account,
                                    transfer: WalletTransferAccounts {
                                        source: &token_source,
                                        destination: &token_vault,
                                        mint: &mint,
                                        authority: &trader,
                                        token_program: &token_program,
                                    },
                                },
                                gor_vault: &gor,
                            },
                            core::slice::from_ref(page),
                            &request,
                            || panic!("empty exposure must fail before rent"),
                            |_, _| panic!("empty exposure must not transfer"),
                        );
                        assert_eq!(
                            replay,
                            Err(RuntimeError::Math(
                                sovereign_engine_math::MathError::SellNoFill
                            ))
                        );
                        assert_eq!(gor.try_lamports().unwrap(), result.gor_vault_lamports);
                        assert_eq!(trader.try_lamports().unwrap(), result.trader_lamports);
                    }
                    let mut fee_tokens = settled_tokens.clone();
                    fee_tokens.balances.withheld_tokens = 11;
                    let fee_result = SettledSell {
                        plan: result.plan.clone(),
                        tokens: TokenTransferAmounts {
                            gross: net + 1,
                            withheld: 1,
                            net,
                        },
                        gross_untransferred: 0,
                        ..result
                    };
                    request.gross_limit = net + 1;
                    request.quote = sovereign_protocol_abi::instructions::TransferFeeQuote {
                        epoch: 42,
                        basis_points: 100,
                        maximum_fee: 1,
                    };
                    let fee_return =
                        encode_sell_return(&request, &fee_result, 128, &settled_gor, &fee_tokens)
                            .unwrap();
                    let fee_payload = decode(&fee_return);
                    assert_eq!(
                        (
                            fee_payload.fee_epoch,
                            fee_payload.fee_bps,
                            fee_payload.maximum_fee
                        ),
                        (42, 100, 1)
                    );
                    assert_eq!(fee_payload.token_transfer_fee, 1);
                    assert_eq!(fee_payload.snapshot.token_vault_withheld_amount, 11);
                    assert_eq!(fee_payload.pre_fee_price, 500_000_000_000);
                    assert_eq!(
                        fee_payload.effective_price,
                        (gross_gor - fee) * 1_000_000_000 / (net + 1)
                    );
                    assert!(!fee_payload.is_partial);
                    assert_eq!((fee_payload.start_page, fee_payload.end_page), (1, 0));
                });
            }
        }
    }

    #[test]
    fn engine_sell_adapter_authenticates_before_cpi_and_uses_effective_fee() {
        use sovereign_protocol_abi::{
            accounts::{Lifecycle, Sovereign},
            discriminator,
            instructions::EngineInstruction,
            pda::CoordinatorPda,
        };
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_settlement(program, |accounts, page, request, rent| {
                let pool = load_engine_pool(
                    accounts.inbound.pool,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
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
                sovereign.engine_pool = accounts.inbound.pool.key.to_bytes();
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
                for account in [
                    accounts.inbound.pool,
                    accounts.inbound.transfer.authority,
                    accounts.inbound.transfer.mint,
                ] {
                    snapshots.push((
                        *account.key,
                        *account.owner,
                        account.is_signer,
                        account.is_writable,
                        account.executable,
                        account.try_lamports().unwrap(),
                        account.try_borrow_data().unwrap().to_vec(),
                    ));
                }
                let gor = accounts.gor_vault;
                snapshots.push((
                    *gor.key,
                    *gor.owner,
                    gor.is_signer,
                    gor.is_writable,
                    gor.executable,
                    gor.try_lamports().unwrap(),
                    gor.try_borrow_data().unwrap().to_vec(),
                ));
                for account in [
                    accounts.inbound.transfer.destination,
                    accounts.inbound.transfer.source,
                    accounts.inbound.transfer.token_program,
                ] {
                    snapshots.push((
                        *account.key,
                        *account.owner,
                        account.is_signer,
                        account.is_writable,
                        account.executable,
                        account.try_lamports().unwrap(),
                        account.try_borrow_data().unwrap().to_vec(),
                    ));
                }
                snapshots.push((
                    Pubkey::default(),
                    Pubkey::new_from_array([33; 32]),
                    false,
                    false,
                    true,
                    1,
                    alloc::vec![],
                ));
                snapshots.push((
                    *page.key,
                    *page.owner,
                    page.is_signer,
                    page.is_writable,
                    page.executable,
                    page.try_lamports().unwrap(),
                    page.try_borrow_data().unwrap().to_vec(),
                ));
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
                let wire = EngineInstruction::Sell {
                    token_input: 9,
                    min_gor_out: 1_493,
                    effective_fee_bps: 50,
                    transfer_fee_quote: request.quote,
                }
                .encode()
                .unwrap();
                let wrong = Pubkey::new_from_array([77; 32]);
                for case in [
                    "unsigned",
                    "owner",
                    "system",
                    "escalation",
                    "alias",
                    "closed",
                    "paused",
                    "count",
                    "program",
                    "operation",
                    "fee",
                    "zero_fee",
                    "fee_step",
                ] {
                    let mut changed = infos.clone();
                    let mut payload = wire.clone();
                    match case {
                        "unsigned" => changed[0].is_signer = false,
                        "owner" => changed[0].owner = &wrong,
                        "system" => changed[8].key = &wrong,
                        "escalation" => changed[3].is_writable = true,
                        "alias" => changed[6] = changed[2].clone(),
                        "closed" | "paused" => {
                            let mut state = sovereign.clone();
                            state.lifecycle = if case == "closed" {
                                Lifecycle::Closed
                            } else {
                                Lifecycle::Paused
                            };
                            changed[0]
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(&encode_account(&state).unwrap());
                        }
                        "count" => changed.truncate(8),
                        "operation" => {
                            payload = EngineInstruction::ClaimCreatorFees {}.encode().unwrap()
                        }
                        "fee" | "zero_fee" | "fee_step" => {
                            payload = EngineInstruction::Sell {
                                token_input: 9,
                                min_gor_out: 0,
                                effective_fee_bps: match case {
                                    "fee" => 110,
                                    "zero_fee" => 0,
                                    _ => 15,
                                },
                                transfer_fee_quote: request.quote,
                            }
                            .encode()
                            .unwrap()
                        }
                        _ => (),
                    }
                    let before: Vec<_> = changed
                        .iter()
                        .map(|account| {
                            (
                                account.try_lamports().unwrap(),
                                account.try_borrow_data().unwrap().to_vec(),
                            )
                        })
                        .collect();
                    let result = settle_engine_sell_with(
                        if case == "program" {
                            &wrong
                        } else {
                            &request.engine_program
                        },
                        &request.engine_program,
                        &request.coordinator_program,
                        &changed,
                        &payload,
                        || panic!("{case} must fail before rent"),
                        |_, _| panic!("{case} must fail before token CPI"),
                    );
                    assert!(result.is_err(), "{case}");
                    for (account, (balance, data)) in changed.iter().zip(before) {
                        assert_eq!(account.try_lamports().unwrap(), balance);
                        assert_eq!(&**account.try_borrow_data().unwrap(), data);
                    }
                    infos[0]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&encode_account(&sovereign).unwrap());
                }
                assert_eq!(
                    settle_engine_sell(
                        &request.engine_program,
                        &request.engine_program,
                        &request.coordinator_program,
                        &infos,
                        &wire
                    ),
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                );
                let (result, returned) = settle_engine_sell_with(
                    &request.engine_program,
                    &request.engine_program,
                    &request.coordinator_program,
                    &infos,
                    &wire,
                    || Ok(rent),
                    |_, transfer| {
                        set_token_amount(&transfer[0], 7)?;
                        set_token_amount(&transfer[2], 110)
                    },
                )
                .unwrap();
                let payload = sovereign_protocol_abi::return_data::decode_engine_return::<
                    sovereign_protocol_abi::return_data::Sell,
                >(
                    Some(sovereign_protocol_abi::return_data::RuntimeReturn {
                        program: &request.engine_program.to_bytes(),
                        data: &returned,
                    }),
                    &request.engine_program.to_bytes(),
                    &request.sovereign.to_bytes(),
                    &infos[1].key.to_bytes(),
                )
                .unwrap();
                assert_eq!(returned.len(), 277);
                assert_eq!(payload.requested_gross_tokens, 9);
                assert_eq!(payload.gross_tokens_debited, 3);
                assert_eq!(payload.net_tokens_credited, 3);
                assert_eq!(payload.gross_tokens_untransferred, 6);
                assert_eq!(payload.token_transfer_fee, 0);
                assert_eq!(
                    (payload.fee_epoch, payload.fee_bps, payload.maximum_fee),
                    (0, 0, 0)
                );
                assert_eq!(
                    (
                        payload.gross_gor_payout,
                        payload.engine_fee,
                        payload.net_gor_received
                    ),
                    (1_500, 7, 1_493)
                );
                assert_eq!(
                    (
                        payload.start_bin,
                        payload.end_bin,
                        payload.start_page,
                        payload.end_page
                    ),
                    (1, 0, 0, 0)
                );
                assert!(payload.is_partial);
                assert_eq!(payload.snapshot.actual_gor_vault_balance, 114);
                assert_eq!(payload.snapshot.actual_spendable_token_vault_balance, 110);
                assert_eq!(payload.snapshot.token_vault_withheld_amount, 0);
                assert_eq!(result.plan.amounts.engine_fee, 7);
                assert_eq!(result.plan.amounts.net_gor_output, 1_493);
                assert_eq!(result.trader_lamports, 1_494);
                let after = load_engine_pool(
                    &infos[1],
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                assert_eq!(after.creator_swap_fee_bps, 100);
                assert_eq!(after.unclaimed_creator_fees, 107);
                assert_eq!(after.principal_gor_reserve, 0);
                assert_eq!(
                    &**infos[0].try_borrow_data().unwrap(),
                    encode_account(&sovereign).unwrap()
                );
            });
        }
    }

    #[test]
    fn public_sell_settlement_requires_runtime_rent_before_transferring_tokens() {
        with_settlement(LEGACY_TOKEN_PROGRAM, |accounts, page, request, _| {
            let source = accounts.inbound.transfer.source.clone();
            let token_before = source.try_borrow_data().unwrap().to_vec();
            let gor = accounts.gor_vault.clone();
            let gor_before = gor.try_lamports().unwrap();
            assert_eq!(
                settle_sell(
                    &request.engine_program,
                    accounts,
                    core::slice::from_ref(page),
                    &request
                ),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            assert_eq!(&**source.try_borrow_data().unwrap(), token_before);
            assert_eq!(gor.try_lamports().unwrap(), gor_before);
        });
    }

    #[test]
    fn sell_settlement_preflight_rejects_gor_failures_before_token_cpi() {
        for case in [
            "rent",
            "insolvent",
            "recipient_overflow",
            "readonly",
            "drained",
            "alias",
        ] {
            with_settlement(LEGACY_TOKEN_PROGRAM, |accounts, page, request, rent| {
                let mut gor = accounts.gor_vault.clone();
                match case {
                    "insolvent" => **gor.try_borrow_mut_lamports().unwrap() = 1,
                    "recipient_overflow" => {
                        **accounts
                            .inbound
                            .transfer
                            .authority
                            .try_borrow_mut_lamports()
                            .unwrap() = u64::MAX
                    }
                    "readonly" => gor.is_writable = false,
                    "drained" => {
                        let mut vault: GorVault =
                            decode_runtime_account(&gor, gor.key, &request.engine_program).unwrap();
                        vault.vault_state = VaultState::Drained;
                        gor.try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&encode_account(&vault).unwrap());
                    }
                    _ => (),
                }
                let before = gor.try_lamports().unwrap();
                let pool = accounts.inbound.pool.clone();
                let pool_before = pool.try_borrow_data().unwrap().to_vec();
                let result = if case == "alias" {
                    settle_sell_with(
                        &request.engine_program,
                        SellSettlementAccounts {
                            gor_vault: accounts.inbound.pool,
                            ..accounts
                        },
                        core::slice::from_ref(page),
                        &request,
                        || Ok(rent),
                        |_, _| panic!("alias must fail before CPI"),
                    )
                } else {
                    settle_sell_with(
                        &request.engine_program,
                        SellSettlementAccounts {
                            gor_vault: &gor,
                            ..accounts
                        },
                        core::slice::from_ref(page),
                        &request,
                        || {
                            if case == "rent" {
                                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                            } else {
                                Ok(rent)
                            }
                        },
                        |_, _| panic!("GOR preflight must precede token CPI"),
                    )
                };
                assert!(result.is_err(), "{case}");
                assert_eq!(gor.try_lamports().unwrap(), before);
                assert_eq!(&**pool.try_borrow_data().unwrap(), pool_before);
            });
        }
    }

    #[test]
    fn sell_settlement_does_not_partially_commit_when_verification_or_borrow_fails() {
        for case in [
            "cpi_error",
            "noop",
            "credit",
            "page_borrow",
            "recipient_borrow",
            "gor_mutation",
        ] {
            with_settlement(TOKEN_2022_PROGRAM, |accounts, page, request, rent| {
                let pool = accounts.inbound.pool.clone();
                let gor = accounts.gor_vault.clone();
                let trader = accounts.inbound.transfer.authority.clone();
                let pool_before = pool.try_borrow_data().unwrap().to_vec();
                let page_before = page.try_borrow_data().unwrap().to_vec();
                let gor_before = gor.try_borrow_data().unwrap().to_vec();
                let gor_balance = gor.try_lamports().unwrap();
                let trader_balance = trader.try_lamports().unwrap();
                let held_page = (case == "page_borrow").then(|| page.try_borrow_data().unwrap());
                let held_trader =
                    (case == "recipient_borrow").then(|| trader.try_borrow_lamports().unwrap());
                let result = settle_sell_with(
                    &request.engine_program,
                    accounts,
                    core::slice::from_ref(page),
                    &request,
                    || Ok(rent),
                    |_, infos| {
                        if case == "cpi_error" {
                            return Err(ProgramError::InsufficientFunds);
                        }
                        if case == "noop" {
                            return Ok(());
                        }
                        set_token_amount(&infos[0], 7)?;
                        set_token_amount(&infos[2], if case == "credit" { 111 } else { 110 })?;
                        if case == "gor_mutation" {
                            **gor.try_borrow_mut_lamports()? += 1;
                        }
                        Ok(())
                    },
                );
                assert!(result.is_err(), "{case}");
                drop(held_page);
                drop(held_trader);
                assert_eq!(&**pool.try_borrow_data().unwrap(), pool_before);
                assert_eq!(&**page.try_borrow_data().unwrap(), page_before);
                assert_eq!(&**gor.try_borrow_data().unwrap(), gor_before);
                assert_eq!(trader.try_lamports().unwrap(), trader_balance);
                assert_eq!(
                    gor.try_lamports().unwrap(),
                    gor_balance + u64::from(case == "gor_mutation")
                );
            });
        }
    }
}
