use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::instructions::{CoordinatorInstruction, EngineInstruction};

use crate::{
    coordinator_sell::{
        build_swap_instruction, prepare_swap_policy, update_expected_token, ExpectedAccount,
    },
    RuntimeError,
};

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Emit the canonical event and advance its sequence, or propagate an error for rollback"]
pub struct VerifiedCoordinatorBuy {
    returned: sovereign_protocol_abi::return_data::Buy,
    event: sovereign_protocol_abi::events::BuyExecuted,
    sovereign_before: Vec<u8>,
    coordinator: Pubkey,
}

impl VerifiedCoordinatorBuy {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::Buy {
        &self.returned
    }
}

pub fn execute_coordinator_buy_checked(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<VerifiedCoordinatorBuy, RuntimeError> {
    execute_coordinator_buy_with(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        crate::sysvars::read_rent,
        crate::cpi::invoke_engine_checked,
    )
}

pub fn execute_coordinator_buy(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<sovereign_protocol_abi::events::BuyExecuted, RuntimeError> {
    crate::swap_profile_checkpoint("swap.buy.start");
    let prepared = prepare_coordinator_buy(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
    )?;
    let clock = crate::sysvars::read_clock()?;
    crate::swap_profile_checkpoint("swap.buy.prepared");
    let verified = execute_coordinator_buy_prepared_with(
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        prepared,
        crate::sysvars::read_rent,
        crate::cpi::invoke_engine_checked,
    )?;
    complete_buy_event(
        executing_program,
        accounts,
        verified,
        &clock,
        |instruction, infos, seeds| {
            solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
        },
    )
}

pub fn process_buy_event_cpi(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        expected_coordinator,
        accounts,
    )?;
    sovereign_protocol_abi::events::BuyExecuted::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[inline(never)]
fn complete_buy_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    verified: VerifiedCoordinatorBuy,
    clock: &solana_sysvar::clock::Clock,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<sovereign_protocol_abi::events::BuyExecuted, RuntimeError> {
    use sovereign_protocol_abi::{
        account_metas::MetaError, accounts::Sovereign, errors::CoordinatorError,
        pda::CoordinatorPda,
    };
    if executing_program != &verified.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() < 13 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let authority = CoordinatorPda::EventAuthority
        .derive(&verified.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[2].key.to_bytes() != verified.event.header.sovereign
        || !accounts[2].is_writable
        || accounts[11].key.to_bytes() != authority.address
        || accounts[11].is_signer
        || accounts[11].is_writable
        || accounts[11].executable
        || accounts[12].key != &verified.coordinator
        || !accounts[12].executable
        || accounts[12].is_signer
        || accounts[12].is_writable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let current: Sovereign =
        crate::decode_runtime_account(&accounts[2], accounts[2].key, &verified.coordinator)?;
    if &**accounts[2]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != verified.sovereign_before.as_slice()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut next = current;
    next.event_sequence = next
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            CoordinatorError::EventSequenceOverflow,
        ))?;
    let mut event = verified.event;
    event.header.sequence = next.event_sequence;
    event.header.slot = clock.slot;
    event.header.unix_timestamp = clock.unix_timestamp;
    let instruction = Instruction {
        program_id: verified.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[11].key,
            true
        )],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    let next_bytes = sovereign_protocol_abi::encode_account(&next).map_err(RuntimeError::Abi)?;
    accounts[2]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&next_bytes);
    invoke(
        &instruction,
        &[accounts[11].clone(), accounts[12].clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )?;
    crate::swap_profile_checkpoint("swap.buy.done");
    Ok(event)
}

fn execute_coordinator_buy_with(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    invoke: impl FnOnce(
        &Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
        &crate::cpi::ExpectedEngineReturn,
    ) -> Result<sovereign_protocol_abi::return_data::Buy, RuntimeError>,
) -> Result<VerifiedCoordinatorBuy, RuntimeError> {
    let prepared = prepare_coordinator_buy(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
    )?;
    execute_coordinator_buy_prepared_with(
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        prepared,
        read_rent,
        invoke,
    )
}

