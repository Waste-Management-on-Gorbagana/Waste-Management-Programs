use alloc::{boxed::Box, vec, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{GorVault, Lifecycle, SovereignName},
    events::{OwnerSovereignFinalizedV1, SovereignEventHeader},
    instructions::{
        CoordinatorOwnerFinalCleanupInstruction, EngineOwnerFinalCleanupInstruction,
        TransferFeeQuote,
    },
    pda::CoordinatorPda,
    return_data::{
        decode_engine_return, ClosePoolAndVaults, EngineStateSnapshot, ReturnError, RuntimeReturn,
    },
    AccountLayout,
};

use crate::{
    account_snapshot::Snapshot,
    closure_accounting::{
        plan_owner_late_assets, OwnerLateAssetsInputs, OwnerLateAssetsPlan, PhysicalVaultBalances,
    },
    dispatch::ProgramIds,
    token_vault::{ExpectedWalletTokenAccount, WalletTokenAccountKind},
    transfer_fee::TokenAccountSnapshot,
    RuntimeError,
};

#[must_use = "Final cleanup preflight does not transfer assets or close accounts"]
pub struct PreparedOwnerFinalCleanup {
    pub late_assets: OwnerLateAssetsPlan,
    pub transfer_fee_quote: TransferFeeQuote,
    pub total_rent_recovered: u64,
    pub rent_recipient_after: u64,
    pub owner_after: u64,
    pub engine_return: ClosePoolAndVaults,
    sovereign_id: u64,
    sovereign_bump: u8,
    pool_bump: u8,
    decimals: u8,
    has_fee: bool,
    event: Option<Box<OwnerSovereignFinalizedV1>>,
    preimage: Vec<(Pubkey, bool, bool, Snapshot)>,
}

