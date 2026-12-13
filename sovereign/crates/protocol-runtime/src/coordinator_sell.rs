use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    account_metas::MetaError,
    accounts::{Lifecycle, ProtocolState, TradingMode},
    errors::CoordinatorError,
    instructions::{CoordinatorInstruction, EngineInstruction},
    pda::CoordinatorPda,
};

use crate::{decode_runtime_account, RuntimeError};

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Emit the canonical event and advance its sequence, or propagate an error for rollback"]
pub struct VerifiedCoordinatorSell {
    returned: sovereign_protocol_abi::return_data::Sell,
    event: sovereign_protocol_abi::events::SellExecuted,
    sovereign_before: Vec<u8>,
    coordinator: Pubkey,
}

impl VerifiedCoordinatorSell {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::Sell {
        &self.returned
    }
}

pub fn execute_coordinator_sell_checked(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<VerifiedCoordinatorSell, RuntimeError> {
    execute_coordinator_sell_with(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        crate::sysvars::read_rent,
        crate::cpi::invoke_engine_checked,
    )
}

pub fn execute_coordinator_sell(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<sovereign_protocol_abi::events::SellExecuted, RuntimeError> {
    crate::swap_profile_checkpoint("swap.sell.start");
    let prepared = prepare_coordinator_sell(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
    )?;
    let clock = crate::sysvars::read_clock()?;
    crate::swap_profile_checkpoint("swap.sell.prepared");
    let verified = execute_coordinator_sell_prepared_with(
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        &prepared,
        crate::sysvars::read_rent,
        crate::cpi::invoke_engine_checked,
    )?;
    complete_sell_event(
        executing_program,
        accounts,
        verified,
        &clock,
        |instruction, infos, seeds| {
            solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
        },
    )
}

pub fn process_sell_event_cpi(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    validate_event_cpi_authority(executing_program, expected_coordinator, accounts)?;
    sovereign_protocol_abi::events::SellExecuted::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

pub(crate) fn validate_event_cpi_authority(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    if executing_program != expected_coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 1 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let authority = &accounts[0];
    let expected = CoordinatorPda::EventAuthority
        .derive(&expected_coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if authority.key.to_bytes() != expected.address {
        return Err(RuntimeError::AccountRelationship);
    }
    if !authority.is_signer {
        return Err(RuntimeError::Program(
            solana_program_error::ProgramError::MissingRequiredSignature,
        ));
    }
    if authority.is_writable || authority.executable {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

#[inline(never)]
fn complete_sell_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    verified: VerifiedCoordinatorSell,
    clock: &solana_sysvar::clock::Clock,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<sovereign_protocol_abi::events::SellExecuted, RuntimeError> {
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
    let current: sovereign_protocol_abi::accounts::Sovereign =
        decode_runtime_account(&accounts[2], accounts[2].key, &verified.coordinator)?;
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
    let data = event.encode_cpi().map_err(RuntimeError::Abi)?;
    let next_bytes = sovereign_protocol_abi::encode_account(&next).map_err(RuntimeError::Abi)?;
    let instruction = Instruction {
        program_id: verified.coordinator,
        accounts: alloc::vec![AccountMeta::new_readonly(*accounts[11].key, true)],
        data,
    };
    accounts[2]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&next_bytes);
    invoke(
        &instruction,
        &[accounts[11].clone(), accounts[12].clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )?;
    crate::swap_profile_checkpoint("swap.sell.done");
    Ok(event)
}

#[derive(Debug, PartialEq)]
pub(crate) struct ExpectedAccount {
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) lamports: u64,
    pub(crate) owner: Pubkey,
    pub(crate) executable: bool,
}

fn execute_coordinator_sell_with(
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
    ) -> Result<sovereign_protocol_abi::return_data::Sell, RuntimeError>,
) -> Result<VerifiedCoordinatorSell, RuntimeError> {
    let prepared = prepare_coordinator_sell(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
    )?;
    execute_coordinator_sell_prepared_with(
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        &prepared,
        read_rent,
        invoke,
    )
}

struct SellEventContext {
    sovereign_id: u64,
    event_sequence: u64,
    token_mint: [u8; 32],
    token_program: [u8; 32],
    trading_mode: TradingMode,
    creator_swap_fee_bps: u16,
    protocol_max_swap_fee_bps: u16,
    min_gor_out: u64,
    max_swap_fee_bps: u16,
    effective_fee_bps: u16,
}

struct StagedCoordinatorSell {
    expected: Vec<ExpectedAccount>,
    expected_return: sovereign_protocol_abi::return_data::Sell,
    event: SellEventContext,
}

#[inline(never)]
fn execute_coordinator_sell_prepared_with(
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    prepared: &PreparedCoordinatorSell,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    invoke: impl FnOnce(
        &Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
        &crate::cpi::ExpectedEngineReturn,
    ) -> Result<sovereign_protocol_abi::return_data::Sell, RuntimeError>,
) -> Result<VerifiedCoordinatorSell, RuntimeError> {
    let staged = stage_coordinator_sell(
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        prepared,
        read_rent,
    )?;
    crate::swap_profile_checkpoint("swap.sell.staged");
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
            sovereign: *accounts[2].key,
            engine_pool: *accounts[3].key,
        },
    )?;
    crate::swap_profile_checkpoint("swap.sell.invoked");
    verify_coordinator_sell(expected_coordinator, accounts, returned, staged)
}

#[inline(never)]
fn stage_coordinator_sell(
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    prepared: &PreparedCoordinatorSell,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<StagedCoordinatorSell, RuntimeError> {
    use sovereign_protocol_abi::{
        accounts::VaultState,
        encode_account,
        return_data::{EngineStateSnapshot, Sell},
    };
    let sovereign_before: sovereign_protocol_abi::accounts::Sovereign =
        decode_runtime_account(&accounts[2], accounts[2].key, expected_coordinator)?;
    let protocol: ProtocolState =
        decode_runtime_account(&accounts[1], accounts[1].key, expected_coordinator)?;
    let CoordinatorInstruction::SwapSell {
        max_swap_fee_bps, ..
    } = CoordinatorInstruction::decode(data).map_err(RuntimeError::Abi)?
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    let EngineInstruction::Sell {
        token_input,
        min_gor_out,
        effective_fee_bps,
        transfer_fee_quote,
    } = EngineInstruction::decode(&prepared.instruction.data).map_err(RuntimeError::Abi)?
    else {
        return Err(RuntimeError::OperationMismatch);
    };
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
    let source = crate::token_vault::load_wallet_token_snapshot(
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
    crate::swap_profile_checkpoint("swap.sell.accounts");
    let plan = loaded.plan_with_fee(active_fee.for_gross(token_input)?.net, effective_fee_bps)?;
    if plan.amounts.net_gor_output < min_gor_out {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SlippageExceeded,
        ));
    }
    let end_bin = u32::from(
        plan.next_active_bin
            .ok_or(RuntimeError::SellCursorUnresolved)?,
    );
    let transfer = active_fee
        .plan_exact_net_transfer(plan.net_tokens, token_input, source, vault.snapshot())
        .map_err(|error| {
            if error == RuntimeError::TokenCreditOverflow {
                RuntimeError::TokenSurplusRequiresSweep
            } else {
                error
            }
        })?;
    let amounts = transfer.amounts();
    let overflow = || RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow);
    let mut pool =
        crate::token_transfer::prepare_inbound_token_settlement(loaded.pool(), plan.net_tokens)?;
    pool.principal_gor_reserve = pool
        .principal_gor_reserve
        .checked_sub(plan.gross_gor_payout)
        .ok_or_else(overflow)?;
    pool.unclaimed_creator_fees = pool
        .unclaimed_creator_fees
        .checked_add(plan.amounts.engine_fee)
        .ok_or_else(overflow)?;
    pool.cumulative_creator_fees_accrued = pool
        .cumulative_creator_fees_accrued
        .saturating_add(plan.amounts.engine_fee);
    pool.active_bin = end_bin;
    let mut gor_state = gor.vault;
    gor_state.accounted_principal_gor = pool.principal_gor_reserve;
    gor_state.accounted_creator_fees = pool.unclaimed_creator_fees;
    crate::swap_profile_checkpoint("swap.sell.planned");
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
        .checked_add(plan.amounts.net_gor_output)
        .ok_or_else(overflow)?;
    expected[5].lamports = expected[5]
        .lamports
        .checked_sub(plan.amounts.net_gor_output)
        .ok_or_else(overflow)?;
    expected[3].data = Some(encode_account(&pool).map_err(RuntimeError::Abi)?);
    expected[5].data = Some(encode_account(&gor_state).map_err(RuntimeError::Abi)?);
    let destination_amount = vault
        .balances
        .spendable_tokens
        .checked_add(amounts.net)
        .ok_or_else(overflow)?;
    let destination_withheld = vault
        .balances
        .withheld_tokens
        .checked_add(amounts.withheld)
        .ok_or_else(overflow)?;
    let source_amount = source
        .balances
        .spendable_tokens
        .checked_sub(amounts.gross)
        .ok_or_else(overflow)?;
    update_expected_token(
        &mut expected[6],
        accounts[8].key,
        destination_amount,
        destination_withheld,
        amounts.withheld != 0,
    )?;
    update_expected_token(
        &mut expected[7],
        accounts[8].key,
        source_amount,
        source.balances.withheld_tokens,
        false,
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
    let expected_return = Sell {
        requested_gross_tokens: token_input,
        gross_tokens_debited: amounts.gross,
        token_transfer_fee: amounts.withheld,
        net_tokens_credited: amounts.net,
        gross_tokens_untransferred: token_input
            .checked_sub(amounts.gross)
            .ok_or_else(overflow)?,
        fee_epoch: transfer_fee_quote.epoch,
        fee_bps: transfer_fee_quote.basis_points,
        maximum_fee: transfer_fee_quote.maximum_fee,
        gross_gor_payout: plan.gross_gor_payout,
        engine_fee: plan.amounts.engine_fee,
        net_gor_received: plan.amounts.net_gor_output,
        pre_fee_price: sovereign_engine_math::price(
            u128::from(plan.gross_gor_payout),
            amounts.net,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        effective_price: sovereign_engine_math::price(
            u128::from(plan.amounts.net_gor_output),
            amounts.gross,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Math)?,
        start_bin: loaded.pool().active_bin,
        end_bin,
        start_page: loaded.pool().active_bin / 128,
        end_page: end_bin / 128,
        is_partial: amounts.gross < token_input,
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
            actual_spendable_token_vault_balance: destination_amount,
            token_vault_withheld_amount: destination_withheld,
            active_bin: end_bin,
            active_page: end_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    };
    Ok(StagedCoordinatorSell {
        expected,
        expected_return,
        event: SellEventContext {
            sovereign_id: sovereign_before.sovereign_id,
            event_sequence: sovereign_before.event_sequence,
            token_mint: sovereign_before.token_mint,
            token_program: sovereign_before.token_program,
            trading_mode: sovereign_before.trading_mode,
            creator_swap_fee_bps: sovereign_before.creator_swap_fee_bps,
            protocol_max_swap_fee_bps: protocol.max_swap_fee_bps,
            min_gor_out,
            max_swap_fee_bps,
            effective_fee_bps,
        },
    })
}

#[inline(never)]
fn verify_coordinator_sell(
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    returned: sovereign_protocol_abi::return_data::Sell,
    mut staged: StagedCoordinatorSell,
) -> Result<VerifiedCoordinatorSell, RuntimeError> {
    if returned != staged.expected_return {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::EngineStateMismatch,
        ));
    }
    for (account, expected) in accounts.iter().zip(&staged.expected) {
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
    crate::swap_profile_checkpoint("swap.sell.verified");
    let snapshot = &returned.snapshot;
    let context = staged.event;
    let event = sovereign_protocol_abi::events::SellExecuted {
        header: sovereign_protocol_abi::events::SovereignEventHeader {
            event_version: 1,
            sovereign_id: context.sovereign_id,
            sovereign: accounts[2].key.to_bytes(),
            engine_pool: accounts[3].key.to_bytes(),
            sequence: context.event_sequence,
            slot: 0,
            unix_timestamp: 0,
        },
        trader: accounts[0].key.to_bytes(),
        token_mint: context.token_mint,
        token_program: context.token_program,
        trading_mode: context.trading_mode,
        requested_gross_tokens: returned.requested_gross_tokens,
        min_gor_out: context.min_gor_out,
        max_swap_fee_bps: context.max_swap_fee_bps,
        gross_tokens_debited: returned.gross_tokens_debited,
        token_transfer_fee: returned.token_transfer_fee,
        net_tokens_credited: returned.net_tokens_credited,
        gross_tokens_untransferred: returned.gross_tokens_untransferred,
        fee_epoch: returned.fee_epoch,
        fee_bps: returned.fee_bps,
        maximum_fee: returned.maximum_fee,
        gross_gor_payout: returned.gross_gor_payout,
        engine_fee: returned.engine_fee,
        net_gor_received: returned.net_gor_received,
        creator_swap_fee_bps: context.creator_swap_fee_bps,
        protocol_max_swap_fee_bps: context.protocol_max_swap_fee_bps,
        effective_swap_fee_bps: context.effective_fee_bps,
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
    Ok(VerifiedCoordinatorSell {
        returned,
        event,
        sovereign_before: staged.expected[2]
            .data
            .take()
            .ok_or(RuntimeError::AccountRelationship)?,
        coordinator: *expected_coordinator,
    })
}

pub(crate) fn update_expected_token(
    expected: &mut ExpectedAccount,
    program: &Pubkey,
    amount: u64,
    withheld: u64,
    update_withheld: bool,
) -> Result<(), RuntimeError> {
    use solana_program_pack::Pack;
    use spl_token_2022::{
        extension::{
            transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, PodStateWithExtensionsMut,
        },
        pod::{PodAccount, PodCOption},
        state::Account,
    };
    let data = expected
        .data
        .as_mut()
        .ok_or(RuntimeError::TokenAccountPolicy)?;
    if program == &sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM {
        let mut state = Account::unpack(data).map_err(RuntimeError::Program)?;
        if amount < state.amount && state.delegate == Some(state.owner).into() {
            state.delegated_amount = state
                .delegated_amount
                .checked_sub(state.amount - amount)
                .ok_or(RuntimeError::InsufficientTokenBalance)?;
            if state.delegated_amount == 0 {
                state.delegate = None.into();
            }
        }
        state.amount = amount;
        Account::pack(state, data).map_err(RuntimeError::Program)?;
    } else {
        let mut state =
            PodStateWithExtensionsMut::<PodAccount>::unpack(data).map_err(RuntimeError::Program)?;
        let before = u64::from(state.base.amount);
        if amount < before && state.base.delegate == PodCOption::some(state.base.owner) {
            let remaining = u64::from(state.base.delegated_amount)
                .checked_sub(before - amount)
                .ok_or(RuntimeError::InsufficientTokenBalance)?;
            state.base.delegated_amount = remaining.into();
            if remaining == 0 {
                state.base.delegate = PodCOption::none();
            }
        }
        state.base.amount = amount.into();
        if update_withheld {
            state
                .get_extension_mut::<TransferFeeAmount>()
                .map_err(RuntimeError::Program)?
                .withheld_amount = withheld.into();
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Preflight is not execution; invoke, validate measured results, and emit the event atomically"]
pub struct PreparedCoordinatorSell {
    instruction: Instruction,
    sovereign_id: [u8; 8],
    sovereign_bump: [u8; 1],
    loaded: Box<crate::bin_pages::LoadedSellBins>,
}

impl PreparedCoordinatorSell {
    pub fn instruction(&self) -> &Instruction {
        &self.instruction
    }

    pub fn signer_seeds(&self) -> [&[u8]; 3] {
        [b"sovereign", &self.sovereign_id, &self.sovereign_bump]
    }
}

pub fn prepare_coordinator_sell(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedCoordinatorSell, RuntimeError> {
    let instruction =
        crate::decode_coordinator_instruction(executing_program, expected_coordinator, data)?;
    let CoordinatorInstruction::SwapSell {
        token_input,
        min_gor_out,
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
    let loaded = crate::bin_pages::load_sell_bins(
        &accounts[3],
        &accounts[13..],
        expected_engine,
        expected_coordinator,
        accounts[2].key,
    )?;
    let engine = EngineInstruction::Sell {
        token_input,
        min_gor_out,
        effective_fee_bps,
        transfer_fee_quote,
    };
    Ok(PreparedCoordinatorSell {
        instruction: build_swap_instruction(expected_engine, accounts, &engine)?,
        sovereign_id: sovereign.sovereign_id.to_le_bytes(),
        sovereign_bump: [sovereign.bump],
        loaded: Box::new(loaded),
    })
}

pub(crate) fn prepare_swap_policy(
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    instruction: &CoordinatorInstruction,
    max_swap_fee_bps: u16,
) -> Result<(sovereign_protocol_abi::accounts::Sovereign, u16), RuntimeError> {
    if !(14..=62).contains(&accounts.len()) {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&expected_coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState = decode_runtime_account(
        &accounts[1],
        &Pubkey::new_from_array(protocol_pda.address),
        expected_coordinator,
    )?;
    protocol_pda
        .validate(&accounts[1].key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    let sovereign = crate::load_linked_sovereign(
        &accounts[2],
        &accounts[3],
        expected_engine,
        expected_coordinator,
    )?;
    let event = CoordinatorPda::EventAuthority
        .derive(&expected_coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let mut expected = alloc::vec![
        accounts[0].key.to_bytes(),
        protocol_pda.address,
        accounts[2].key.to_bytes(),
        sovereign.engine_pool,
        sovereign.token_mint,
        sovereign.engine_gor_vault,
        sovereign.engine_token_vault,
        accounts[7].key.to_bytes(),
        sovereign.token_program,
        expected_engine.to_bytes(),
        [0; 32],
        event.address,
        expected_coordinator.to_bytes(),
    ];
    expected.extend(accounts[13..].iter().map(|account| account.key.to_bytes()));
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused));
    }
    match sovereign.lifecycle {
        Lifecycle::Open => (),
        Lifecycle::Paused => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignPaused))
        }
        Lifecycle::Closed => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignClosed))
        }
    }
    validate_trader_access(&protocol, sovereign.trading_mode, accounts[0].key)?;
    if !(10..=2_000).contains(&protocol.max_swap_fee_bps)
        || !protocol.max_swap_fee_bps.is_multiple_of(10)
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidMaximumSwapFee,
        ));
    }
    if !(10..=2_000).contains(&sovereign.creator_swap_fee_bps) {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SwapFeeOutOfRange,
        ));
    }
    if !sovereign.creator_swap_fee_bps.is_multiple_of(10) {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SwapFeeIncrementInvalid,
        ));
    }
    let effective_fee_bps = sovereign
        .creator_swap_fee_bps
        .min(protocol.max_swap_fee_bps);
    if effective_fee_bps > max_swap_fee_bps {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SwapFeeExceedsTraderMaximum,
        ));
    }
    sovereign
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            CoordinatorError::EventSequenceOverflow,
        ))?;
    Ok((sovereign, effective_fee_bps))
}