#[inline(never)]
fn execute_coordinator_buy_prepared_with(
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    prepared: PreparedCoordinatorBuy,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    invoke: impl FnOnce(
        &Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
        &crate::cpi::ExpectedEngineReturn,
    ) -> Result<sovereign_protocol_abi::return_data::Buy, RuntimeError>,
) -> Result<VerifiedCoordinatorBuy, RuntimeError> {
    use solana_program_error::ProgramError;
    use sovereign_protocol_abi::{
        accounts::VaultState,
        encode_account,
        errors::CoordinatorError,
        return_data::{Buy, EngineStateSnapshot},
    };
    let sovereign_before: sovereign_protocol_abi::accounts::Sovereign =
        crate::decode_runtime_account(&accounts[2], accounts[2].key, expected_coordinator)?;
    let protocol: sovereign_protocol_abi::accounts::ProtocolState =
        crate::decode_runtime_account(&accounts[1], accounts[1].key, expected_coordinator)?;
    let CoordinatorInstruction::SwapBuy {
        max_swap_fee_bps, ..
    } = CoordinatorInstruction::decode(data).map_err(RuntimeError::Abi)?
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    let EngineInstruction::Buy {
        gor_input,
        min_tokens_out,
        effective_fee_bps,
        transfer_fee_quote,
    } = EngineInstruction::decode(&prepared.instruction.data).map_err(RuntimeError::Abi)?
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    if min_tokens_out == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    if accounts[0].owner != &solana_system_interface::program::ID
        || !accounts[0]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let sovereign = accounts[2].key;
    let loaded = &prepared.loaded;
    let gor = crate::load_gor_vault_for_validated_pool(
        accounts[3].key,
        &accounts[5],
        expected_engine,
        sovereign,
        loaded.pool(),
        read_rent,
    )?;
    if gor.vault.vault_state != VaultState::Active {
        return Err(RuntimeError::AccountRelationship);
    }
    let vault = crate::token_vault::load_token_vault_for_validated_pool(
        accounts[3].key,
        &accounts[6],
        &accounts[4],
        loaded.pool(),
    )?;
    let destination = crate::token_vault::load_wallet_token_snapshot(
        &accounts[7],
        &accounts[4],
        &crate::token_vault::ExpectedWalletTokenAccount {
            address: *accounts[7].key,
            mint: *accounts[4].key,
            authority: *accounts[0].key,
            token_program: *accounts[8].key,
            kind: crate::token_vault::WalletTokenAccountKind::Trader,
        },
    )?;
    let active_fee = crate::transfer_fee::validate_transfer_fee_quote(
        &accounts[4],
        accounts[4].key,
        accounts[8].key,
        &transfer_fee_quote,
    )?;
    crate::swap_profile_checkpoint("swap.buy.accounts");
    let plan = loaded.plan_with_fee(&accounts[13..], gor_input, effective_fee_bps)?;
    let transfer = active_fee.plan_transfer(plan.gross_tokens, vault.snapshot(), destination)?;
    let amounts = transfer.amounts();
    if amounts.net == 0 {
        return Err(RuntimeError::Math(
            sovereign_engine_math::MathError::BuyNoFill,
        ));
    }
    if amounts.net < min_tokens_out {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SlippageExceeded,
        ));
    }
    let overflow = || RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow);
    accounts[0]
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(gor_input)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    gor.lamports.checked_add(gor_input).ok_or_else(overflow)?;
    let mut pool =
        crate::token_transfer::prepare_outbound_token_settlement(loaded.pool(), amounts.gross)?;
    pool.principal_gor_reserve = pool
        .principal_gor_reserve
        .checked_add(plan.amounts.principal_gor_spent)
        .ok_or_else(overflow)?;
    pool.unclaimed_creator_fees = pool
        .unclaimed_creator_fees
        .checked_add(plan.amounts.engine_fee)
        .ok_or_else(overflow)?;
    pool.principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or_else(overflow)?;
    pool.cumulative_creator_fees_accrued = pool
        .cumulative_creator_fees_accrued
        .saturating_add(plan.amounts.engine_fee);
    pool.active_bin = u32::from(plan.next_active_bin);
    let mut gor_state = gor.vault;
    gor_state.accounted_principal_gor = pool.principal_gor_reserve;
    gor_state.accounted_creator_fees = pool.unclaimed_creator_fees;
    crate::swap_profile_checkpoint("swap.buy.planned");
    let mut expected = Vec::with_capacity(accounts.len());
    for (index, account) in accounts.iter().enumerate() {
        expected.push(ExpectedAccount {
            data: if account.executable || index == 3 || index == 5 || index >= 13 {
                None
            } else {
                Some(
                    account
                        .try_borrow_data()
                        .map_err(RuntimeError::Program)?
                        .to_vec(),
                )
            },
            lamports: account.try_lamports().map_err(RuntimeError::Program)?,
            owner: *account.owner,
            executable: account.executable,
        });
    }
    expected[0].lamports = expected[0]
        .lamports
        .checked_sub(plan.amounts.consumed_gor_input)
        .ok_or_else(overflow)?;
    expected[5].lamports = expected[5]
        .lamports
        .checked_add(plan.amounts.consumed_gor_input)
        .ok_or_else(overflow)?;
    expected[3].data = Some(encode_account(&pool).map_err(RuntimeError::Abi)?);
    expected[5].data = Some(encode_account(&gor_state).map_err(RuntimeError::Abi)?);
    let source_amount = vault
        .balances
        .spendable_tokens
        .checked_sub(amounts.gross)
        .ok_or_else(overflow)?;
    let destination_amount = destination
        .balances
        .spendable_tokens
        .checked_add(amounts.net)
        .ok_or_else(overflow)?;
    let destination_withheld = destination
        .balances
        .withheld_tokens
        .checked_add(amounts.withheld)
        .ok_or_else(overflow)?;
    update_expected_token(
        &mut expected[6],
        accounts[8].key,
        source_amount,
        vault.balances.withheld_tokens,
        false,
    )?;
    update_expected_token(
        &mut expected[7],
        accounts[8].key,
        destination_amount,
        destination_withheld,
        amounts.withheld != 0,
    )?;
    let mut changes = plan.changes.iter().peekable();
    for (index, account) in accounts.iter().enumerate().skip(13) {
        let mut page =
            crate::decode_runtime_bin_array_buffer(account, account.key, expected_engine)?;
        while let Some(change) = changes.peek() {
            if u32::from(change.before.index) / 128 != page.page_index() {
                break;
            }
            let bin_index = usize::from(change.before.index % 128);
            let mut bin = page
                .bin(bin_index)
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            bin.tokens_remaining = change.after.tokens_remaining;
            bin.gor_locked = change.after.gor_locked;
            page.set_bin(bin_index, &bin).map_err(RuntimeError::Abi)?;
            changes.next();
        }
        expected[index].data = Some(page.into_bytes());
    }
    if changes.next().is_some() {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    let expected_return = Buy {
        requested_gor: gor_input,
        gross_gor_transferred: gor_input,
        principal_spent: plan.amounts.principal_gor_spent,
        engine_fee: plan.amounts.engine_fee,
        gor_refunded: plan.amounts.refunded_gor_input,
        net_gor_consumed: plan.amounts.consumed_gor_input,
        gross_tokens_debited: amounts.gross,
        token_transfer_fee: amounts.withheld,
        net_tokens_received: amounts.net,
        fee_epoch: transfer_fee_quote.epoch,
        fee_bps: transfer_fee_quote.basis_points,
        maximum_fee: transfer_fee_quote.maximum_fee,
        pre_fee_price: sovereign_engine_math::price(
            u128::from(plan.amounts.principal_gor_spent),
            amounts.gross,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        effective_price: sovereign_engine_math::price(
            u128::from(plan.amounts.consumed_gor_input),
            amounts.net,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        start_bin: loaded.pool().active_bin,
        end_bin: pool.active_bin,
        start_page: loaded.pool().active_bin / 128,
        end_page: pool.active_bin / 128,
        is_partial: plan.amounts.consumed_gor_input < gor_input,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: pool.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: expected[5]
                .lamports
                .checked_sub(gor.rent_exempt_minimum)
                .ok_or_else(overflow)?,
            actual_spendable_token_vault_balance: source_amount,
            token_vault_withheld_amount: vault.balances.withheld_tokens,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    };
    crate::swap_profile_checkpoint("swap.buy.staged");
    let mut inner = Vec::with_capacity(accounts.len() - 3);
    inner.extend(
        [2, 3, 0, 4, 5, 6, 7, 8, 10]
            .iter()
            .map(|index| accounts[*index].clone()),
    );
    inner.extend_from_slice(&accounts[13..]);
    inner.push(accounts[9].clone());
    let seeds = prepared.signer_seeds();
    let returned = invoke(
        prepared.instruction(),
        &inner,
        &[&seeds],
        &crate::cpi::ExpectedEngineReturn {
            engine_program: *expected_engine,
            sovereign: *sovereign,
            engine_pool: *accounts[3].key,
        },
    )?;
    crate::swap_profile_checkpoint("swap.buy.invoked");
    if returned != expected_return {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::EngineStateMismatch,
        ));
    }
    for (account, expected) in accounts.iter().zip(&expected) {
        if account.owner != &expected.owner
            || account.executable != expected.executable
            || account.try_lamports().map_err(RuntimeError::Program)? != expected.lamports
        {
            return Err(RuntimeError::Coordinator(
                CoordinatorError::EngineStateMismatch,
            ));
        }
        if let Some(data) = &expected.data {
            if &**account.try_borrow_data().map_err(RuntimeError::Program)? != data.as_slice() {
                return Err(RuntimeError::Coordinator(
                    CoordinatorError::EngineStateMismatch,
                ));
            }
        }
    }
    crate::swap_profile_checkpoint("swap.buy.verified");
    let snapshot = &returned.snapshot;
    let event = sovereign_protocol_abi::events::BuyExecuted {
        header: sovereign_protocol_abi::events::SovereignEventHeader {
            event_version: 1,
            sovereign_id: sovereign_before.sovereign_id,
            sovereign: sovereign.to_bytes(),
            engine_pool: accounts[3].key.to_bytes(),
            sequence: sovereign_before.event_sequence,
            slot: 0,
            unix_timestamp: 0,
        },
        trader: accounts[0].key.to_bytes(),
        token_mint: sovereign_before.token_mint,
        token_program: sovereign_before.token_program,
        trading_mode: sovereign_before.trading_mode,
        requested_gor_input: gor_input,
        min_tokens_out,
        max_swap_fee_bps,
        gross_gor_transferred: returned.gross_gor_transferred,
        principal_gor_spent: returned.principal_spent,
        engine_fee: returned.engine_fee,
        gor_refunded: returned.gor_refunded,
        net_gor_consumed: returned.net_gor_consumed,
        gross_tokens_debited: returned.gross_tokens_debited,
        token_transfer_fee: returned.token_transfer_fee,
        net_tokens_received: returned.net_tokens_received,
        fee_epoch: returned.fee_epoch,
        fee_bps: returned.fee_bps,
        maximum_fee: returned.maximum_fee,
        creator_swap_fee_bps: sovereign_before.creator_swap_fee_bps,
        protocol_max_swap_fee_bps: protocol.max_swap_fee_bps,
        effective_swap_fee_bps: effective_fee_bps,
        pre_fee_price: returned.pre_fee_price,
        effective_price: returned.effective_price,
        start_bin: returned.start_bin,
        end_bin: returned.end_bin,
        start_page: returned.start_page,
        end_page: returned.end_page,
        principal_gor_reserve: snapshot.principal_gor_reserve,
        spendable_token_reserve: snapshot.spendable_token_reserve,
        unclaimed_creator_fees: snapshot.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: snapshot.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: snapshot.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: snapshot.outstanding_settled_tokens,
        actual_gor_vault_balance: snapshot.actual_gor_vault_balance,
        actual_spendable_token_vault_balance: snapshot.actual_spendable_token_vault_balance,
        token_vault_withheld_amount: snapshot.token_vault_withheld_amount,
        is_partial: returned.is_partial,
    };
    Ok(VerifiedCoordinatorBuy {
        returned,
        event,
        sovereign_before: expected[2]
            .data
            .take()
            .ok_or(RuntimeError::AccountRelationship)?,
        coordinator: *expected_coordinator,
    })
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Preflight is not execution; invoke, validate measured results, and emit the event atomically"]
pub struct PreparedCoordinatorBuy {
    instruction: Instruction,
    sovereign_id: [u8; 8],
    sovereign_bump: [u8; 1],
    loaded: Box<crate::bin_pages::ValidatedBuyPages>,
}

impl PreparedCoordinatorBuy {
    pub fn instruction(&self) -> &Instruction {
        &self.instruction
    }

    pub fn signer_seeds(&self) -> [&[u8]; 3] {
        [b"sovereign", &self.sovereign_id, &self.sovereign_bump]
    }
}

pub fn prepare_coordinator_buy(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedCoordinatorBuy, RuntimeError> {
    let instruction =
        crate::decode_coordinator_instruction(executing_program, expected_coordinator, data)?;
    let CoordinatorInstruction::SwapBuy {
        gor_input,
        min_tokens_out,
        max_swap_fee_bps,
        transfer_fee_quote,
    } = instruction
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    let (sovereign, effective_fee_bps) = prepare_swap_policy(
        expected_coordinator,
        expected_engine,
        accounts,
        &instruction,
        max_swap_fee_bps,
    )?;
    let loaded = crate::bin_pages::validate_buy_pages(
        &accounts[3],
        &accounts[13..],
        expected_engine,
        expected_coordinator,
        accounts[2].key,
    )?;
    let engine = EngineInstruction::Buy {
        gor_input,
        min_tokens_out,
        effective_fee_bps,
        transfer_fee_quote,
    };
    Ok(PreparedCoordinatorBuy {
        instruction: build_swap_instruction(expected_engine, accounts, &engine)?,
        sovereign_id: sovereign.sovereign_id.to_le_bytes(),
        sovereign_bump: [sovereign.bump],
        loaded: Box::new(loaded),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordinator_sell::tests::with_accounts;
    use sovereign_protocol_abi::{
        accounts::{
            Bin, BinArray, EnginePool, EngineState, Lifecycle, ProtocolState, Sovereign,
            TradingMode,
        },
        encode_account,
        errors::CoordinatorError,
        instructions::TransferFeeQuote,
        pda::{EnginePda, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        AccountLayout,
    };

    fn update<Account: AccountLayout>(
        account: &AccountInfo<'_>,
        change: impl FnOnce(&mut Account),
    ) {
        let mut state: Account =
            crate::decode_runtime_account(account, account.key, account.owner).unwrap();
        change(&mut state);
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&state).unwrap());
    }

    pub(crate) fn execute_fixture_buy(
        infos: &[AccountInfo<'_>],
        coordinator: &Pubkey,
        engine: &Pubkey,
        instruction: &CoordinatorInstruction,
    ) -> Result<sovereign_protocol_abi::return_data::Buy, RuntimeError> {
        execute_coordinator_buy_with(
            coordinator,
            coordinator,
            engine,
            infos,
            &instruction.encode().unwrap(),
            || Ok(solana_sysvar::rent::Rent::default()),
            |cpi, inner, _, _| {
                crate::buy_settlement::tests::simulate_no_fee_engine_buy(cpi, inner, coordinator)
            },
        )
        .map(|verified| verified.returned().clone())
    }

    fn wire() -> CoordinatorInstruction {
        CoordinatorInstruction::SwapBuy {
            gor_input: 1_000,
            min_tokens_out: 39,
            max_swap_fee_bps: 50,
            transfer_fee_quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
        }
    }

    #[test]
    fn validated_pool_vault_loaders_match_full_validation() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "valid",
                "gor_accounting",
                "gor_bump",
                "gor_balance",
                "token_mint",
            ] {
                with_accounts(program, |infos, coordinator, engine, _| {
                    let prepared = prepare_coordinator_buy(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &wire().encode().unwrap(),
                    )
                    .unwrap();
                    match case {
                        "gor_accounting" => {
                            update::<sovereign_protocol_abi::accounts::GorVault>(
                                &infos[5],
                                |vault| vault.accounted_principal_gor += 1,
                            );
                        }
                        "gor_bump" => {
                            update::<sovereign_protocol_abi::accounts::GorVault>(
                                &infos[5],
                                |vault| vault.bump ^= 1,
                            );
                        }
                        "gor_balance" => **infos[5].try_borrow_mut_lamports().unwrap() = 0,
                        "token_mint" => infos[6].try_borrow_mut_data().unwrap()[0] ^= 1,
                        _ => (),
                    }
                    let full_gor = crate::load_gor_vault_with_rent(
                        &infos[3],
                        &infos[5],
                        &engine,
                        &coordinator,
                        infos[2].key,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    );
                    let reused_gor = crate::load_gor_vault_for_validated_pool(
                        infos[3].key,
                        &infos[5],
                        &engine,
                        infos[2].key,
                        prepared.loaded.pool(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                    );
                    assert_eq!(reused_gor, full_gor);
                    assert_eq!(full_gor.is_err(), case.starts_with("gor_"));
                    let full_token = crate::token_vault::load_token_vault(
                        &infos[3],
                        &infos[6],
                        &engine,
                        &coordinator,
                        infos[2].key,
                        &infos[4],
                    );
                    let reused_token = crate::token_vault::load_token_vault_for_validated_pool(
                        infos[3].key,
                        &infos[6],
                        &infos[4],
                        prepared.loaded.pool(),
                    );
                    assert_eq!(reused_token, full_token);
                    assert_eq!(full_token.is_err(), case == "token_mint");
                });
            }
        }
    }

    #[test]
    fn buy_preflight_retains_validated_bins_without_account_borrows() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |infos, coordinator, engine, _| {
                let prepared = prepare_coordinator_buy(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &wire().encode().unwrap(),
                )
                .unwrap();
                let expected = crate::bin_pages::load_buy_bins(
                    &infos[3],
                    &infos[13..],
                    &engine,
                    &coordinator,
                    infos[2].key,
                )
                .unwrap();
                assert_eq!(prepared.loaded.pool(), expected.pool());
                assert_eq!(
                    prepared.loaded.plan_with_fee(&infos[13..], 1_000, 50),
                    expected.plan_with_fee(1_000, 50)
                );
                assert!(core::mem::size_of::<PreparedCoordinatorBuy>() <= 128);
                for account in infos {
                    let _data = account.try_borrow_mut_data().unwrap();
                }
            });
        }
    }

    #[test]
    fn coordinator_buy_three_supplied_pages_preserve_unused_pages() {
        for (program, tamper) in [
            (LEGACY_TOKEN_PROGRAM, false),
            (LEGACY_TOKEN_PROGRAM, true),
            (TOKEN_2022_PROGRAM, false),
            (TOKEN_2022_PROGRAM, true),
        ] {
            crate::coordinator_sell::tests::with_page_count(
                program,
                3,
                |infos, coordinator, engine, _| {
                    **infos[0].try_borrow_mut_lamports().unwrap() = 2_000;
                    let unused: Vec<_> = infos[14..]
                        .iter()
                        .map(|account| account.try_borrow_data().unwrap().to_vec())
                        .collect();
                    let verified = execute_coordinator_buy_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &wire().encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, _, _| {
                            let returned =
                                crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                    cpi,
                                    inner,
                                    &coordinator,
                                )?;
                            if tamper {
                                infos[15].try_borrow_mut_data().unwrap()[100] ^= 1;
                            }
                            Ok(returned)
                        },
                    );
                    if tamper {
                        assert!(verified.is_err());
                        return;
                    }
                    let verified = verified.unwrap();
                    assert_eq!(verified.returned().net_tokens_received, 39);
                    assert_eq!(verified.returned().end_bin, 1);
                    for (account, before) in infos[14..].iter().zip(unused) {
                        assert_eq!(&**account.try_borrow_data().unwrap(), before);
                    }
                },
            );
        }
    }

    #[test]
    fn coordinator_buy_crosses_page_boundary() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            crate::coordinator_sell::tests::with_buy_page_boundary(
                program,
                |infos, coordinator, engine, mut sell| {
                    **infos[0].try_borrow_mut_lamports().unwrap() = 2_000_000;
                    let before: Vec<_> = infos[13..]
                        .iter()
                        .map(|account| account.try_borrow_data().unwrap().to_vec())
                        .collect();
                    let mut instruction = wire();
                    if let CoordinatorInstruction::SwapBuy {
                        gor_input,
                        min_tokens_out,
                        ..
                    } = &mut instruction
                    {
                        *gor_input = 1_000_000;
                        *min_tokens_out = 1;
                    }
                    let verified = execute_coordinator_buy_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, _, _| {
                            crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                cpi,
                                inner,
                                &coordinator,
                            )
                        },
                    )
                    .unwrap();
                    assert_eq!(verified.returned().start_bin, 127);
                    assert_eq!(verified.returned().end_bin, 128);
                    for (account, original) in infos[13..].iter().zip(before) {
                        assert_ne!(&**account.try_borrow_data().unwrap(), original);
                    }
                    if let CoordinatorInstruction::SwapSell { min_gor_out, .. } = &mut sell {
                        *min_gor_out = 1;
                    }
                    let mut sell_infos = infos.to_vec();
                    sell_infos[13..].reverse();
                    let sold = crate::coordinator_sell::tests::execute_fixture_sell(
                        &sell_infos,
                        &coordinator,
                        &engine,
                        &sell,
                    )
                    .unwrap();
                    assert_eq!(sold.start_bin, 128);
                    assert_eq!(sold.end_bin, 127);
                },
            );
        }
    }

    #[test]
    fn coordinator_many_bin_round_trip() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for (reserve, minimum_bins) in [(500, 5), (1_500, 16)] {
                crate::coordinator_sell::tests::with_many_bin_buy(
                    program,
                    reserve,
                    |infos, coordinator, engine, mut sell| {
                        **infos[0].try_borrow_mut_lamports().unwrap() = 2_000_000;
                        let before: Vec<BinArray> = infos[13..]
                            .iter()
                            .map(|account| {
                                crate::decode_runtime_account(account, account.key, &engine)
                                    .unwrap()
                            })
                            .collect();
                        let mut buy = wire();
                        if let CoordinatorInstruction::SwapBuy {
                            gor_input,
                            min_tokens_out,
                            ..
                        } = &mut buy
                        {
                            *gor_input = 1_000_000;
                            *min_tokens_out = 1;
                        }
                        let bought =
                            execute_fixture_buy(infos, &coordinator, &engine, &buy).unwrap();
                        assert_eq!(bought.start_bin, 127);
                        assert!(bought.end_bin < 256);
                        let mut changed = 0;
                        for (account, original) in infos[13..].iter().zip(before) {
                            let after: BinArray =
                                crate::decode_runtime_account(account, account.key, &engine)
                                    .unwrap();
                            changed += original
                                .bins
                                .iter()
                                .zip(after.bins)
                                .filter(|(old, new)| **old != *new)
                                .count();
                        }
                        assert!(changed >= minimum_bins);
                        assert_eq!(changed as u32, bought.end_bin - bought.start_bin + 1);
                        if let CoordinatorInstruction::SwapSell {
                            token_input,
                            min_gor_out,
                            ..
                        } = &mut sell
                        {
                            *token_input = bought.net_tokens_received;
                            *min_gor_out = 1;
                        }
                        let mut sell_infos = infos.to_vec();
                        sell_infos[13..].reverse();
                        let sold = crate::coordinator_sell::tests::execute_fixture_sell(
                            &sell_infos,
                            &coordinator,
                            &engine,
                            &sell,
                        )
                        .unwrap();
                        assert_eq!(sold.start_bin, bought.end_bin);
                        assert_eq!(sold.end_bin, 127);
                        assert_eq!(sold.gross_tokens_debited, bought.net_tokens_received);
                        let pool: EnginePool =
                            crate::decode_runtime_account(&infos[3], infos[3].key, &engine)
                                .unwrap();
                        assert_eq!(pool.spendable_token_reserve, reserve);
                        assert_eq!(pool.outstanding_settled_tokens, 3);
                    },
                );
            }
        }
    }

    #[test]
    fn creation_planned_round_trips_cannot_extract_principal() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for decimals in [6, 9] {
                let inventory = 1_000_000 * 10_u64.pow(u32::from(decimals));
                crate::coordinator_sell::tests::with_creation_planned_pool(
                    program,
                    decimals,
                    inventory,
                    1_000_000,
                    |infos, coordinator, engine, mut sell| {
                        **infos[0].try_borrow_mut_lamports().unwrap() = 10_000_000_000;
                        let unchanged: Vec<_> = infos
                            .iter()
                            .map(|account| {
                                (
                                    account.lamports(),
                                    account.try_borrow_data().unwrap().to_vec(),
                                )
                            })
                            .collect();
                        assert_eq!(
                            execute_fixture_buy(infos, &coordinator, &engine, &wire()).err(),
                            Some(RuntimeError::Math(
                                sovereign_engine_math::MathError::BuyNoFill
                            )),
                        );
                        for (account, (lamports, data)) in infos.iter().zip(unchanged) {
                            assert_eq!(account.lamports(), lamports);
                            assert_eq!(&**account.try_borrow_data().unwrap(), data);
                        }
                        for input in [10_000, 1_000_000, 1_000_000_000, 10_000] {
                            let trader_before = infos[0].lamports();
                            let mut buy = wire();
                            if let CoordinatorInstruction::SwapBuy {
                                gor_input,
                                min_tokens_out,
                                ..
                            } = &mut buy
                            {
                                *gor_input = input;
                                *min_tokens_out = 1;
                            }
                            let bought = execute_fixture_buy(infos, &coordinator, &engine, &buy)
                                .unwrap_or_else(|error| panic!("creation round trip: program={program}, decimals={decimals}, input={input}, error={error:?}"));
                            assert_eq!(bought.start_bin, 0);
                            assert!(bought.end_bin < 128);
                            if let CoordinatorInstruction::SwapSell {
                                token_input,
                                min_gor_out,
                                ..
                            } = &mut sell
                            {
                                *token_input = bought.net_tokens_received;
                                *min_gor_out = 1;
                            }
                            let sold = crate::coordinator_sell::tests::execute_fixture_sell(
                                infos,
                                &coordinator,
                                &engine,
                                &sell,
                            )
                            .unwrap();
                            assert!(sold.net_gor_received <= bought.net_gor_consumed);
                            assert_eq!(
                                bought.net_gor_consumed - sold.net_gor_received,
                                bought.engine_fee + sold.engine_fee
                            );
                            assert_eq!(
                                trader_before - infos[0].lamports(),
                                bought.engine_fee + sold.engine_fee
                            );
                            let pool: EnginePool =
                                crate::decode_runtime_account(&infos[3], infos[3].key, &engine)
                                    .unwrap();
                            assert_eq!(pool.spendable_token_reserve, inventory);
                            assert_eq!(pool.outstanding_settled_tokens, 0);
                            assert_eq!(pool.principal_gor_reserve, 0);
                            assert_eq!(pool.active_bin, 0);
                            let page: BinArray =
                                crate::decode_runtime_account(&infos[13], infos[13].key, &engine)
                                    .unwrap();
                            assert!(page
                                .bins
                                .iter()
                                .all(|bin| bin.tokens_remaining == bin.original_capacity
                                    && bin.gor_locked == 0));
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn coordinator_buy_execution_verifies_engine_settlement_and_rejects_tampering() {
        use solana_program_error::ProgramError;
        use solana_program_pack::Pack;
        use spl_token_2022::state::Account;
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "normal",
                "multi_bin",
                "zero_refund",
                "delegate",
                "saturated",
                "returned_amount",
                "returned_refund",
                "returned_gross",
                "returned_price",
                "returned_snapshot",
                "returned_partial",
                "refund",
                "pool",
                "bin",
                "token",
                "token_delegate",
                "mint",
                "protocol",
                "sovereign",
                "gor_data",
                "rent",
                "error",
                "noop",
            ] {
                with_accounts(program, |infos, coordinator, engine, _| {
                    **infos[0].try_borrow_mut_lamports().unwrap() = 2_000;
                    update::<Sovereign>(&infos[2], |state| {
                        state.event_sequence = if case == "zero_refund" {
                            u64::MAX - 1
                        } else {
                            41
                        }
                    });
                    let mut instruction = wire();
                    if case == "saturated" {
                        update::<EnginePool>(&infos[3], |state| {
                            state.cumulative_gross_buy_token_debits = u64::MAX - 1;
                            state.cumulative_creator_fees_accrued = u64::MAX - 1;
                        });
                    }
                    if case == "zero_refund" {
                        update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = 2_000);
                        update::<Sovereign>(&infos[2], |state| state.creator_swap_fee_bps = 2_000);
                        update::<EnginePool>(&infos[3], |state| state.creator_swap_fee_bps = 2_000);
                        if let CoordinatorInstruction::SwapBuy {
                            gor_input,
                            max_swap_fee_bps,
                            ..
                        } = &mut instruction
                        {
                            *gor_input = 1_152;
                            *max_swap_fee_bps = 2_000;
                        }
                    }
                    if case == "multi_bin" {
                        update::<BinArray>(&infos[13], |state| state.bins[1].tokens_remaining = 1);
                        update::<EnginePool>(&infos[3], |state| {
                            state.initial_spendable_inventory = 201;
                            state.outstanding_settled_tokens = 101;
                        });
                        update::<Sovereign>(&infos[2], |state| {
                            state.initial_spendable_inventory = 201
                        });
                    }
                    if case == "delegate" {
                        let mut data = infos[7].try_borrow_mut_data().unwrap();
                        let mut token = Account::unpack(&data[..Account::LEN]).unwrap();
                        token.delegate = Some(*infos[0].key).into();
                        token.delegated_amount = 7;
                        Account::pack(token, &mut data[..Account::LEN]).unwrap();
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
                    let mut calls = 0;
                    let result = execute_coordinator_buy_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, seeds, expected| {
                            calls += 1;
                            assert_eq!(expected.engine_program, engine);
                            assert_eq!(expected.sovereign, *infos[2].key);
                            assert_eq!(expected.engine_pool, *infos[3].key);
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                *infos[2].key
                            );
                            assert_eq!(inner.len(), cpi.accounts.len() + 1);
                            assert_eq!(*inner.last().unwrap().key, engine);
                            assert!(!inner[0].is_signer);
                            if case == "error" {
                                return Err(RuntimeError::Program(ProgramError::Custom(6_704)));
                            }
                            let mut returned =
                                crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                                    cpi,
                                    inner,
                                    &coordinator,
                                )?;
                            match case {
                                "returned_amount" => returned.net_tokens_received += 1,
                                "returned_refund" => returned.gor_refunded += 1,
                                "returned_gross" => {
                                    returned.gross_gor_transferred = returned.net_gor_consumed
                                }
                                "returned_price" => returned.effective_price += 1,
                                "returned_snapshot" => {
                                    returned.snapshot.actual_spendable_token_vault_balance += 1
                                }
                                "returned_partial" => returned.is_partial = !returned.is_partial,
                                "refund" => {
                                    **infos[0].try_borrow_mut_lamports().unwrap() -= 1;
                                    **infos[5].try_borrow_mut_lamports().unwrap() += 1;
                                }
                                "pool" => update::<EnginePool>(&infos[3], |state| {
                                    state.cumulative_gross_buy_token_debits += 1
                                }),
                                "bin" => update::<BinArray>(&infos[13], |state| {
                                    state.bins[1].gor_locked += 1
                                }),
                                "token" => {
                                    crate::token_transfer::tests::set_token_amount(&infos[7], 48)
                                        .unwrap()
                                }
                                "token_delegate" => {
                                    let mut data = infos[7].try_borrow_mut_data().unwrap();
                                    let mut token = Account::unpack(&data[..Account::LEN]).unwrap();
                                    token.delegate = Some(*infos[0].key).into();
                                    token.delegated_amount = 1;
                                    Account::pack(token, &mut data[..Account::LEN]).unwrap();
                                }
                                "mint" => infos[4].try_borrow_mut_data().unwrap()[36] ^= 1,
                                "protocol" => update::<ProtocolState>(&infos[1], |state| {
                                    state.max_swap_fee_bps = 60
                                }),
                                "sovereign" => update::<Sovereign>(&infos[2], |state| {
                                    state.event_sequence += 1
                                }),
                                "gor_data" => infos[5].try_borrow_mut_data().unwrap()[0] ^= 1,
                                "rent" => **infos[1].try_borrow_mut_lamports().unwrap() += 1,
                                "noop" => {
                                    for (account, (lamports, data)) in infos.iter().zip(&before) {
                                        **account.try_borrow_mut_lamports().unwrap() = *lamports;
                                        account
                                            .try_borrow_mut_data()
                                            .unwrap()
                                            .copy_from_slice(data);
                                    }
                                }
                                _ => {}
                            }
                            Ok(returned)
                        },
                    );
                    assert_eq!(calls, 1);
                    if [
                        "normal",
                        "multi_bin",
                        "zero_refund",
                        "delegate",
                        "saturated",
                    ]
                    .contains(&case)
                    {
                        let verified = result.unwrap();
                        let returned = verified.returned();
                        assert_eq!(returned.net_tokens_received, 39);
                        assert_eq!(returned.token_transfer_fee, 0);
                        assert_eq!(returned.is_partial, case != "zero_refund");
                        assert_eq!(returned.end_bin, if case == "multi_bin" { 2 } else { 1 });
                        assert_eq!(infos[0].lamports(), 2_000 - returned.net_gor_consumed);
                        assert_eq!(
                            returned.gor_refunded + returned.net_gor_consumed,
                            returned.requested_gor
                        );
                        assert_eq!(
                            returned.snapshot.actual_spendable_token_vault_balance
                                - returned.snapshot.spendable_token_reserve,
                            7
                        );
                        assert_eq!(&**infos[1].try_borrow_data().unwrap(), before[1].1);
                        assert_eq!(&**infos[2].try_borrow_data().unwrap(), before[2].1);
                        if case == "saturated" {
                            assert_eq!(returned.snapshot.cumulative_creator_fees_accrued, u64::MAX);
                            let pool: EnginePool =
                                crate::decode_runtime_account(&infos[3], infos[3].key, &engine)
                                    .unwrap();
                            assert_eq!(pool.cumulative_gross_buy_token_debits, u64::MAX);
                        }
                        let returned = returned.clone();
                        let mut next: Sovereign =
                            crate::decode_runtime_account(&infos[2], infos[2].key, &coordinator)
                                .unwrap();
                        next.event_sequence += 1;
                        let after_settlement: Vec<_> = infos
                            .iter()
                            .map(|account| {
                                (
                                    account.lamports(),
                                    account.try_borrow_data().unwrap().to_vec(),
                                )
                            })
                            .collect();
                        let clock = solana_sysvar::clock::Clock {
                            slot: 777,
                            unix_timestamp: -30,
                            ..Default::default()
                        };
                        let mut emissions = 0;
                        let event = complete_buy_event(
                            &coordinator,
                            infos,
                            verified,
                            &clock,
                            |cpi, inner, seeds| {
                                emissions += 1;
                                assert_eq!(cpi.program_id, coordinator);
                                assert_eq!(
                                    cpi.accounts,
                                    alloc::vec![solana_instruction::AccountMeta::new_readonly(
                                        *infos[11].key,
                                        true
                                    )]
                                );
                                assert_eq!(inner.len(), 2);
                                assert_eq!(*inner[1].key, coordinator);
                                assert_eq!(
                                    Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                    *infos[11].key
                                );
                                assert_eq!(
                                    &**infos[2].try_borrow_data().unwrap(),
                                    encode_account(&next).unwrap()
                                );
                                assert_eq!(cpi.data.len(), 421);
                                let mut authority = inner[0].clone();
                                authority.is_signer = true;
                                crate::dispatch::process_coordinator(
                                    &coordinator,
                                    &crate::dispatch::ProgramIds {
                                        coordinator,
                                        engine,
                                    },
                                    &[authority],
                                    &cpi.data,
                                )?;
                                Ok(())
                            },
                        )
                        .unwrap();
                        assert_eq!(emissions, 1);
                        assert_eq!(event.header.event_version, 1);
                        assert_eq!(event.header.sovereign_id, 7);
                        assert_eq!(event.header.sovereign, infos[2].key.to_bytes());
                        assert_eq!(event.header.engine_pool, infos[3].key.to_bytes());
                        assert_eq!(
                            (
                                event.header.sequence,
                                event.header.slot,
                                event.header.unix_timestamp
                            ),
                            (next.event_sequence, 777, -30)
                        );
                        assert_eq!(event.trader, infos[0].key.to_bytes());
                        assert_eq!(event.token_mint, infos[4].key.to_bytes());
                        assert_eq!(event.token_program, program.to_bytes());
                        assert_eq!(event.trading_mode, TradingMode::Restricted);
                        assert_eq!(event.requested_gor_input, returned.requested_gor);
                        assert_eq!(event.min_tokens_out, 39);
                        assert_eq!(
                            event.max_swap_fee_bps,
                            if case == "zero_refund" { 2_000 } else { 50 }
                        );
                        assert_eq!(
                            event.creator_swap_fee_bps,
                            if case == "zero_refund" { 2_000 } else { 100 }
                        );
                        assert_eq!(event.protocol_max_swap_fee_bps, event.max_swap_fee_bps);
                        assert_eq!(event.effective_swap_fee_bps, event.max_swap_fee_bps);
                        assert_eq!(event.principal_gor_spent, returned.principal_spent);
                        macro_rules! same_fields {
                            ($source:expr; $($field:ident),* $(,)?) => { $(assert_eq!(event.$field, $source.$field, stringify!($field));)* };
                        }
                        same_fields!(returned; gross_gor_transferred, engine_fee, gor_refunded, net_gor_consumed,
                            gross_tokens_debited, token_transfer_fee, net_tokens_received, fee_epoch, fee_bps, maximum_fee,
                            pre_fee_price, effective_price, start_bin, end_bin, start_page, end_page, is_partial);
                        same_fields!(returned.snapshot; principal_gor_reserve, spendable_token_reserve, unclaimed_creator_fees,
                            cumulative_creator_fees_accrued, cumulative_creator_fees_claimed, outstanding_settled_tokens,
                            actual_gor_vault_balance, actual_spendable_token_vault_balance, token_vault_withheld_amount);
                        for (index, (account, (lamports, bytes))) in
                            infos.iter().zip(after_settlement).enumerate()
                        {
                            assert_eq!(account.lamports(), lamports);
                            assert_eq!(
                                &**account.try_borrow_data().unwrap(),
                                if index == 2 {
                                    encode_account(&next).unwrap()
                                } else {
                                    bytes
                                }
                            );
                        }
                    } else {
                        assert_eq!(
                            result,
                            Err(if case == "error" {
                                RuntimeError::Program(ProgramError::Custom(6_704))
                            } else {
                                RuntimeError::Coordinator(CoordinatorError::EngineStateMismatch)
                            }),
                            "{case}"
                        );
                    }
                });
            }
        }
    }

    #[test]
    fn buy_event_rejects_stale_receipts_and_propagates_emission_failure() {
        use solana_program_error::ProgramError;
        const WRONG: Pubkey = Pubkey::new_from_array([88; 32]);
        for case in [
            "stale",
            "borrow",
            "authority",
            "program",
            "wrong_program",
            "count",
            "owner",
            "emission",
            "clock",
            "overflow",
            "receiver",
        ] {
            with_accounts(LEGACY_TOKEN_PROGRAM, |infos, coordinator, engine, _| {
                **infos[0].try_borrow_mut_lamports().unwrap() = 2_000;
                if case == "overflow" {
                    update::<Sovereign>(&infos[2], |state| state.event_sequence = u64::MAX);
                }
                let data = wire().encode().unwrap();
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                if case == "clock" || case == "overflow" {
                    assert_eq!(
                        crate::dispatch::process_coordinator(
                            &coordinator,
                            &crate::dispatch::ProgramIds {
                                coordinator,
                                engine
                            },
                            infos,
                            &data
                        ),
                        Err(if case == "clock" {
                            RuntimeError::Program(ProgramError::UnsupportedSysvar)
                        } else {
                            RuntimeError::Coordinator(CoordinatorError::EventSequenceOverflow)
                        })
                    );
                    for (account, (lamports, bytes)) in infos.iter().zip(before) {
                        assert_eq!(account.lamports(), lamports);
                        assert_eq!(&**account.try_borrow_data().unwrap(), bytes);
                    }
                    return;
                }
                let verified = execute_coordinator_buy_with(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &data,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    |cpi, inner, _, _| {
                        crate::buy_settlement::tests::simulate_no_fee_engine_buy(
                            cpi,
                            inner,
                            &coordinator,
                        )
                    },
                )
                .unwrap();
                if case == "receiver" {
                    let data = verified.event.encode_cpi().unwrap();
                    for invalid in [
                        "signer",
                        "key",
                        "writable",
                        "executable",
                        "count",
                        "wrong_program",
                        "prefix",
                        "discriminator",
                        "version",
                        "trailing",
                        "truncated",
                    ] {
                        let mut authority = infos[11].clone();
                        authority.is_signer = true;
                        let mut changed = data.clone();
                        match invalid {
                            "signer" => authority.is_signer = false,
                            "key" => authority.key = &WRONG,
                            "writable" => authority.is_writable = true,
                            "executable" => authority.executable = true,
                            "prefix" => changed[0] ^= 1,
                            "discriminator" => changed[8] ^= 1,
                            "version" => changed[16] = 2,
                            "trailing" => changed.push(0),
                            "truncated" => {
                                changed.pop();
                            }
                            _ => (),
                        }
                        let mut accounts = alloc::vec![authority];
                        if invalid == "count" {
                            accounts.push(infos[11].clone());
                        }
                        assert!(
                            crate::dispatch::process_coordinator(
                                if invalid == "wrong_program" {
                                    &WRONG
                                } else {
                                    &coordinator
                                },
                                &crate::dispatch::ProgramIds {
                                    coordinator,
                                    engine
                                },
                                &accounts,
                                &changed
                            )
                            .is_err(),
                            "{invalid}"
                        );
                    }
                    return;
                }
                if case == "stale" {
                    update::<Sovereign>(&infos[2], |state| state.event_sequence += 1);
                }
                let before = infos[2].try_borrow_data().unwrap().to_vec();
                let borrowed = if case == "borrow" {
                    Some(infos[2].try_borrow_data().unwrap())
                } else {
                    None
                };
                let mut changed = infos.to_vec();
                match case {
                    "authority" => changed[11].is_writable = true,
                    "program" => changed[12].executable = false,
                    "owner" => changed[2].owner = &WRONG,
                    "count" => changed.truncate(12),
                    _ => (),
                }
                let result = complete_buy_event(
                    if case == "wrong_program" {
                        &WRONG
                    } else {
                        &coordinator
                    },
                    &changed,
                    verified,
                    &solana_sysvar::clock::Clock::default(),
                    |_, _, _| {
                        assert_eq!(case, "emission");
                        Err(RuntimeError::Program(ProgramError::Custom(123)))
                    },
                );
                assert!(result.is_err(), "{case}");
                drop(borrowed);
                if case == "emission" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(123)))
                    );
                    let state: Sovereign =
                        crate::decode_runtime_account(&infos[2], infos[2].key, &coordinator)
                            .unwrap();
                    assert_eq!(state.event_sequence, 1);
                } else {
                    assert_eq!(&**infos[2].try_borrow_data().unwrap(), before);
                }
            });
        }
    }

    #[test]
    fn coordinator_buy_execution_rejects_invalid_preflight_before_cpi() {
        use solana_program_error::ProgramError;
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::accounts::{GorVault, VaultState};
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "rent",
            "only_net_funds",
            "vault_overflow",
            "owner",
            "data",
            "zero_minimum",
            "slippage",
            "quote",
            "zero_input",
            "fee_dust",
            "token_deficit",
            "token_overflow",
            "gor_deficit",
            "drained",
            "price_overflow",
        ] {
            with_accounts(LEGACY_TOKEN_PROGRAM, |original, coordinator, engine, _| {
                let mut infos = original.to_vec();
                **infos[0].try_borrow_mut_lamports().unwrap() = 2_000;
                let mut instruction = wire();
                match case {
                    "only_net_funds" => **infos[0].try_borrow_mut_lamports().unwrap() = 964,
                    "vault_overflow" => {
                        **infos[5].try_borrow_mut_lamports().unwrap() = u64::MAX - 500
                    }
                    "owner" => infos[0].owner = &WRONG,
                    "data" => infos[0].data = infos[1].data.clone(),
                    "zero_minimum" | "slippage" => {
                        if let CoordinatorInstruction::SwapBuy { min_tokens_out, .. } =
                            &mut instruction
                        {
                            *min_tokens_out = if case == "zero_minimum" { 0 } else { 40 };
                        }
                    }
                    "quote" => {
                        if let CoordinatorInstruction::SwapBuy {
                            transfer_fee_quote, ..
                        } = &mut instruction
                        {
                            transfer_fee_quote.epoch = 1;
                        }
                    }
                    "zero_input" | "fee_dust" => {
                        if let CoordinatorInstruction::SwapBuy { gor_input, .. } = &mut instruction
                        {
                            *gor_input = if case == "zero_input" { 0 } else { 20 };
                        }
                    }
                    "token_deficit" => {
                        crate::token_transfer::tests::set_token_amount(&infos[6], 99).unwrap()
                    }
                    "token_overflow" => {
                        crate::token_transfer::tests::set_token_amount(&infos[7], u64::MAX).unwrap()
                    }
                    "gor_deficit" => {
                        **infos[5].try_borrow_mut_lamports().unwrap() =
                            solana_sysvar::rent::Rent::default().minimum_balance(GorVault::LEN)
                                + 1_499
                    }
                    "drained" => update::<GorVault>(&infos[5], |state| {
                        state.vault_state = VaultState::Drained
                    }),
                    "price_overflow" => {
                        update::<EnginePool>(&infos[3], |state| state.token_decimals = 19);
                        update::<Sovereign>(&infos[2], |state| state.token_decimals = 19);
                        let mut bytes = infos[4].try_borrow_mut_data().unwrap();
                        let mut mint = spl_token_2022::state::Mint::unpack(&bytes).unwrap();
                        mint.decimals = 19;
                        spl_token_2022::state::Mint::pack(mint, &mut bytes).unwrap();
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
                let data = instruction.encode().unwrap();
                let result = execute_coordinator_buy_with(
                    &coordinator,
                    &coordinator,
                    &engine,
                    &infos,
                    &data,
                    || {
                        if case == "rent" {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        }
                    },
                    |_, _, _, _| panic!("invalid preflight must not invoke: {case}"),
                );
                let expected = match case {
                    "rent" => RuntimeError::Program(ProgramError::UnsupportedSysvar),
                    "only_net_funds" => RuntimeError::Program(ProgramError::InsufficientFunds),
                    "vault_overflow" => {
                        RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow)
                    }
                    "owner" | "data" | "drained" => RuntimeError::AccountRelationship,
                    "zero_minimum" => RuntimeError::Program(ProgramError::InvalidArgument),
                    "slippage" => RuntimeError::Coordinator(CoordinatorError::SlippageExceeded),
                    "quote" => RuntimeError::TransferFeeQuoteStale,
                    "zero_input" | "fee_dust" => {
                        RuntimeError::Math(sovereign_engine_math::MathError::BuyNoFill)
                    }
                    "token_overflow" => RuntimeError::TokenCreditOverflow,
                    "price_overflow" => {
                        RuntimeError::Math(sovereign_engine_math::MathError::ArithmeticOverflow)
                    }
                    "token_deficit" => RuntimeError::TokenVaultInsolvent,
                    "gor_deficit" => RuntimeError::GorVaultInsolvent,
                    _ => unreachable!("unhandled preflight case: {case}"),
                };
                assert_eq!(result, Err(expected), "{case}");
                for (account, (lamports, bytes)) in infos.iter().zip(before) {
                    assert_eq!(account.lamports(), lamports);
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes);
                }
                if case == "rent" {
                    assert_eq!(
                        execute_coordinator_buy_checked(
                            &coordinator,
                            &coordinator,
                            &engine,
                            &infos,
                            &data
                        ),
                        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    );
                }
            });
        }
    }

    #[test]
    fn coordinator_buy_builds_canonical_engine_instruction_without_mutation() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |infos, coordinator, engine, _| {
                let before: alloc::vec::Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                let prepared = prepare_coordinator_buy(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &wire().encode().unwrap(),
                )
                .unwrap();
                assert_eq!(prepared.instruction().program_id, engine);
                assert_eq!(
                    EngineInstruction::decode(&prepared.instruction().data).unwrap(),
                    EngineInstruction::Buy {
                        gor_input: 1_000,
                        min_tokens_out: 39,
                        effective_fee_bps: 50,
                        transfer_fee_quote: TransferFeeQuote {
                            epoch: 0,
                            basis_points: 0,
                            maximum_fee: 0
                        },
                    }
                );
                let indices = [2, 3, 0, 4, 5, 6, 7, 8, 10, 13];
                assert_eq!(prepared.instruction().accounts.len(), indices.len());
                for (index, meta) in prepared.instruction().accounts.iter().enumerate() {
                    assert_eq!(meta.pubkey, *infos[indices[index]].key);
                    assert_eq!(meta.is_signer, [0, 2].contains(&index));
                    assert_eq!(meta.is_writable, [1, 2, 4, 5, 6, 9].contains(&index));
                }
                assert_eq!(
                    Pubkey::create_program_address(&prepared.signer_seeds(), &coordinator).unwrap(),
                    *infos[2].key
                );
                for (account, (lamports, bytes)) in infos.iter().zip(before) {
                    assert_eq!(account.lamports(), lamports);
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes);
                }
            });
        }
    }

    #[test]
    fn coordinator_buy_uses_current_policy_and_preserves_creator_configuration() {
        with_accounts(LEGACY_TOKEN_PROGRAM, |infos, coordinator, engine, _| {
            let prepare = |cap| {
                let mut instruction = wire();
                if let CoordinatorInstruction::SwapBuy {
                    max_swap_fee_bps, ..
                } = &mut instruction
                {
                    *max_swap_fee_bps = cap;
                }
                prepare_coordinator_buy(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &instruction.encode().unwrap(),
                )
            };
            assert!(prepare(50).is_ok());
            update::<ProtocolState>(&infos[1], |state| state.authorized_trader = [44; 32]);
            assert_eq!(
                prepare(50),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::UnauthorizedTrader
                ))
            );
            update::<Sovereign>(&infos[2], |state| {
                state.trading_mode = TradingMode::Public;
                state.creator_control_renounced = true;
            });
            assert!(prepare(50).is_ok());
            update::<ProtocolState>(&infos[1], |state| state.globally_paused = true);
            assert_eq!(
                prepare(50),
                Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused))
            );
            update::<ProtocolState>(&infos[1], |state| {
                state.globally_paused = false;
                state.authorized_trader = infos[0].key.to_bytes();
            });
            update::<Sovereign>(&infos[2], |state| {
                state.trading_mode = TradingMode::Restricted
            });
            assert!(prepare(50).is_ok());
            for (lifecycle, error) in [
                (Lifecycle::Paused, CoordinatorError::SovereignPaused),
                (Lifecycle::Closed, CoordinatorError::SovereignClosed),
            ] {
                update::<Sovereign>(&infos[2], |state| state.lifecycle = lifecycle);
                assert_eq!(prepare(50), Err(RuntimeError::Coordinator(error)));
            }
            update::<Sovereign>(&infos[2], |state| state.lifecycle = Lifecycle::Open);
            for (cap, effective) in [(10, 10), (100, 100), (2_000, 100)] {
                update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = cap);
                let sovereign_before = infos[2].try_borrow_data().unwrap().to_vec();
                let pool_before = infos[3].try_borrow_data().unwrap().to_vec();
                let prepared = prepare(100).unwrap();
                let EngineInstruction::Buy {
                    effective_fee_bps, ..
                } = EngineInstruction::decode(&prepared.instruction().data).unwrap()
                else {
                    panic!("wrong operation");
                };
                assert_eq!(effective_fee_bps, effective);
                assert_eq!(
                    prepare(effective - 1),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::SwapFeeExceedsTraderMaximum
                    ))
                );
                assert_eq!(&**infos[2].try_borrow_data().unwrap(), sovereign_before);
                assert_eq!(&**infos[3].try_borrow_data().unwrap(), pool_before);
            }
            for cap in [0, 15, 2_010] {
                update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = cap);
                assert_eq!(
                    prepare(2_000),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::InvalidMaximumSwapFee
                    ))
                );
            }
            update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = 100);
            for (fee, error) in [
                (0, CoordinatorError::SwapFeeOutOfRange),
                (2_010, CoordinatorError::SwapFeeOutOfRange),
                (15, CoordinatorError::SwapFeeIncrementInvalid),
            ] {
                update::<Sovereign>(&infos[2], |state| state.creator_swap_fee_bps = fee);
                update::<EnginePool>(&infos[3], |state| state.creator_swap_fee_bps = fee);
                assert_eq!(prepare(2_000), Err(RuntimeError::Coordinator(error)));
            }
            update::<Sovereign>(&infos[2], |state| state.creator_swap_fee_bps = 100);
            update::<EnginePool>(&infos[3], |state| state.creator_swap_fee_bps = 100);
            update::<ProtocolState>(&infos[1], |state| state.authorized_trader = [0; 32]);
            assert_eq!(
                prepare(100),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::InvalidAuthorizedTrader
                ))
            );
            update::<ProtocolState>(&infos[1], |state| {
                state.authorized_trader = infos[0].key.to_bytes()
            });
            update::<Sovereign>(&infos[2], |state| state.event_sequence = u64::MAX - 1);
            assert!(prepare(100).is_ok());
            update::<Sovereign>(&infos[2], |state| state.event_sequence = u64::MAX);
            assert_eq!(
                prepare(100),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::EventSequenceOverflow
                ))
            );
        });
    }

    #[test]
    fn coordinator_buy_rejects_substitutions_and_malformed_wire_without_mutation() {
        const WRONG: Pubkey = Pubkey::new_from_array([77; 32]);
        for case in [
            "caller",
            "coordinator",
            "count",
            "oversize",
            "unsigned",
            "protocol_key",
            "protocol_owner",
            "protocol_bump",
            "sovereign_key",
            "sovereign_owner",
            "sovereign_bump",
            "engine",
            "engine_executable",
            "system",
            "event",
            "coordinator_program",
            "token",
            "alias",
            "escalation",
            "page",
            "page_owner",
            "page_readonly",
            "pool_state",
            "operation",
            "truncated",
            "trailing",
        ] {
            with_accounts(LEGACY_TOKEN_PROGRAM, |infos, coordinator, engine, sell| {
                let mut changed = infos.to_vec();
                let mut payload = wire().encode().unwrap();
                let mut executing = coordinator;
                let mut expected_coordinator = coordinator;
                match case {
                    "caller" => executing = WRONG,
                    "coordinator" => expected_coordinator = WRONG,
                    "count" => changed.truncate(13),
                    "oversize" => changed.resize(63, infos[13].clone()),
                    "unsigned" => changed[0].is_signer = false,
                    "protocol_key" => changed[1].key = &WRONG,
                    "protocol_owner" => changed[1].owner = &WRONG,
                    "protocol_bump" => {
                        update::<ProtocolState>(&changed[1], |state| state.bump ^= 1)
                    }
                    "sovereign_key" => changed[2].key = &WRONG,
                    "sovereign_owner" => changed[2].owner = &WRONG,
                    "sovereign_bump" => update::<Sovereign>(&changed[2], |state| state.bump ^= 1),
                    "engine" => changed[9].key = &WRONG,
                    "engine_executable" => changed[9].executable = false,
                    "system" => changed[10].executable = false,
                    "event" => changed[11].key = &WRONG,
                    "coordinator_program" => changed[12].key = &WRONG,
                    "token" => changed[8].key = &WRONG,
                    "alias" => changed[7] = changed[0].clone(),
                    "escalation" => changed[2].is_signer = true,
                    "page" => changed[13].key = &WRONG,
                    "page_owner" => changed[13].owner = &WRONG,
                    "page_readonly" => changed[13].is_writable = false,
                    "pool_state" => update::<EnginePool>(&changed[3], |state| {
                        state.pool_state = EngineState::Paused
                    }),
                    "operation" => payload = sell.encode().unwrap(),
                    "truncated" => {
                        payload.pop();
                    }
                    "trailing" => payload.push(0),
                    _ => unreachable!(),
                }
                let before: alloc::vec::Vec<_> = changed
                    .iter()
                    .map(|account| {
                        (
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                assert!(
                    prepare_coordinator_buy(
                        &executing,
                        &expected_coordinator,
                        &engine,
                        &changed,
                        &payload
                    )
                    .is_err(),
                    "{case}"
                );
                for (account, (lamports, bytes)) in changed.iter().zip(before) {
                    assert_eq!(account.lamports(), lamports);
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes);
                }
            });
        }
        with_accounts(LEGACY_TOKEN_PROGRAM, |infos, coordinator, engine, _| {
            let held = infos[1].try_borrow_mut_data().unwrap();
            let mut changed = infos.to_vec();
            changed[1].owner = &WRONG;
            assert_eq!(
                prepare_coordinator_buy(
                    &coordinator,
                    &coordinator,
                    &engine,
                    &changed,
                    &wire().encode().unwrap()
                ),
                Err(RuntimeError::Abi(
                    sovereign_protocol_abi::AbiError::OwnerMismatch
                ))
            );
            drop(held);
        });
    }

    #[test]
    fn coordinator_buy_authenticates_ascending_pages_including_unused_suffix() {
        with_accounts(LEGACY_TOKEN_PROGRAM, |infos, coordinator, engine, _| {
            update::<EnginePool>(&infos[3], |state| {
                state.highest_allocated_page = 2;
                state.open_bin_array_count = 3;
            });
            let pool: EnginePool =
                crate::decode_runtime_account(&infos[3], infos[3].key, &engine).unwrap();
            let mut snapshots: alloc::vec::Vec<_> = infos
                .iter()
                .map(|account| {
                    (
                        *account.key,
                        *account.owner,
                        account.is_signer,
                        account.is_writable,
                        account.executable,
                        account.lamports(),
                        account.try_borrow_data().unwrap().to_vec(),
                    )
                })
                .collect();
            for page_index in [1, 2] {
                let pda = EnginePda::BinArray {
                    sovereign: &pool.sovereign,
                    page_index,
                }
                .derive(&engine.to_bytes())
                .unwrap();
                let mut page = BinArray {
                    sovereign: pool.sovereign,
                    engine_pool: infos[3].key.to_bytes(),
                    rent_refund_recipient: [9; 32],
                    page_index,
                    initialized_bins: 128,
                    account_version: 1,
                    bump: pda.bump,
                    bins: [Bin {
                        original_capacity: 0,
                        tokens_remaining: 0,
                        gor_locked: 0,
                    }; 128],
                };
                for (offset, bin) in page.bins.iter_mut().enumerate() {
                    let capacity = sovereign_engine_math::bin_capacity(
                        pool.bin_zero_capacity,
                        (page_index * 128 + offset as u32) as u16,
                    )
                    .unwrap();
                    *bin = Bin {
                        original_capacity: capacity,
                        tokens_remaining: capacity,
                        gor_locked: 0,
                    };
                }
                snapshots.push((
                    Pubkey::new_from_array(pda.address),
                    engine,
                    false,
                    true,
                    false,
                    1,
                    encode_account(&page).unwrap(),
                ));
            }
            let extended: alloc::vec::Vec<_> = snapshots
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
            let data = wire().encode().unwrap();
            let prepare = |accounts: &[AccountInfo<'_>]| {
                prepare_coordinator_buy(&coordinator, &coordinator, &engine, accounts, &data)
            };
            let full = prepare(&extended).unwrap();
            assert_eq!(full.instruction().accounts.len(), 12);
            for (meta, account) in full.instruction().accounts[9..].iter().zip(&extended[13..]) {
                assert_eq!(meta.pubkey, *account.key);
                assert!(meta.is_writable);
                assert!(!meta.is_signer);
            }
            assert!(prepare(&extended[..14]).is_ok());
            for order in [[14, 13, 15], [13, 15, 14], [13, 13, 14]] {
                let mut changed = extended[..13].to_vec();
                changed.extend(order.iter().map(|index| extended[*index].clone()));
                assert!(prepare(&changed).is_err());
            }
            let mut gap = extended[..14].to_vec();
            gap.push(extended[15].clone());
            assert!(prepare(&gap).is_err());
            update::<BinArray>(&extended[15], |page| page.bins[127].original_capacity += 1);
            assert_eq!(prepare(&extended), Err(RuntimeError::BinAccountingMismatch));
            assert!(prepare(&extended[..15]).is_ok());
        });
    }
}