impl PreparedOwnerFinalCleanup {
    pub fn verify_preimage(&self, accounts: &[AccountInfo<'_>]) -> Result<(), RuntimeError> {
        if self.preimage.len() != accounts.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        for (account, (key, signer, writable, snapshot)) in accounts.iter().zip(&self.preimage) {
            if account.key != key
                || account.is_signer != *signer
                || account.is_writable != *writable
                || !snapshot.matches(account)?
            {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        Ok(())
    }
}

/// Checks a disposable-fixture final cleanup without moving assets or closing accounts.
/// Execution must prepare again using the current epoch; account snapshots do not capture sysvars.
pub fn prepare_owner_final_cleanup(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedOwnerFinalCleanup, RuntimeError> {
    prepare_owner_final_cleanup_with(executing_program, ids, accounts, data, || {
        Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?))
    })
}

#[inline(never)]
pub(crate) fn prepare_owner_final_cleanup_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
) -> Result<PreparedOwnerFinalCleanup, RuntimeError> {
    prepare(executing_program, ids, accounts, data, sysvars, false)
}

#[inline(never)]
fn prepare(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    engine: bool,
) -> Result<PreparedOwnerFinalCleanup, RuntimeError> {
    #[cfg(feature = "production-lifecycle")]
    crate::creation_eligibility::validate_production_ids(ids)?;
    #[cfg(not(feature = "production-lifecycle"))]
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    if engine {
        if executing_program != &ids.engine {
            return Err(RuntimeError::WrongProgram);
        }
        let instruction =
            EngineOwnerFinalCleanupInstruction::decode(data).map_err(RuntimeError::Abi)?;
        crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    } else {
        if executing_program != &ids.coordinator {
            return Err(RuntimeError::WrongProgram);
        }
        let instruction =
            CoordinatorOwnerFinalCleanupInstruction::decode(data).map_err(RuntimeError::Abi)?;
        crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
        let authority = CoordinatorPda::EventAuthority
            .derive(&ids.coordinator.to_bytes())
            .map_err(RuntimeError::Pda)?;
        if accounts[14].key.to_bytes() != authority.address || accounts[15].key != &ids.coordinator
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if accounts[11].key != &ids.engine {
        return Err(RuntimeError::AccountRelationship);
    }
    let ownership_accounts = [
        accounts[1].clone(),
        accounts[3].clone(),
        accounts[8].clone(),
        accounts[9].clone(),
    ];
    let ownership = crate::fee_policy::load_boxed_ownership_accounts(
        executing_program,
        ids,
        &ownership_accounts,
    )?;
    let ownership_authority = &ownership.coordinator().authority;
    let loaded = crate::fee_policy::load_boxed_fee_policy_accounts(
        &accounts[1],
        &accounts[3],
        &ids.engine,
        &ids.coordinator,
        false,
    )?;
    let floor = &loaded.sovereign;
    let pool = &loaded.pool;
    let gor: GorVault = crate::decode_runtime_account(
        &accounts[4],
        &Pubkey::new_from_array(pool.gor_vault),
        &ids.engine,
    )?;
    if ownership_authority.permanently_locked
        || ownership_authority.current_owner != accounts[13].key.to_bytes()
        || floor.creator != accounts[12].key.to_bytes()
        || floor.rent_refund_recipient != floor.creator
        || pool.rent_refund_recipient != floor.creator
        || gor.rent_refund_recipient != floor.creator
        || gor.sovereign != accounts[1].key.to_bytes()
        || gor.engine_pool != accounts[3].key.to_bytes()
        || gor.bump != pool.gor_vault_bump
        || floor.lifecycle != Lifecycle::Closed
        || floor.creator_control_renounced
        || floor.engine_pool_closed
        || floor.event_sequence == 0
        || floor.remaining_bin_arrays != 0
        || pool.open_bin_array_count != 0
        || floor.remaining_vaults != 2
        || pool.open_vault_count != 2
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || floor.highest_allocated_page_at_close != pool.highest_allocated_page
        || floor
            .gross_tokens_returned
            .checked_sub(floor.closure_token_transfer_fee)
            != Some(floor.net_tokens_returned)
        || floor.final_creator_fees_accrued != pool.cumulative_creator_fees_accrued
        || floor.final_creator_fees_claimed != pool.cumulative_creator_fees_claimed
        || floor.sovereign_name != accounts[2].key.to_bytes()
        || floor.token_mint != accounts[6].key.to_bytes()
        || floor.token_program != accounts[10].key.to_bytes()
        || pool.token_vault != accounts[5].key.to_bytes()
        || floor.creator_token_recipient != accounts[7].key.to_bytes()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let sequence = floor
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let name: SovereignName =
        crate::decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)?;
    CoordinatorPda::SovereignName {
        creator: &floor.creator,
        normalized_name_hash: &floor.normalized_name_hash,
    }
    .derive(&ids.coordinator.to_bytes())
    .map_err(RuntimeError::Pda)?
    .validate(&accounts[2].key.to_bytes(), name.bump)
    .map_err(RuntimeError::Pda)?;
    if name.creator != floor.creator
        || name.sovereign != accounts[1].key.to_bytes()
        || name.normalized_name_hash != floor.normalized_name_hash
        || name.rent_refund_recipient != floor.creator
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let (rent, clock) = sysvars()?;
    if accounts[5].try_lamports().map_err(RuntimeError::Program)?
        < rent.minimum_balance(accounts[5].data_len())
        || accounts[7].try_lamports().map_err(RuntimeError::Program)?
            < rent.minimum_balance(accounts[7].data_len())
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let expected_destination = ExpectedWalletTokenAccount {
        address: *accounts[7].key,
        mint: *accounts[6].key,
        authority: *accounts[13].key,
        token_program: *accounts[10].key,
        kind: WalletTokenAccountKind::Associated,
    };
    let (mint, destination) = crate::token_vault::load_mint_and_wallet_token_snapshot(
        &accounts[7],
        &accounts[6],
        &expected_destination,
    )?;
    if mint.base.decimals != pool.token_decimals || accounts[5].owner != accounts[10].key {
        return Err(RuntimeError::AccountRelationship);
    }
    let source = TokenAccountSnapshot {
        address: *accounts[5].key,
        balances: crate::token_vault::decode_vault(
            &accounts[5]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?,
            accounts[10].key,
            accounts[6].key,
            accounts[3].key,
            mint.transfer_fee_config.is_some(),
        )?,
    };
    let active_fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &accounts[6],
        accounts[6].key,
        accounts[10].key,
        || Ok(clock.epoch),
    )?;
    let late_assets = plan_owner_late_assets(
        pool,
        &gor,
        OwnerLateAssetsInputs {
            pre_close_outstanding_tokens: floor.pre_close_outstanding_settled_tokens,
            physical: PhysicalVaultBalances {
                spendable_tokens: source.balances.spendable_tokens,
                withheld_tokens: source.balances.withheld_tokens,
                gor_lamports: accounts[4].try_lamports().map_err(RuntimeError::Program)?,
                gor_rent_minimum: rent.minimum_balance(GorVault::LEN),
            },
            gor_recipient_lamports: accounts[13].try_lamports().map_err(RuntimeError::Program)?,
            mint_withheld_amount: mint
                .transfer_fee_config
                .map(|config| u64::from(config.withheld_amount)),
        },
        &active_fee,
        [source, destination],
    )?;
    let total_rent_recovered = [1usize, 2, 3, 5, 8, 9].into_iter().try_fold(
        late_assets.gor_rent_retained,
        |sum, role| {
            sum.checked_add(
                accounts[role]
                    .try_lamports()
                    .map_err(RuntimeError::Program)?,
            )
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))
        },
    )?;
    let same_recipient = accounts[12].key == accounts[13].key;
    let rent_start = if same_recipient {
        late_assets.gor_recipient_after
    } else {
        accounts[12].try_lamports().map_err(RuntimeError::Program)?
    };
    let rent_recipient_after = rent_start
        .checked_add(total_rent_recovered)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let owner_after = if same_recipient {
        rent_recipient_after
    } else {
        late_assets.gor_recipient_after
    };
    let preimage = accounts
        .iter()
        .map(|account| {
            Ok((
                *account.key,
                account.is_signer,
                account.is_writable,
                Snapshot::read(account)?,
            ))
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    let amounts = late_assets.transfer.amounts();
    let quote = active_fee.quote();
    let engine_return = ClosePoolAndVaults {
        late_gross_tokens_debited: amounts.gross,
        late_token_transfer_fee: amounts.withheld,
        late_net_tokens_received: amounts.net,
        late_withheld_harvested: late_assets.vault_withheld_to_harvest,
        late_fee_epoch: quote.epoch,
        late_fee_bps: quote.basis_points,
        late_maximum_fee: quote.maximum_fee,
        late_surplus_gor_returned: late_assets.late_gor,
        token_vault_rent: accounts[5].try_lamports().map_err(RuntimeError::Program)?,
        gor_vault_rent: late_assets.gor_rent_retained,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: pool.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: 0,
            actual_spendable_token_vault_balance: 0,
            token_vault_withheld_amount: 0,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: 0,
            open_vault_count: 0,
            pool_state: pool.pool_state,
        },
    };
    let event = if engine {
        None
    } else {
        let event = OwnerSovereignFinalizedV1 {
            header: SovereignEventHeader {
                event_version: OwnerSovereignFinalizedV1::VERSION,
                sovereign_id: floor.sovereign_id,
                sovereign: accounts[1].key.to_bytes(),
                engine_pool: accounts[3].key.to_bytes(),
                sequence,
                slot: clock.slot,
                unix_timestamp: clock.unix_timestamp,
            },
            caller: accounts[0].key.to_bytes(),
            original_creator: floor.creator,
            current_owner: ownership_authority.current_owner,
            token_mint: floor.token_mint,
            token_program: floor.token_program,
            token_recipient: accounts[7].key.to_bytes(),
            gor_recipient: accounts[13].key.to_bytes(),
            rent_refund_recipient: accounts[12].key.to_bytes(),
            ownership_revision: ownership_authority.ownership_revision,
            pre_close_outstanding_tokens: floor.pre_close_outstanding_settled_tokens,
            original_gross_tokens_returned: floor.gross_tokens_returned,
            original_token_transfer_fee: floor.closure_token_transfer_fee,
            original_net_tokens_returned: floor.net_tokens_returned,
            original_withheld_harvested: floor.vault_withheld_harvested_to_mint,
            original_principal_returned: floor.total_principal_gor_returned,
            original_creator_fees_returned: floor.total_creator_fees_returned,
            original_gor_surplus: floor.total_surplus_gor_returned,
            final_creator_fees_accrued: floor.final_creator_fees_accrued,
            final_creator_fees_claimed: floor.final_creator_fees_claimed,
            terminal_rent_recovered: total_rent_recovered,
            total_cleanup_rent: floor
                .cumulative_cleanup_rent
                .saturating_add(total_rent_recovered),
            highest_allocated_page: floor.highest_allocated_page_at_close,
            remaining_state_accounts: 0,
            engine_final: engine_return.clone(),
        };
        event.encode_cpi().map_err(RuntimeError::Abi)?;
        Some(Box::new(event))
    };
    let prepared = PreparedOwnerFinalCleanup {
        late_assets,
        transfer_fee_quote: quote,
        total_rent_recovered,
        rent_recipient_after,
        owner_after,
        engine_return,
        sovereign_id: floor.sovereign_id,
        sovereign_bump: floor.bump,
        pool_bump: pool.bump,
        decimals: pool.token_decimals,
        has_fee: mint.transfer_fee_config.is_some(),
        event,
        preimage,
    };
    prepared.verify_preimage(accounts)?;
    Ok(prepared)
}