pub(crate) fn validate_trader_access(
    protocol: &ProtocolState,
    trading_mode: TradingMode,
    trader: &Pubkey,
) -> Result<(), RuntimeError> {
    if protocol.authorized_trader == [0; 32] {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidAuthorizedTrader,
        ));
    }
    if trading_mode == TradingMode::Restricted && trader.to_bytes() != protocol.authorized_trader {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::UnauthorizedTrader,
        ));
    }
    Ok(())
}

pub(crate) fn build_swap_instruction(
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    engine: &EngineInstruction,
) -> Result<Instruction, RuntimeError> {
    let schema = engine.account_schema();
    let mut metas = Vec::with_capacity(accounts.len() - 4);
    metas.extend(
        [2, 3, 0, 4, 5, 6, 7, 8, 10]
            .iter()
            .zip(schema.declared)
            .map(|(index, spec)| AccountMeta {
                pubkey: *accounts[*index].key,
                is_signer: spec.privileges.signer,
                is_writable: spec.privileges.writable,
            }),
    );
    metas.extend(
        accounts[13..]
            .iter()
            .map(|account| AccountMeta::new(*account.key, false)),
    );
    Ok(Instruction {
        program_id: *expected_engine,
        accounts: metas,
        data: engine.encode().map_err(RuntimeError::Abi)?,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sovereign_protocol_abi::{
        accounts::Sovereign,
        decode_account, discriminator, encode_account,
        instructions::TransferFeeQuote,
        pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
        AccountLayout, AccountView,
    };

    fn blank<Account: AccountLayout>() -> Account {
        let mut data = alloc::vec![0; Account::LEN];
        data[..8].copy_from_slice(&discriminator("account", Account::NAME));
        data[Account::VERSION_OFFSET] = 1;
        decode_account(
            AccountView {
                address: &[0; 32],
                owner: &[0; 32],
                data: &data,
            },
            &[0; 32],
            &[0; 32],
        )
        .unwrap()
    }

    pub(crate) fn with_accounts(
        program: Pubkey,
        test: impl FnOnce(&[AccountInfo<'_>], Pubkey, Pubkey, CoordinatorInstruction),
    ) {
        crate::token_transfer::tests::with_planned_sell(
            program,
            "normal",
            |inbound, page, request| {
                let coordinator = request.coordinator_program;
                let engine = request.engine_program;
                let pool = crate::load_engine_pool(
                    inbound.pool,
                    &engine,
                    &coordinator,
                    &request.sovereign,
                )
                .unwrap();
                let protocol_pda = CoordinatorPda::ProtocolState
                    .derive(&coordinator.to_bytes())
                    .unwrap();
                let sovereign_pda = CoordinatorPda::Sovereign { sovereign_id: 7 }
                    .derive(&coordinator.to_bytes())
                    .unwrap();
                let event = CoordinatorPda::EventAuthority
                    .derive(&coordinator.to_bytes())
                    .unwrap();
                let mut protocol: ProtocolState = blank();
                protocol.bump = protocol_pda.bump;
                protocol.authorized_trader = inbound.transfer.authority.key.to_bytes();
                protocol.max_swap_fee_bps = 50;
                let mut sovereign: Sovereign = blank();
                sovereign.bump = sovereign_pda.bump;
                sovereign.sovereign_id = 7;
                sovereign.engine_pool = inbound.pool.key.to_bytes();
                sovereign.engine_gor_vault = pool.gor_vault;
                sovereign.engine_token_vault = pool.token_vault;
                sovereign.creator = pool.creator;
                sovereign.token_mint = pool.token_mint;
                sovereign.token_program = pool.token_program;
                sovereign.token_decimals = pool.token_decimals;
                sovereign.base_price = pool.base_price;
                sovereign.initial_spendable_inventory = pool.initial_spendable_inventory;
                sovereign.creator_swap_fee_bps = pool.creator_swap_fee_bps;
                let gor = sovereign_protocol_abi::accounts::GorVault {
                    account_version: 1,
                    bump: pool.gor_vault_bump,
                    vault_state: sovereign_protocol_abi::accounts::VaultState::Active,
                    sovereign: request.sovereign.to_bytes(),
                    engine_pool: inbound.pool.key.to_bytes(),
                    rent_refund_recipient: [9; 32],
                    accounted_principal_gor: pool.principal_gor_reserve,
                    accounted_creator_fees: pool.unclaimed_creator_fees,
                };
                let keys = [
                    *inbound.transfer.authority.key,
                    Pubkey::new_from_array(protocol_pda.address),
                    request.sovereign,
                    *inbound.pool.key,
                    *inbound.transfer.mint.key,
                    Pubkey::new_from_array(pool.gor_vault),
                    *inbound.transfer.destination.key,
                    *inbound.transfer.source.key,
                    program,
                    engine,
                    Pubkey::default(),
                    Pubkey::new_from_array(event.address),
                    coordinator,
                    *page.key,
                ];
                let owners = [
                    Pubkey::default(),
                    coordinator,
                    coordinator,
                    engine,
                    program,
                    engine,
                    program,
                    program,
                    Pubkey::default(),
                    Pubkey::default(),
                    Pubkey::default(),
                    coordinator,
                    Pubkey::default(),
                    engine,
                ];
                let mut buffers = [
                    alloc::vec![],
                    encode_account(&protocol).unwrap(),
                    encode_account(&sovereign).unwrap(),
                    inbound.pool.try_borrow_data().unwrap().to_vec(),
                    inbound.transfer.mint.try_borrow_data().unwrap().to_vec(),
                    encode_account(&gor).unwrap(),
                    inbound
                        .transfer
                        .destination
                        .try_borrow_data()
                        .unwrap()
                        .to_vec(),
                    inbound.transfer.source.try_borrow_data().unwrap().to_vec(),
                    alloc::vec![],
                    alloc::vec![],
                    alloc::vec![],
                    alloc::vec![],
                    alloc::vec![],
                    page.try_borrow_data().unwrap().to_vec(),
                ];
                let mut balances = [1; 14];
                balances[5] = solana_sysvar::rent::Rent::default()
                    .minimum_balance(sovereign_protocol_abi::accounts::GorVault::LEN)
                    + pool.principal_gor_reserve
                    + pool.unclaimed_creator_fees
                    + 7;
                let infos: Vec<_> = keys
                    .iter()
                    .zip(&owners)
                    .zip(buffers.iter_mut())
                    .zip(balances.iter_mut())
                    .enumerate()
                    .map(|(index, (((key, owner), data), balance))| {
                        AccountInfo::new(
                            key,
                            index == 0,
                            [0, 2, 3, 5, 6, 7, 13].contains(&index),
                            balance,
                            data,
                            owner,
                            [8, 9, 10, 12].contains(&index),
                            0,
                        )
                    })
                    .collect();
                test(
                    &infos,
                    coordinator,
                    engine,
                    CoordinatorInstruction::SwapSell {
                        token_input: 9,
                        min_gor_out: 1_493,
                        max_swap_fee_bps: 50,
                        transfer_fee_quote: TransferFeeQuote {
                            epoch: 0,
                            basis_points: 0,
                            maximum_fee: 0,
                        },
                    },
                );
            },
        );
    }

    pub(crate) fn with_page_count(
        program: Pubkey,
        page_count: u32,
        test: impl FnOnce(&[AccountInfo<'_>], Pubkey, Pubkey, CoordinatorInstruction),
    ) {
        assert!((1..=49).contains(&page_count));
        with_accounts(program, |infos, coordinator, engine, instruction| {
            use sovereign_protocol_abi::accounts::{Bin, BinArray, EnginePool};

            update::<EnginePool>(&infos[3], |pool| {
                pool.highest_allocated_page = page_count - 1;
                pool.open_bin_array_count = page_count;
            });
            let pool: EnginePool =
                decode_runtime_account(&infos[3], infos[3].key, &engine).unwrap();
            let template: BinArray =
                decode_runtime_account(&infos[13], infos[13].key, &engine).unwrap();
            let mut keys: Vec<_> = infos.iter().map(|account| *account.key).collect();
            let mut owners: Vec<_> = infos.iter().map(|account| *account.owner).collect();
            let mut balances: Vec<_> = infos.iter().map(AccountInfo::lamports).collect();
            let mut buffers: Vec<_> = infos
                .iter()
                .map(|account| account.try_borrow_data().unwrap().to_vec())
                .collect();
            for page_index in 1..page_count {
                let canonical = sovereign_protocol_abi::pda::EnginePda::BinArray {
                    sovereign: &pool.sovereign,
                    page_index,
                }
                .derive(&engine.to_bytes())
                .unwrap();
                let mut page = template.clone();
                page.page_index = page_index;
                page.bump = canonical.bump;
                page.initialized_bins = (pool.total_bins - page_index * 128).min(128) as u16;
                page.bins.fill(Bin {
                    original_capacity: 0,
                    tokens_remaining: 0,
                    gor_locked: 0,
                });
                for offset in 0..page.initialized_bins {
                    let capacity = sovereign_engine_math::bin_capacity(
                        pool.bin_zero_capacity,
                        (page_index * 128 + u32::from(offset)) as u16,
                    )
                    .unwrap();
                    page.bins[usize::from(offset)] = Bin {
                        original_capacity: capacity,
                        tokens_remaining: capacity,
                        gor_locked: 0,
                    };
                }
                keys.push(Pubkey::new_from_array(canonical.address));
                owners.push(engine);
                balances.push(1);
                buffers.push(encode_account(&page).unwrap());
            }
            let expanded: Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut buffers)
                .zip(&mut balances)
                .enumerate()
                .map(|(index, (((key, owner), data), balance))| {
                    AccountInfo::new(
                        key,
                        index == 0,
                        [0, 2, 3, 5, 6, 7].contains(&index) || index >= 13,
                        balance,
                        data,
                        owner,
                        [8, 9, 10, 12].contains(&index),
                        0,
                    )
                })
                .collect();
            test(&expanded, coordinator, engine, instruction);
        });
    }

    pub(crate) fn execute_fixture_sell(
        infos: &[AccountInfo<'_>],
        coordinator: &Pubkey,
        engine: &Pubkey,
        instruction: &CoordinatorInstruction,
    ) -> Result<sovereign_protocol_abi::return_data::Sell, RuntimeError> {
        execute_coordinator_sell_with(
            coordinator,
            coordinator,
            engine,
            infos,
            &instruction.encode().unwrap(),
            || Ok(solana_sysvar::rent::Rent::default()),
            |cpi, inner, _, _| {
                crate::sell_settlement::tests::simulate_no_fee_engine_sell(cpi, inner, coordinator)
            },
        )
        .map(|verified| verified.returned().clone())
    }

    pub(crate) fn with_buy_page_boundary(
        program: Pubkey,
        test: impl FnOnce(&[AccountInfo<'_>], Pubkey, Pubkey, CoordinatorInstruction),
    ) {
        use sovereign_protocol_abi::accounts::{BinArray, EnginePool};

        with_page_count(program, 2, |infos, coordinator, engine, instruction| {
            update::<EnginePool>(&infos[3], |pool| pool.active_bin = 127);
            update::<BinArray>(&infos[13], |page| {
                let exposure = page.bins[1].original_capacity - page.bins[1].tokens_remaining;
                let principal = page.bins[1].gor_locked;
                page.bins[1].tokens_remaining = page.bins[1].original_capacity;
                page.bins[1].gor_locked = 0;
                page.bins[127].tokens_remaining -= exposure;
                page.bins[127].gor_locked = principal;
            });
            test(infos, coordinator, engine, instruction);
        });
    }

    pub(crate) fn with_many_bin_buy(
        program: Pubkey,
        reserve: u64,
        test: impl FnOnce(&[AccountInfo<'_>], Pubkey, Pubkey, CoordinatorInstruction),
    ) {
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::accounts::EnginePool;
        use spl_token_2022::state::Account;

        assert!(reserve > 100);
        with_buy_page_boundary(program, |infos, coordinator, engine, instruction| {
            let increase = reserve - 100;
            update::<EnginePool>(&infos[3], |pool| {
                pool.spendable_token_reserve += increase;
                pool.initial_spendable_inventory += increase;
            });
            update::<Sovereign>(&infos[2], |state| {
                state.initial_spendable_inventory += increase;
            });
            {
                let mut data = infos[6].try_borrow_mut_data().unwrap();
                let mut token = Account::unpack_from_slice(&data[..Account::LEN]).unwrap();
                token.amount += increase;
                token.pack_into_slice(&mut data[..Account::LEN]);
            }
            test(infos, coordinator, engine, instruction);
        });
    }

    pub(crate) fn with_creation_planned_pool(
        program: Pubkey,
        decimals: u8,
        inventory: u64,
        base_price: u64,
        test: impl FnOnce(&[AccountInfo<'_>], Pubkey, Pubkey, CoordinatorInstruction),
    ) {
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::pda::EnginePda;
        use spl_token_2022::state::{Account, Mint};

        with_accounts(program, |infos, coordinator, engine, instruction| {
            let sovereign = CoordinatorPda::Sovereign { sovereign_id: 7 }
                .derive(&coordinator.to_bytes())
                .unwrap();
            let engine_pool = EnginePda::EnginePool {
                sovereign: &sovereign.address,
            }
            .derive(&engine.to_bytes())
            .unwrap();
            let plan = crate::creation::InitialEngineStateInputs {
                addresses: crate::engine_initialization::EngineInitializationAddresses {
                    sovereign,
                    engine_pool,
                    token_vault: EnginePda::TokenVault {
                        engine_pool: &engine_pool.address,
                    }
                    .derive(&engine.to_bytes())
                    .unwrap(),
                    gor_vault: EnginePda::GorVault {
                        engine_pool: &engine_pool.address,
                    }
                    .derive(&engine.to_bytes())
                    .unwrap(),
                    page_zero: EnginePda::BinArray {
                        sovereign: &sovereign.address,
                        page_index: 0,
                    }
                    .derive(&engine.to_bytes())
                    .unwrap(),
                },
                creator: *infos[0].key,
                coordinator_program: coordinator,
                token_mint: infos[4].key.to_bytes(),
                token_program: program.to_bytes(),
                token_decimals: decimals,
                base_price,
                requested_inventory: inventory,
                minimum_inventory: inventory,
            }
            .plan(inventory)
            .unwrap();
            for (index, bytes) in [
                (3, encode_account(plan.pool()).unwrap()),
                (5, encode_account(plan.gor_vault()).unwrap()),
                (13, encode_account(plan.page_zero()).unwrap()),
            ] {
                infos[index]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&bytes);
            }
            update::<Sovereign>(&infos[2], |state| {
                state.creator = plan.pool().creator;
                state.token_decimals = decimals;
                state.base_price = base_price;
                state.initial_spendable_inventory = inventory;
                state.creator_swap_fee_bps = plan.pool().creator_swap_fee_bps;
            });
            **infos[5].try_borrow_mut_lamports().unwrap() =
                solana_sysvar::rent::Rent::default().minimum_balance(infos[5].data_len());
            for (index, amount) in [(6, inventory), (7, 0)] {
                let mut data = infos[index].try_borrow_mut_data().unwrap();
                let mut token = Account::unpack_from_slice(&data[..Account::LEN]).unwrap();
                token.amount = amount;
                token.pack_into_slice(&mut data[..Account::LEN]);
            }
            {
                let mut data = infos[4].try_borrow_mut_data().unwrap();
                let mut mint = Mint::unpack_from_slice(&data[..Mint::LEN]).unwrap();
                mint.decimals = decimals;
                mint.supply = inventory;
                mint.pack_into_slice(&mut data[..Mint::LEN]);
            }
            test(infos, coordinator, engine, instruction);
        });
    }

    #[test]
    #[ignore = "exports public accounts for the isolated validator"]
    fn export_validator_swap_fixture() {
        extern crate std;

        use alloc::string::ToString;
        use core::str::FromStr;
        use solana_program_pack::Pack;
        use spl_token_2022::state::Account;

        let directory = std::path::PathBuf::from(
            std::env::var("SOVEREIGN_FIXTURE_DIR").expect("SOVEREIGN_FIXTURE_DIR"),
        );
        let trader = Pubkey::from_str(
            &std::env::var("SOVEREIGN_TEST_TRADER").expect("SOVEREIGN_TEST_TRADER"),
        )
        .unwrap();
        let page_count = std::env::var("SOVEREIGN_FIXTURE_PAGES")
            .map(|value| value.parse::<u32>().expect("SOVEREIGN_FIXTURE_PAGES"))
            .unwrap_or(1);
        let scenario =
            std::env::var("SOVEREIGN_FIXTURE_SCENARIO").unwrap_or_else(|_| "standard".into());
        assert!(matches!(
            scenario.as_str(),
            "standard" | "page-boundary" | "many-bin" | "creation-planned"
        ));
        let many_bins = scenario == "many-bin";
        let creation_planned = scenario == "creation-planned";
        let reserve = std::env::var("SOVEREIGN_FIXTURE_RESERVE")
            .map(|value| value.parse::<u64>().expect("SOVEREIGN_FIXTURE_RESERVE"))
            .unwrap_or(1_500);
        if many_bins {
            assert!(matches!(reserve, 500 | 1_500));
        }
        let boundary = matches!(scenario.as_str(), "page-boundary" | "many-bin");
        if boundary {
            assert_eq!(page_count, 2);
        }
        if creation_planned {
            assert_eq!(page_count, 1);
        }
        let export = |infos: &[AccountInfo<'_>],
                      coordinator: Pubkey,
                      engine: Pubkey,
                      mut sell: CoordinatorInstruction| {
            if let CoordinatorInstruction::SwapSell { min_gor_out, .. } = &mut sell {
                *min_gor_out = 1;
            }
            let buy = CoordinatorInstruction::SwapBuy {
                gor_input: if creation_planned {
                    1_000_000_000
                } else if boundary {
                    1_000_000
                } else {
                    1_000
                },
                min_tokens_out: if boundary || creation_planned { 1 } else { 39 },
                max_swap_fee_bps: 50,
                transfer_fee_quote: TransferFeeQuote {
                    epoch: 0,
                    basis_points: 0,
                    maximum_fee: 0,
                },
            };
            let expected = if boundary || creation_planned {
                let original: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.try_borrow_data().unwrap().to_vec(),
                            account.lamports(),
                        )
                    })
                    .collect();
                **infos[0].try_borrow_mut_lamports().unwrap() = 10_000_000_000;
                let bought = crate::coordinator_buy::tests::execute_fixture_buy(
                    infos,
                    &coordinator,
                    &engine,
                    &buy,
                )
                .unwrap();
                assert_eq!(bought.start_bin, if creation_planned { 0 } else { 127 });
                if creation_planned {
                    assert!(bought.end_bin < 128);
                } else if many_bins {
                    assert!(bought.end_bin < 256);
                    assert!(u64::from(bought.end_bin - bought.start_bin + 1) >= reserve / 100);
                } else {
                    assert_eq!(bought.end_bin, 128);
                }
                if many_bins || creation_planned {
                    if let CoordinatorInstruction::SwapSell { token_input, .. } = &mut sell {
                        *token_input = bought.net_tokens_received;
                    }
                }
                let changed_pages: Vec<_> = (0..page_count).collect();
                let pages = || {
                    infos[13..]
                        .iter()
                        .map(|account| account.try_borrow_data().unwrap().to_vec())
                        .collect::<Vec<_>>()
                };
                let buy_expected = serde_json::json!({
                    "tokenDelta": bought.net_tokens_received.to_string(),
                    "gorDelta": bought.net_gor_consumed.to_string(),
                    "startBin": bought.start_bin,
                    "endBin": bought.end_bin,
                    "changedPages": changed_pages,
                    "engineFee": bought.engine_fee.to_string(),
                    "changedBins": (bought.start_bin..=bought.end_bin).collect::<Vec<_>>(),
                    "poolAfter": infos[3].try_borrow_data().unwrap().to_vec(),
                    "pagesAfter": pages(),
                });
                let mut sell_infos = infos.to_vec();
                sell_infos[13..].reverse();
                let sold = execute_fixture_sell(&sell_infos, &coordinator, &engine, &sell).unwrap();
                assert_eq!(
                    (sold.start_bin, sold.end_bin),
                    (bought.end_bin, bought.start_bin)
                );
                if creation_planned {
                    assert_eq!(
                        bought.net_gor_consumed - sold.net_gor_received,
                        bought.engine_fee + sold.engine_fee
                    );
                }
                let sell_expected = serde_json::json!({
                    "tokenDelta": alloc::format!("-{}", sold.gross_tokens_debited),
                    "gorDelta": alloc::format!("-{}", sold.net_gor_received),
                    "startBin": sold.start_bin,
                    "endBin": sold.end_bin,
                    "changedPages": changed_pages,
                    "engineFee": sold.engine_fee.to_string(),
                    "changedBins": (sold.end_bin..=sold.start_bin).collect::<Vec<_>>(),
                    "poolAfter": infos[3].try_borrow_data().unwrap().to_vec(),
                    "pagesAfter": pages(),
                });
                for (account, (data, lamports)) in infos.iter().zip(original) {
                    account
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&data);
                    **account.try_borrow_mut_lamports().unwrap() = lamports;
                }
                Some(serde_json::json!({ "buy": buy_expected, "sell": sell_expected }))
            } else {
                None
            };
            update::<ProtocolState>(&infos[1], |state| {
                state.authorized_trader = trader.to_bytes()
            });
            let mut token_data = infos[7].try_borrow_mut_data().unwrap();
            let mut token = Account::unpack(&token_data).unwrap();
            token.owner = trader;
            Account::pack(token, &mut token_data).unwrap();
            drop(token_data);
            let rent = solana_sysvar::rent::Rent::default();
            let mut accounts = Vec::new();
            let mut metas = Vec::new();
            for (index, info) in infos.iter().enumerate() {
                let address = if index == 0 { trader } else { *info.key };
                metas.push(serde_json::json!({
                    "pubkey": address.to_string(),
                    "isSigner": info.is_signer,
                    "isWritable": info.is_writable,
                }));
                if info.executable {
                    continue;
                }
                let data = info.try_borrow_data().unwrap().to_vec();
                let lamports = if index == 0 {
                    if creation_planned {
                        10_000_000_000
                    } else {
                        100_000_000
                    }
                } else {
                    info.lamports().max(rent.minimum_balance(data.len()).max(1))
                };
                accounts.push(serde_json::json!({
                    "pubkey": address.to_string(),
                    "owner": info.owner.to_string(),
                    "lamports": lamports,
                    "data": data,
                }));
            }
            let sell_metas = if boundary {
                let mut ordered = metas.clone();
                ordered[13..].reverse();
                ordered
            } else {
                metas[..14].to_vec()
            };
            let fixture = serde_json::json!({
                "coordinator": coordinator.to_string(),
                "engine": engine.to_string(),
                "trader": trader.to_string(),
                "accounts": accounts,
                "metas": metas,
                "sellMetas": sell_metas,
                "buyPageCount": page_count,
                "scenario": scenario,
                "expected": expected,
                "buy": buy.encode().unwrap(),
                "sell": sell.encode().unwrap(),
            });
            let path = directory.join("swap-fixture.json");
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            serde_json::to_writer_pretty(&mut output, &fixture).unwrap();
        };
        if creation_planned {
            with_creation_planned_pool(
                LEGACY_TOKEN_PROGRAM,
                9,
                1_000_000_000_000_000,
                1_000_000,
                export,
            );
        } else if many_bins {
            with_many_bin_buy(LEGACY_TOKEN_PROGRAM, reserve, export);
        } else if boundary {
            with_buy_page_boundary(LEGACY_TOKEN_PROGRAM, export);
        } else {
            with_page_count(LEGACY_TOKEN_PROGRAM, page_count, export);
        }
    }

    fn update<Account: AccountLayout>(
        account: &AccountInfo<'_>,
        change: impl FnOnce(&mut Account),
    ) {
        let mut state: Account =
            decode_runtime_account(account, account.key, account.owner).unwrap();
        change(&mut state);
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&state).unwrap());
    }

    #[test]
    fn coordinator_sell_execution_verifies_real_host_settlement_and_rejects_tampering() {
        use sovereign_protocol_abi::accounts::{BinArray, EnginePool};
        use sovereign_protocol_abi::return_data::ReturnError;
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "full",
                "partial",
                "self_delegate",
                "self_delegate_exhausted",
                "return_amount",
                "return_snapshot",
                "underpayment",
                "pool",
                "bin",
                "token",
                "token_delegate",
                "mint",
                "sovereign",
                "protocol",
                "rent",
                "cpi_error",
                "no_movement",
            ] {
                with_accounts(program, |infos, coordinator, engine, mut instruction| {
                    if case.starts_with("self_delegate") {
                        use solana_program_pack::Pack;
                        let mut data = infos[7].try_borrow_mut_data().unwrap();
                        let mut token = spl_token_2022::state::Account::unpack_from_slice(
                            &data[..spl_token_2022::state::Account::LEN],
                        )
                        .unwrap();
                        token.delegate = Some(*infos[0].key).into();
                        token.delegated_amount = if case == "self_delegate" { 10 } else { 3 };
                        token.pack_into_slice(&mut data[..spl_token_2022::state::Account::LEN]);
                    }
                    if case == "full" {
                        if let CoordinatorInstruction::SwapSell {
                            token_input,
                            min_gor_out,
                            ..
                        } = &mut instruction
                        {
                            *token_input = 1;
                            *min_gor_out = 498;
                        }
                    }
                    let wire = instruction.encode().unwrap();
                    let original_data: Vec<_> = infos
                        .iter()
                        .map(|account| account.try_borrow_data().unwrap().to_vec())
                        .collect();
                    let original_balances: Vec<_> = infos
                        .iter()
                        .map(|account| account.try_lamports().unwrap())
                        .collect();
                    let result = execute_coordinator_sell_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &wire,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, seeds, identity| {
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                *infos[2].key
                            );
                            assert_eq!(identity.engine_program, engine);
                            assert_eq!(identity.sovereign, *infos[2].key);
                            assert_eq!(identity.engine_pool, *infos[3].key);
                            assert_eq!(*inner.last().unwrap().key, engine);
                            if case == "cpi_error" {
                                return Err(RuntimeError::Return(ReturnError::Missing));
                            }
                            let mut returned =
                                crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                    cpi,
                                    inner,
                                    &coordinator,
                                )?;
                            match case {
                                "return_amount" => returned.gross_tokens_debited += 1,
                                "return_snapshot" => {
                                    returned.snapshot.outstanding_settled_tokens += 1
                                }
                                "underpayment" => {
                                    **infos[0].try_borrow_mut_lamports().unwrap() -= 1
                                }
                                "pool" => update::<EnginePool>(&infos[3], |pool| {
                                    pool.cumulative_net_sell_token_credits += 1
                                }),
                                "bin" => update::<BinArray>(&infos[13], |page| {
                                    page.bins[0].tokens_remaining -= 1
                                }),
                                "token" => {
                                    crate::token_transfer::tests::set_token_amount(&infos[6], 109)
                                        .unwrap()
                                }
                                "token_delegate" => {
                                    use solana_program_pack::Pack;
                                    let mut data = infos[7].try_borrow_mut_data().unwrap();
                                    let mut token =
                                        spl_token_2022::state::Account::unpack_from_slice(
                                            &data[..spl_token_2022::state::Account::LEN],
                                        )
                                        .unwrap();
                                    token.delegate = solana_program_option::COption::Some(
                                        Pubkey::new_from_array([88; 32]),
                                    );
                                    token.pack_into_slice(
                                        &mut data[..spl_token_2022::state::Account::LEN],
                                    );
                                }
                                "mint" => infos[4].try_borrow_mut_data().unwrap()[0] ^= 1,
                                "sovereign" => update::<Sovereign>(&infos[2], |state| {
                                    state.event_sequence += 1
                                }),
                                "protocol" => update::<ProtocolState>(&infos[1], |state| {
                                    state.max_swap_fee_bps = 100
                                }),
                                "rent" => **infos[13].try_borrow_mut_lamports().unwrap() += 1,
                                "no_movement" => {
                                    for ((account, data), balance) in
                                        infos.iter().zip(&original_data).zip(&original_balances)
                                    {
                                        account
                                            .try_borrow_mut_data()
                                            .unwrap()
                                            .copy_from_slice(data);
                                        **account.try_borrow_mut_lamports().unwrap() = *balance;
                                    }
                                }
                                _ => (),
                            }
                            Ok(returned)
                        },
                    );
                    if [
                        "full",
                        "partial",
                        "self_delegate",
                        "self_delegate_exhausted",
                    ]
                    .contains(&case)
                    {
                        let verified = result.unwrap();
                        assert_eq!(verified.returned().is_partial, case != "full");
                        assert_eq!(
                            verified.returned().net_gor_received,
                            if case == "full" { 498 } else { 1_493 }
                        );
                        assert_eq!(
                            infos[0].try_lamports().unwrap(),
                            1 + verified.returned().net_gor_received
                        );
                        assert_eq!(&**infos[2].try_borrow_data().unwrap(), original_data[2]);
                    } else {
                        assert!(result.is_err(), "{case}");
                        if case != "cpi_error" {
                            assert_eq!(
                                result,
                                Err(RuntimeError::Coordinator(
                                    CoordinatorError::EngineStateMismatch
                                )),
                                "{case}"
                            );
                        }
                        if ["cpi_error", "no_movement"].contains(&case) {
                            for ((account, data), balance) in
                                infos.iter().zip(&original_data).zip(&original_balances)
                            {
                                assert_eq!(&**account.try_borrow_data().unwrap(), data);
                                assert_eq!(account.try_lamports().unwrap(), *balance);
                            }
                        }
                    }
                });
            }
        }
    }

    #[test]
    fn coordinator_sell_event_emits_once_after_sequence_commit() {
        use sovereign_protocol_abi::events::SellExecuted;
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for sequence in [0, 41, u64::MAX - 1] {
                with_accounts(program, |infos, coordinator, engine, instruction| {
                    update::<Sovereign>(&infos[2], |state| state.event_sequence = sequence);
                    let verified = execute_coordinator_sell_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, _, _| {
                            crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                cpi,
                                inner,
                                &coordinator,
                            )
                        },
                    )
                    .unwrap();
                    let returned = verified.returned().clone();
                    let mut expected: Sovereign =
                        decode_runtime_account(&infos[2], infos[2].key, &coordinator).unwrap();
                    expected.event_sequence += 1;
                    let clock = solana_sysvar::clock::Clock {
                        slot: 777,
                        unix_timestamp: -30,
                        ..Default::default()
                    };
                    let mut calls = 0;
                    let event = complete_sell_event(
                        &coordinator,
                        infos,
                        verified,
                        &clock,
                        |cpi, inner, seeds| {
                            calls += 1;
                            assert_eq!(cpi.program_id, coordinator);
                            assert_eq!(
                                cpi.accounts,
                                alloc::vec![AccountMeta::new_readonly(*infos[11].key, true)]
                            );
                            assert_eq!(cpi.data.len(), 413);
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &coordinator).unwrap(),
                                *infos[11].key
                            );
                            assert_eq!(*inner[1].key, coordinator);
                            assert_eq!(
                                &**infos[2].try_borrow_data().unwrap(),
                                encode_account(&expected).unwrap()
                            );
                            let mut receiver = inner[0].clone();
                            receiver.is_signer = true;
                            crate::dispatch::process_coordinator(
                                &coordinator,
                                &crate::dispatch::ProgramIds {
                                    coordinator,
                                    engine,
                                },
                                &[receiver],
                                &cpi.data,
                            )?;
                            assert_eq!(
                                SellExecuted::decode_cpi(&cpi.data).unwrap().header.sequence,
                                sequence + 1
                            );
                            Ok(())
                        },
                    )
                    .unwrap();
                    assert_eq!(calls, 1);
                    assert_eq!((event.header.slot, event.header.unix_timestamp), (777, -30));
                    assert_eq!(event.header.sovereign_id, 7);
                    assert_eq!(event.header.sovereign, infos[2].key.to_bytes());
                    assert_eq!(event.header.engine_pool, infos[3].key.to_bytes());
                    assert_eq!(event.trader, infos[0].key.to_bytes());
                    assert_eq!(event.token_mint, infos[4].key.to_bytes());
                    assert_eq!(event.token_program, program.to_bytes());
                    assert_eq!(event.trading_mode, TradingMode::Restricted);
                    assert_eq!(
                        (
                            event.requested_gross_tokens,
                            event.min_gor_out,
                            event.max_swap_fee_bps
                        ),
                        (9, 1_493, 50)
                    );
                    assert_eq!(
                        (
                            event.creator_swap_fee_bps,
                            event.protocol_max_swap_fee_bps,
                            event.effective_swap_fee_bps
                        ),
                        (100, 50, 50)
                    );
                    assert_eq!(
                        (
                            event.gross_tokens_debited,
                            event.token_transfer_fee,
                            event.net_tokens_credited,
                            event.gross_tokens_untransferred
                        ),
                        (3, 0, 3, 6)
                    );
                    assert_eq!(
                        (
                            event.gross_gor_payout,
                            event.engine_fee,
                            event.net_gor_received
                        ),
                        (1_500, 7, 1_493)
                    );
                    assert_eq!(
                        event.actual_gor_vault_balance,
                        returned.snapshot.actual_gor_vault_balance
                    );
                    assert_eq!(
                        event.actual_spendable_token_vault_balance,
                        returned.snapshot.actual_spendable_token_vault_balance
                    );
                    assert_eq!(
                        event.outstanding_settled_tokens,
                        returned.snapshot.outstanding_settled_tokens
                    );
                    assert!(event.is_partial);
                    assert_eq!(
                        &**infos[2].try_borrow_data().unwrap(),
                        encode_account(&expected).unwrap()
                    );
                });
            }
        }
    }

    #[test]
    fn coordinator_sell_event_rejects_stale_state_and_propagates_emission_errors() {
        for case in ["stale", "borrow", "authority", "program", "emission"] {
            with_accounts(
                LEGACY_TOKEN_PROGRAM,
                |infos, coordinator, engine, instruction| {
                    let verified = execute_coordinator_sell_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |cpi, inner, _, _| {
                            crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                                cpi,
                                inner,
                                &coordinator,
                            )
                        },
                    )
                    .unwrap();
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
                    if case == "authority" {
                        changed[11].is_writable = true;
                    }
                    if case == "program" {
                        changed[12].executable = false;
                    }
                    let result = complete_sell_event(
                        &coordinator,
                        &changed,
                        verified,
                        &solana_sysvar::clock::Clock::default(),
                        |_, _, _| {
                            assert_eq!(case, "emission");
                            Err(RuntimeError::Program(
                                solana_program_error::ProgramError::InvalidInstructionData,
                            ))
                        },
                    );
                    assert!(result.is_err(), "{case}");
                    drop(borrowed);
                    if case == "emission" {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Program(
                                solana_program_error::ProgramError::InvalidInstructionData
                            ))
                        );
                        let state: Sovereign =
                            decode_runtime_account(&infos[2], infos[2].key, &coordinator).unwrap();
                        assert_eq!(state.event_sequence, 1);
                    } else {
                        assert_eq!(&**infos[2].try_borrow_data().unwrap(), before);
                    }
                },
            );
        }
    }

    #[test]
    fn event_self_cpi_requires_canonical_signer_and_exact_event_data() {
        with_accounts(
            LEGACY_TOKEN_PROGRAM,
            |infos, coordinator, engine, instruction| {
                let wire = instruction.encode().unwrap();
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.try_lamports().unwrap(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                assert_eq!(
                    execute_coordinator_sell(&coordinator, &coordinator, &engine, infos, &wire),
                    Err(RuntimeError::Program(
                        solana_program_error::ProgramError::UnsupportedSysvar
                    ))
                );
                for (account, (balance, data)) in infos.iter().zip(before) {
                    assert_eq!(account.try_lamports().unwrap(), balance);
                    assert_eq!(&**account.try_borrow_data().unwrap(), data);
                }
                let verified = execute_coordinator_sell_with(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &wire,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    |cpi, inner, _, _| {
                        crate::sell_settlement::tests::simulate_no_fee_engine_sell(
                            cpi,
                            inner,
                            &coordinator,
                        )
                    },
                )
                .unwrap();
                let data = verified.event.encode_cpi().unwrap();
                assert!(process_sell_event_cpi(
                    &coordinator,
                    &coordinator,
                    core::slice::from_ref(&infos[11]),
                    &data
                )
                .is_err());
                let mut authority = infos[11].clone();
                authority.is_signer = true;
                assert_eq!(
                    process_sell_event_cpi(
                        &coordinator,
                        &coordinator,
                        core::slice::from_ref(&authority),
                        &data
                    ),
                    Ok(())
                );
                const WRONG: Pubkey = Pubkey::new_from_array([88; 32]);
                for case in [
                    "key",
                    "writable",
                    "executable",
                    "program",
                    "count",
                    "prefix",
                    "version",
                    "trailing",
                ] {
                    let mut accounts = alloc::vec![authority.clone()];
                    let mut changed = data.clone();
                    match case {
                        "key" => accounts[0].key = &WRONG,
                        "writable" => accounts[0].is_writable = true,
                        "executable" => accounts[0].executable = true,
                        "count" => accounts.push(authority.clone()),
                        "prefix" => changed[0] ^= 1,
                        "version" => changed[16] = 2,
                        "trailing" => changed.push(0),
                        _ => (),
                    }
                    assert!(
                        process_sell_event_cpi(
                            if case == "program" {
                                &WRONG
                            } else {
                                &coordinator
                            },
                            &coordinator,
                            &accounts,
                            &changed
                        )
                        .is_err(),
                        "{case}"
                    );
                }
            },
        );
    }

    #[test]
    fn expected_token_transfer_preserves_extensions_and_tracks_withheld_credit() {
        use solana_program_pack::Pack;
        use spl_token_2022::{
            extension::{
                transfer_fee::TransferFeeAmount, BaseStateWithExtensions, StateWithExtensions,
            },
            state::Account,
        };
        with_accounts(TOKEN_2022_PROGRAM, |infos, _, _, _| {
            let mut base =
                Account::unpack_from_slice(&infos[6].try_borrow_data().unwrap()[..Account::LEN])
                    .unwrap();
            let mut expected = ExpectedAccount {
                data: Some(crate::token_vault::tests::account_bytes(
                    base,
                    true,
                    Some(7),
                )),
                lamports: 1,
                owner: TOKEN_2022_PROGRAM,
                executable: false,
            };
            update_expected_token(&mut expected, &TOKEN_2022_PROGRAM, 110, 8, true).unwrap();
            let state =
                StateWithExtensions::<Account>::unpack(expected.data.as_ref().unwrap()).unwrap();
            assert_eq!(state.base.amount, 110);
            assert_eq!(
                u64::from(
                    state
                        .get_extension::<TransferFeeAmount>()
                        .unwrap()
                        .withheld_amount
                ),
                8
            );
            base.amount = 110;
            assert_eq!(
                expected.data.unwrap(),
                crate::token_vault::tests::account_bytes(base, true, Some(8))
            );
        });
    }

    #[test]
    fn coordinator_sell_execution_fails_closed_before_invocation() {
        with_accounts(
            LEGACY_TOKEN_PROGRAM,
            |infos, coordinator, engine, instruction| {
                let wire = instruction.encode().unwrap();
                assert_eq!(
                    execute_coordinator_sell_checked(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &wire
                    ),
                    Err(RuntimeError::Program(
                        solana_program_error::ProgramError::UnsupportedSysvar
                    ))
                );
                update::<ProtocolState>(&infos[1], |state| state.globally_paused = true);
                assert_eq!(
                    execute_coordinator_sell_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &wire,
                        || panic!("pause must fail before Rent"),
                        |_, _, _, _| panic!("pause must fail before CPI")
                    ),
                    Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused))
                );
            },
        );
        for case in [
            "insolvent_gor",
            "insufficient_tokens",
            "slippage",
            "stale_quote",
        ] {
            with_accounts(
                LEGACY_TOKEN_PROGRAM,
                |infos, coordinator, engine, mut instruction| {
                    match case {
                        "insolvent_gor" => **infos[5].try_borrow_mut_lamports().unwrap() = 1,
                        "insufficient_tokens" => {
                            crate::token_transfer::tests::set_token_amount(&infos[7], 2).unwrap()
                        }
                        "slippage" => {
                            if let CoordinatorInstruction::SwapSell { min_gor_out, .. } =
                                &mut instruction
                            {
                                *min_gor_out = 1_494;
                            }
                        }
                        "stale_quote" => {
                            if let CoordinatorInstruction::SwapSell {
                                transfer_fee_quote, ..
                            } = &mut instruction
                            {
                                transfer_fee_quote.epoch = 42;
                            }
                        }
                        _ => (),
                    }
                    let before: Vec<_> = infos
                        .iter()
                        .map(|account| {
                            (
                                account.try_lamports().unwrap(),
                                account.try_borrow_data().unwrap().to_vec(),
                            )
                        })
                        .collect();
                    let result = execute_coordinator_sell_with(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |_, _, _, _| panic!("{case} must fail before CPI"),
                    );
                    assert!(result.is_err(), "{case}");
                    for (account, (balance, data)) in infos.iter().zip(before) {
                        assert_eq!(account.try_lamports().unwrap(), balance);
                        assert_eq!(&**account.try_borrow_data().unwrap(), data);
                    }
                },
            );
        }
    }

    #[test]
    fn coordinator_sell_builds_exact_engine_instruction_without_mutation() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |infos, coordinator, engine, instruction| {
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| {
                        (
                            account.try_lamports().unwrap(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                let prepared = prepare_coordinator_sell(
                    &coordinator,
                    &coordinator,
                    &engine,
                    infos,
                    &instruction.encode().unwrap(),
                )
                .unwrap();
                let cpi = prepared.instruction();
                assert_eq!(cpi.program_id, engine);
                assert_eq!(
                    EngineInstruction::decode(&cpi.data).unwrap(),
                    EngineInstruction::Sell {
                        token_input: 9,
                        min_gor_out: 1_493,
                        effective_fee_bps: 50,
                        transfer_fee_quote: TransferFeeQuote {
                            epoch: 0,
                            basis_points: 0,
                            maximum_fee: 0
                        },
                    }
                );
                let indices = [2, 3, 0, 4, 5, 6, 7, 8, 10, 13];
                assert_eq!(cpi.accounts.len(), indices.len());
                for (index, meta) in cpi.accounts.iter().enumerate() {
                    assert_eq!(meta.pubkey, *infos[indices[index]].key);
                    assert_eq!(meta.is_signer, [0, 2].contains(&index));
                    assert_eq!(meta.is_writable, [1, 2, 4, 5, 6, 9].contains(&index));
                }
                assert_eq!(
                    Pubkey::create_program_address(&prepared.signer_seeds(), &coordinator).unwrap(),
                    *infos[2].key
                );
                for (account, (balance, data)) in infos.iter().zip(before) {
                    assert_eq!(account.try_lamports().unwrap(), balance);
                    assert_eq!(&**account.try_borrow_data().unwrap(), data);
                }
            });
        }
    }

    #[test]
    fn coordinator_sell_reads_current_pause_trader_mode_and_fee_policy() {
        with_accounts(
            LEGACY_TOKEN_PROGRAM,
            |infos, coordinator, engine, mut instruction| {
                let prepare = |instruction: &CoordinatorInstruction| {
                    prepare_coordinator_sell(
                        &coordinator,
                        &coordinator,
                        &engine,
                        infos,
                        &instruction.encode().unwrap(),
                    )
                };
                assert!(prepare(&instruction).is_ok());
                update::<ProtocolState>(&infos[1], |state| state.authorized_trader = [44; 32]);
                assert_eq!(
                    prepare(&instruction),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::UnauthorizedTrader
                    ))
                );
                update::<Sovereign>(&infos[2], |state| {
                    state.trading_mode = TradingMode::Public;
                    state.creator_control_renounced = true;
                });
                assert!(prepare(&instruction).is_ok());
                update::<ProtocolState>(&infos[1], |state| state.globally_paused = true);
                assert_eq!(
                    prepare(&instruction),
                    Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused))
                );
                update::<ProtocolState>(&infos[1], |state| {
                    state.globally_paused = false;
                    state.authorized_trader = infos[0].key.to_bytes();
                });
                update::<Sovereign>(&infos[2], |state| {
                    state.trading_mode = TradingMode::Restricted
                });
                assert!(prepare(&instruction).is_ok());
                for (lifecycle, error) in [
                    (Lifecycle::Paused, CoordinatorError::SovereignPaused),
                    (Lifecycle::Closed, CoordinatorError::SovereignClosed),
                ] {
                    update::<Sovereign>(&infos[2], |state| state.lifecycle = lifecycle);
                    assert_eq!(prepare(&instruction), Err(RuntimeError::Coordinator(error)));
                }
                update::<Sovereign>(&infos[2], |state| state.lifecycle = Lifecycle::Open);
                update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = 100);
                assert_eq!(
                    prepare(&instruction),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::SwapFeeExceedsTraderMaximum
                    ))
                );
                if let CoordinatorInstruction::SwapSell {
                    max_swap_fee_bps, ..
                } = &mut instruction
                {
                    *max_swap_fee_bps = 100;
                }
                for (cap, effective) in [(100, 100), (2_000, 100), (10, 10)] {
                    update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = cap);
                    let prepared = prepare(&instruction).unwrap();
                    let EngineInstruction::Sell {
                        effective_fee_bps, ..
                    } = EngineInstruction::decode(&prepared.instruction().data).unwrap()
                    else {
                        panic!("wrong instruction")
                    };
                    assert_eq!(effective_fee_bps, effective);
                }
                for cap in [0, 15, 2_010] {
                    update::<ProtocolState>(&infos[1], |state| state.max_swap_fee_bps = cap);
                    assert_eq!(
                        prepare(&instruction),
                        Err(RuntimeError::Coordinator(
                            CoordinatorError::InvalidMaximumSwapFee
                        ))
                    );
                }
                update::<ProtocolState>(&infos[1], |state| {
                    state.max_swap_fee_bps = 50;
                    state.authorized_trader = [0; 32];
                });
                assert_eq!(
                    prepare(&instruction),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::InvalidAuthorizedTrader
                    ))
                );
                update::<ProtocolState>(&infos[1], |state| {
                    state.authorized_trader = infos[0].key.to_bytes()
                });
                update::<Sovereign>(&infos[2], |state| state.event_sequence = u64::MAX);
                assert_eq!(
                    prepare(&instruction),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::EventSequenceOverflow
                    ))
                );
            },
        );
    }

    #[test]
    fn coordinator_sell_rejects_substituted_accounts_privileges_and_pages() {
        with_accounts(
            LEGACY_TOKEN_PROGRAM,
            |infos, coordinator, engine, instruction| {
                let wire = instruction.encode().unwrap();
                const WRONG: Pubkey = Pubkey::new_from_array([77; 32]);
                for case in [
                    "program",
                    "count",
                    "unsigned",
                    "protocol_key",
                    "protocol_owner",
                    "protocol_bump",
                    "sovereign_key",
                    "engine",
                    "system",
                    "event",
                    "token",
                    "alias",
                    "escalation",
                    "page",
                    "page_owner",
                    "page_readonly",
                    "pool_state",
                ] {
                    let mut changed = infos.to_vec();
                    let originals: Vec<_> = infos
                        .iter()
                        .map(|account| account.try_borrow_data().unwrap().to_vec())
                        .collect();
                    match case {
                        "count" => changed.truncate(13),
                        "unsigned" => changed[0].is_signer = false,
                        "protocol_key" => changed[1].key = &WRONG,
                        "protocol_owner" => changed[1].owner = &WRONG,
                        "protocol_bump" => update::<ProtocolState>(&changed[1], |state| {
                            state.bump = state.bump.wrapping_sub(1)
                        }),
                        "sovereign_key" => changed[2].key = &WRONG,
                        "engine" => changed[9].key = &WRONG,
                        "system" => changed[10].executable = false,
                        "event" => changed[11].key = &WRONG,
                        "token" => changed[8].key = &WRONG,
                        "alias" => changed[7] = changed[0].clone(),
                        "escalation" => changed[2].is_signer = true,
                        "page" => changed[13].key = &WRONG,
                        "page_owner" => changed[13].owner = &WRONG,
                        "page_readonly" => changed[13].is_writable = false,
                        "pool_state" => update::<sovereign_protocol_abi::accounts::EnginePool>(
                            &changed[3],
                            |state| {
                                state.pool_state =
                                    sovereign_protocol_abi::accounts::EngineState::Paused
                            },
                        ),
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
                    assert!(
                        prepare_coordinator_sell(
                            if case == "program" {
                                &WRONG
                            } else {
                                &coordinator
                            },
                            &coordinator,
                            &engine,
                            &changed,
                            &wire
                        )
                        .is_err(),
                        "{case}"
                    );
                    for (account, (balance, data)) in changed.iter().zip(before) {
                        assert_eq!(account.try_lamports().unwrap(), balance);
                        assert_eq!(&**account.try_borrow_data().unwrap(), data);
                    }
                    for (account, data) in infos.iter().zip(originals) {
                        account
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&data);
                    }
                }
                let mut forged = infos.to_vec();
                forged[1].owner = &WRONG;
                let _borrow = infos[1].try_borrow_mut_data().unwrap();
                assert_eq!(
                    prepare_coordinator_sell(&coordinator, &coordinator, &engine, &forged, &wire),
                    Err(RuntimeError::Abi(
                        sovereign_protocol_abi::AbiError::OwnerMismatch
                    ))
                );
            },
        );
    }
}