fn reconcile(
    accounts: &[AccountInfo<'_>],
    prepared: &PreparedOwnerFinalCleanup,
    expected: &[Snapshot],
) -> Result<(), RuntimeError> {
    if accounts.len() != expected.len() || accounts.len() != prepared.preimage.len() {
        return Err(RuntimeError::AccountRelationship);
    }
    for (account, (key, signer, writable, _)) in accounts.iter().zip(&prepared.preimage) {
        if account.key != key || account.is_signer != *signer || account.is_writable != *writable {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    for (account, snapshot) in accounts.iter().zip(expected) {
        if !snapshot.matches(account)? {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(())
}

fn credit_aliases(
    prepared: &PreparedOwnerFinalCleanup,
    expected: &mut [Snapshot],
    role: usize,
    amount: u64,
) -> Result<(), RuntimeError> {
    let balance = expected[role]
        .lamports
        .checked_add(amount)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let address = prepared.preimage[role].0;
    for (index, (key, _, _, _)) in prepared.preimage.iter().enumerate() {
        if *key == address {
            expected[index].lamports = balance;
        }
    }
    Ok(())
}

fn expect_closed(snapshot: &mut Snapshot) {
    *snapshot = snapshot.with_data(&[]);
    snapshot.owner = system_program::ID;
    snapshot.lamports = 0;
}

struct EngineEffects {
    after_transfer: Vec<Snapshot>,
    after_harvest: Vec<Snapshot>,
    after_gor: Vec<Snapshot>,
    after_token_close: Vec<Snapshot>,
    after_engine: Vec<Snapshot>,
}

#[inline(never)]
fn expected_engine_effects(
    accounts: &[AccountInfo<'_>],
    prepared: &PreparedOwnerFinalCleanup,
) -> Result<EngineEffects, RuntimeError> {
    prepared.verify_preimage(accounts)?;
    let mut after_transfer: Vec<_> = prepared.preimage.iter().map(|entry| entry.3).collect();
    let [mut source, destination] = prepared.late_assets.transfer.expected_accounts();
    after_transfer[5] = after_transfer[5].with_data(&crate::owner_close::token_after(
        &accounts[5],
        source,
        prepared.has_fee,
    )?);
    after_transfer[7] = after_transfer[7].with_data(&crate::owner_close::token_after(
        &accounts[7],
        destination,
        prepared.has_fee,
    )?);
    let mut after_harvest = after_transfer.clone();
    if prepared.late_assets.vault_withheld_to_harvest != 0 {
        source.balances.withheld_tokens = 0;
        after_harvest[5] = after_harvest[5].with_data(&crate::owner_close::token_after(
            &accounts[5],
            source,
            prepared.has_fee,
        )?);
        after_harvest[6] = crate::owner_close_harvest::expected_mint_after_harvest(
            &accounts[6],
            prepared.late_assets.vault_withheld_to_harvest,
        )?;
    }
    let mut after_gor = after_harvest.clone();
    after_gor[4].lamports = prepared.late_assets.gor_rent_retained;
    credit_aliases(prepared, &mut after_gor, 13, prepared.late_assets.late_gor)?;
    let mut after_token_close = after_gor.clone();
    expect_closed(&mut after_token_close[5]);
    credit_aliases(
        prepared,
        &mut after_token_close,
        12,
        prepared.engine_return.token_vault_rent,
    )?;
    let mut after_engine = after_token_close.clone();
    for role in [4usize, 9, 3] {
        let balance = after_engine[role].lamports;
        expect_closed(&mut after_engine[role]);
        credit_aliases(prepared, &mut after_engine, 12, balance)?;
    }
    Ok(EngineEffects {
        after_transfer,
        after_harvest,
        after_gor,
        after_token_close,
        after_engine,
    })
}

/// Closes Engine-owned terminal accounts under a signed Sovereign authority.
/// The Coordinator must reconcile the return and atomically complete final cleanup.
pub fn execute_engine_owner_final_cleanup(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    execute_engine_owner_final_cleanup_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        solana_cpi::invoke_signed,
        crate::account_close::close_owned,
        solana_cpi::set_return_data,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_engine_owner_final_cleanup_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
    mut close: impl FnMut(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey) -> Result<(), RuntimeError>,
    publish: impl FnOnce(&[u8]),
) -> Result<(), RuntimeError> {
    let prepared = prepare(executing_program, ids, accounts, data, sysvars, true)?;
    let encoded = sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[1].key.to_bytes(),
        &accounts[3].key.to_bytes(),
        &prepared.engine_return,
    )
    .map_err(RuntimeError::Return)?;
    let effects = expected_engine_effects(accounts, &prepared)?;
    prepared.verify_preimage(accounts)?;
    let seeds: &[&[u8]] = &[
        b"engine_pool",
        accounts[1].key.as_ref(),
        &[prepared.pool_bump],
    ];
    if prepared.engine_return.late_gross_tokens_debited != 0 {
        let instruction = spl_token_2022::instruction::transfer_checked(
            accounts[10].key,
            accounts[5].key,
            accounts[6].key,
            accounts[7].key,
            accounts[3].key,
            &[],
            prepared.engine_return.late_gross_tokens_debited,
            prepared.decimals,
        )
        .map_err(RuntimeError::Program)?;
        invoke(
            &instruction,
            &[
                accounts[5].clone(),
                accounts[6].clone(),
                accounts[7].clone(),
                accounts[3].clone(),
                accounts[10].clone(),
            ],
            &[seeds],
        )
        .map_err(RuntimeError::Program)?;
    }
    reconcile(accounts, &prepared, &effects.after_transfer)?;
    if prepared.late_assets.vault_withheld_to_harvest != 0 {
        let harvested = crate::owner_close_harvest::harvest_vault_withheld_with(
            crate::owner_close_harvest::HarvestAccounts {
                mint: &accounts[6],
                vault: &accounts[5],
                token_program: &accounts[10],
            },
            &crate::owner_close_harvest::HarvestIdentity {
                mint: *accounts[6].key,
                vault: *accounts[5].key,
                vault_authority: *accounts[3].key,
            },
            |ix, infos| invoke(ix, infos, &[]),
        )?;
        if harvested != prepared.late_assets.vault_withheld_to_harvest {
            return Err(RuntimeError::TransferFeeBalanceMismatch);
        }
    }
    reconcile(accounts, &prepared, &effects.after_harvest)?;
    {
        let mut vault = accounts[4]
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        let mut owner = accounts[13]
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        **vault = effects.after_gor[4].lamports;
        **owner = effects.after_gor[13].lamports;
    }
    reconcile(accounts, &prepared, &effects.after_gor)?;
    let instruction = spl_token_2022::instruction::close_account(
        accounts[10].key,
        accounts[5].key,
        accounts[12].key,
        accounts[3].key,
        &[],
    )
    .map_err(RuntimeError::Program)?;
    invoke(
        &instruction,
        &[
            accounts[5].clone(),
            accounts[12].clone(),
            accounts[3].clone(),
            accounts[10].clone(),
        ],
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    reconcile(accounts, &prepared, &effects.after_token_close)?;
    for role in [4usize, 9, 3] {
        close(&accounts[role], &accounts[12], &ids.engine)?;
    }
    reconcile(accounts, &prepared, &effects.after_engine)?;
    if [3usize, 4, 5, 9]
        .into_iter()
        .any(|role| !crate::account_close::closed(&accounts[role]))
    {
        return Err(RuntimeError::AccountRelationship);
    }
    publish(&encoded);
    Ok(())
}

#[must_use = "Final cleanup still requires an authenticated event"]
pub struct InvokedOwnerFinalCleanup {
    prepared: PreparedOwnerFinalCleanup,
    expected: Vec<Snapshot>,
    coordinator: Pubkey,
}

impl InvokedOwnerFinalCleanup {
    pub fn engine_return(&self) -> &ClosePoolAndVaults {
        &self.prepared.engine_return
    }

    pub fn verify_accounts(&self, accounts: &[AccountInfo<'_>]) -> Result<(), RuntimeError> {
        reconcile(accounts, &self.prepared, &self.expected)
    }
}

/// Performs the internal terminal cleanup without emitting an event.
/// This intermediate stage must not be used as an instruction dispatcher.
pub fn invoke_coordinator_owner_final_cleanup(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InvokedOwnerFinalCleanup, RuntimeError> {
    invoke_coordinator_owner_final_cleanup_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
        crate::account_close::close_owned,
    )
}

#[inline(never)]
pub(crate) fn invoke_coordinator_owner_final_cleanup_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
    mut close: impl FnMut(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey) -> Result<(), RuntimeError>,
) -> Result<InvokedOwnerFinalCleanup, RuntimeError> {
    let prepared =
        prepare_owner_final_cleanup_with(executing_program, ids, accounts, data, sysvars)?;
    let after_engine = expected_engine_effects(accounts, &prepared)?.after_engine;
    let mut expected = after_engine.clone();
    for role in [8usize, 2, 1] {
        let balance = expected[role].lamports;
        expect_closed(&mut expected[role]);
        credit_aliases(&prepared, &mut expected, 12, balance)?;
    }
    let instruction = Instruction {
        program_id: ids.engine,
        accounts: accounts[..14]
            .iter()
            .enumerate()
            .map(|(role, account)| AccountMeta {
                pubkey: *account.key,
                is_signer: role == 1 || account.is_signer,
                is_writable: !matches!(role, 1 | 2 | 8) && account.is_writable,
            })
            .collect(),
        data: EngineOwnerFinalCleanupInstruction::CloseOwnerPoolAndVaultsV1 {}
            .encode()
            .map_err(RuntimeError::Abi)?,
    };
    let sovereign_id = prepared.sovereign_id.to_le_bytes();
    let bump = [prepared.sovereign_bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    prepared.verify_preimage(accounts)?;
    let returned = crate::cpi::invoke_owner_final_cleanup_with(
        backend,
        &instruction,
        &accounts[..14],
        &[&seeds],
        &ids.engine,
    )?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let actual = decode_engine_return::<ClosePoolAndVaults>(
        view,
        &ids.engine.to_bytes(),
        &accounts[1].key.to_bytes(),
        &accounts[3].key.to_bytes(),
    )
    .map_err(RuntimeError::Return)?;
    if actual != prepared.engine_return {
        return Err(RuntimeError::Return(ReturnError::SnapshotMismatch));
    }
    reconcile(accounts, &prepared, &after_engine)?;
    for role in [8usize, 2, 1] {
        close(&accounts[role], &accounts[12], &ids.coordinator)?;
    }
    reconcile(accounts, &prepared, &expected)?;
    if [1usize, 2, 3, 4, 5, 8, 9]
        .into_iter()
        .any(|role| !crate::account_close::closed(&accounts[role]))
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(InvokedOwnerFinalCleanup {
        prepared,
        expected,
        coordinator: ids.coordinator,
    })
}

/// Emits the authenticated terminal event after verifying the closed accounts.
pub fn complete_owner_final_cleanup_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerFinalCleanup,
) -> Result<OwnerSovereignFinalizedV1, RuntimeError> {
    complete_owner_final_cleanup_event_with(
        executing_program,
        accounts,
        invoked,
        &mut crate::cpi::SolanaCpi,
    )
}

/// Performs terminal cleanup and emits its event in the disposable-ID fixture.
pub fn execute_coordinator_owner_final_cleanup(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<OwnerSovereignFinalizedV1, RuntimeError> {
    execute_coordinator_owner_final_cleanup_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
        crate::account_close::close_owned,
    )
}

pub(crate) fn execute_coordinator_owner_final_cleanup_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
    close: impl FnMut(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey) -> Result<(), RuntimeError>,
) -> Result<OwnerSovereignFinalizedV1, RuntimeError> {
    let invoked = invoke_coordinator_owner_final_cleanup_with(
        executing_program,
        ids,
        accounts,
        data,
        sysvars,
        backend,
        close,
    )?;
    complete_owner_final_cleanup_event_with(executing_program, accounts, invoked, backend)
}

#[inline(never)]
pub(crate) fn complete_owner_final_cleanup_event_with(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerFinalCleanup,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerSovereignFinalizedV1, RuntimeError> {
    if executing_program != &invoked.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    invoked.verify_accounts(accounts)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&invoked.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[14].key.to_bytes() != authority.address
        || accounts[15].key != &invoked.coordinator
        || !accounts[15].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let event = invoked
        .prepared
        .event
        .as_ref()
        .ok_or(RuntimeError::AccountRelationship)?;
    let instruction = Instruction {
        program_id: invoked.coordinator,
        accounts: vec![AccountMeta::new_readonly(*accounts[14].key, true)],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    backend
        .invoke_signed(
            &instruction,
            &[accounts[14].clone(), accounts[15].clone()],
            &[&[b"__event_authority", &[authority.bump]]],
        )
        .map_err(RuntimeError::Program)?;
    invoked.verify_accounts(accounts)?;
    Ok(*invoked
        .prepared
        .event
        .ok_or(RuntimeError::AccountRelationship)?)
}

pub fn process_owner_final_cleanup_event_cpi(
    executing_program: &Pubkey,
    coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        coordinator,
        accounts,
    )?;
    OwnerSovereignFinalizedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}
