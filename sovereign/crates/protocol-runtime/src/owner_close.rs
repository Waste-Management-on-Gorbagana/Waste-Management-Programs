use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sysvar::{clock::Clock, rent::Rent};
use sovereign_protocol_abi::{
    accounts::{EnginePoolV2, EngineState, GorVault, Lifecycle},
    events::{OwnerSovereignClosedV1, SovereignEventHeader},
    instructions::{
        CoordinatorOwnerCloseInstruction, EngineOwnerCloseInstruction, TransferFeeQuote,
    },
    pda::CoordinatorPda,
    primitives::OptionalPubkey,
    return_data::{
        decode_engine_return, DrainPool, EngineStateSnapshot, ReturnError, RuntimeReturn,
    },
    AccountLayout,
};

use crate::{
    account_snapshot::Snapshot,
    closure_accounting::{plan_owner_drain, OwnerDrainPlan},
    dispatch::ProgramIds,
    fee_policy::LoadedFeePolicyVaults,
    ownership::{
        load_closing_ownership_accounts, load_ownership_accounts, OwnershipOperationError,
    },
    token_vault::{ExpectedWalletTokenAccount, WalletTokenAccountKind},
    transfer_fee::TokenAccountSnapshot,
    RuntimeError,
};

#[must_use = "A close preflight does not execute or authorize transfers; reconcile its preimage and all CPI effects"]
pub struct PreparedOwnerClose {
    pub plan: OwnerDrainPlan,
    pub transfer_fee_quote: TransferFeeQuote,
    pub ownership_revision: u64,
    pub sovereign_after: Vec<u8>,
    preimage: Vec<(Pubkey, bool, bool, Snapshot)>,
}

#[inline(never)]
fn prepare_engine_drain(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    rent: &Rent,
    clock: &Clock,
) -> Result<
    (
        Box<LoadedFeePolicyVaults>,
        OwnerDrainPlan,
        bool,
        TransferFeeQuote,
    ),
    RuntimeError,
> {
    #[cfg(feature = "production-lifecycle")]
    crate::creation_eligibility::validate_production_ids(ids)?;
    #[cfg(not(feature = "production-lifecycle"))]
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = EngineOwnerCloseInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    if accounts
        .iter()
        .enumerate()
        .any(|(i, account)| accounts[..i].iter().any(|other| other.key == account.key))
        || accounts[0].owner != &solana_sdk_ids::system_program::ID
        || !accounts[0].data_is_empty()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let vaults = load_vaults(ids, accounts, rent)?;
    let ownership_accounts = [
        accounts[1].clone(),
        accounts[2].clone(),
        accounts[7].clone(),
        accounts[8].clone(),
    ];
    let ownership = Box::new(load_closing_ownership_accounts(
        executing_program,
        ids,
        &ownership_accounts,
    )?);
    if ownership.coordinator().authority.current_owner != accounts[0].key.to_bytes()
        || ownership.coordinator().authority.permanently_locked
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let floor = &vaults.accounts.sovereign;
    let pool = &vaults.accounts.pool;
    if floor.lifecycle != Lifecycle::Closed
        || !matches!(pool.pool_state, EngineState::Trading | EngineState::Paused)
        || floor.closed_at != clock.unix_timestamp
        || floor.event_sequence == 0
        || floor.engine_pool_closed
        || floor.cumulative_cleanup_rent != 0
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || pool.open_bin_array_count != pool.highest_allocated_page + 1
        || pool.active_bin >= pool.total_bins
        || pool.active_bin / 128 > pool.highest_allocated_page
        || pool.open_vault_count != 2
        || accounts[9].key.to_bytes() != pool.token_program
        || accounts[6].lamports() < rent.minimum_balance(accounts[6].data_len())
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let destination = crate::token_vault::load_wallet_token_snapshot(
        &accounts[6],
        &accounts[5],
        &ExpectedWalletTokenAccount {
            address: *accounts[6].key,
            mint: *accounts[5].key,
            authority: *accounts[0].key,
            token_program: *accounts[9].key,
            kind: WalletTokenAccountKind::Associated,
        },
    )?;
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &accounts[5],
        &Pubkey::new_from_array(pool.token_mint),
        accounts[9].key,
        || Ok(clock.epoch),
    )?;
    let mint = crate::mint::load_mint(&accounts[5], accounts[5].key, accounts[9].key)?;
    let plan = plan_owner_drain(
        pool,
        &vaults.gor_vault,
        accounts[3].try_lamports().map_err(RuntimeError::Program)?,
        rent.minimum_balance(GorVault::LEN),
        accounts[0].try_lamports().map_err(RuntimeError::Program)?,
        &fee,
        [
            TokenAccountSnapshot {
                address: *accounts[4].key,
                balances: vaults.token_balances,
            },
            destination,
        ],
    )?;
    if let Some(config) = mint.transfer_fee_config {
        u64::from(config.withheld_amount)
            .checked_add(plan.vault_withheld_to_harvest)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    } else if plan.vault_withheld_to_harvest != 0 {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    let amounts = plan.transfer.amounts();
    let a = plan.accounting;
    if floor.creator_token_recipient != accounts[6].key.to_bytes()
        || floor.gross_tokens_returned != amounts.gross
        || floor.net_tokens_returned != amounts.net
        || floor.closure_token_transfer_fee != amounts.withheld
        || floor.vault_withheld_harvested_to_mint != plan.vault_withheld_to_harvest
        || floor.total_principal_gor_returned != a.principal_returned
        || floor.total_creator_fees_returned != a.creator_fees_returned
        || floor.total_surplus_gor_returned != a.gor_surplus
        || floor.pre_close_outstanding_settled_tokens != a.pre_close_outstanding_tokens
        || floor.final_creator_fees_accrued != a.final_creator_fees_accrued
        || floor.final_creator_fees_claimed != a.final_creator_fees_claimed
        || floor.highest_allocated_page_at_close != pool.highest_allocated_page
        || floor.remaining_bin_arrays != pool.open_bin_array_count
        || floor.remaining_vaults != pool.open_vault_count
        || (plan.recipient_gor_after != 0 && plan.recipient_gor_after < rent.minimum_balance(0))
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok((
        vaults,
        plan,
        mint.transfer_fee_config.is_some(),
        fee.quote(),
    ))
}

fn drain_return(pool: &EnginePoolV2, plan: &OwnerDrainPlan, quote: TransferFeeQuote) -> DrainPool {
    let amounts = plan.transfer.amounts();
    let accounting = plan.accounting;
    DrainPool {
        gross_tokens_debited: amounts.gross,
        token_transfer_fee: amounts.withheld,
        net_tokens_received: amounts.net,
        withheld_harvested: plan.vault_withheld_to_harvest,
        principal_gor_returned: accounting.principal_returned,
        creator_fees_returned: accounting.creator_fees_returned,
        surplus_gor_returned: accounting.gor_surplus,
        pre_drain_outstanding_settled_tokens: accounting.pre_close_outstanding_tokens,
        fee_epoch: quote.epoch,
        fee_bps: quote.basis_points,
        maximum_fee: quote.maximum_fee,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: pool.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: accounting.gor_rent_retained,
            actual_spendable_token_vault_balance: 0,
            token_vault_withheld_amount: 0,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    }
}

fn unwind_vaults(vaults: &mut LoadedFeePolicyVaults) {
    let pool = &mut vaults.accounts.pool;
    pool.pool_state = EngineState::Unwound;
    pool.spendable_token_reserve = 0;
    pool.principal_gor_reserve = 0;
    pool.outstanding_settled_tokens = 0;
    pool.unclaimed_creator_fees = 0;
    pool.cumulative_creator_fees_claimed = pool.cumulative_creator_fees_accrued;
    vaults.gor_vault.vault_state = sovereign_protocol_abi::accounts::VaultState::Drained;
    vaults.gor_vault.accounted_principal_gor = 0;
    vaults.gor_vault.accounted_creator_fees = 0;
}

pub(crate) fn token_after(
    account: &AccountInfo<'_>,
    expected: TokenAccountSnapshot,
    has_fee: bool,
) -> Result<Vec<u8>, RuntimeError> {
    let mut snapshot = crate::coordinator_sell::ExpectedAccount {
        data: Some(
            account
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .to_vec(),
        ),
        lamports: account.try_lamports().map_err(RuntimeError::Program)?,
        owner: *account.owner,
        executable: account.executable,
    };
    crate::coordinator_sell::update_expected_token(
        &mut snapshot,
        account.owner,
        expected.balances.spendable_tokens,
        expected.balances.withheld_tokens,
        has_fee,
    )?;
    snapshot.data.ok_or(RuntimeError::AccountRelationship)
}

fn reconcile(accounts: &[AccountInfo<'_>], expected: &[Snapshot]) -> Result<(), RuntimeError> {
    if accounts.len() != expected.len() {
        return Err(RuntimeError::AccountRelationship);
    }
    for (account, snapshot) in accounts.iter().zip(expected) {
        if !snapshot.matches(account)? {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(())
}

/// Executes an Engine drain only under a signed, already-closed Sovereign.
/// The Coordinator must reconcile the full transaction and emit its event.
pub fn execute_engine_owner_drain(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<OwnerDrainPlan, RuntimeError> {
    execute_engine_owner_drain_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        solana_cpi::invoke_signed,
        solana_cpi::set_return_data,
    )
}

#[inline(never)]
pub(crate) fn execute_engine_owner_drain_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
    publish: impl FnOnce(&[u8]),
) -> Result<OwnerDrainPlan, RuntimeError> {
    let (rent, clock) = sysvars()?;
    let (mut vaults, plan, has_fee, quote) =
        prepare_engine_drain(executing_program, ids, accounts, data, &rent, &clock)?;
    let mut expected = accounts
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    unwind_vaults(&mut vaults);
    let pool = &vaults.accounts.pool;
    let bump = [pool.bump];
    let pool_after = sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?;
    let gor_after =
        sovereign_protocol_abi::encode_account(&vaults.gor_vault).map_err(RuntimeError::Abi)?;
    let [source, destination] = plan.transfer.expected_accounts();
    if plan.accounting.tokens_returned != 0 {
        expected[4] = expected[4].with_data(&token_after(&accounts[4], source, has_fee)?);
        expected[6] = expected[6].with_data(&token_after(&accounts[6], destination, has_fee)?);
    }
    {
        let mut pool_data = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        let mut gor_data = accounts[3]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if pool_data.len() != pool_after.len() || gor_data.len() != gor_after.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        pool_data.copy_from_slice(&pool_after);
        gor_data.copy_from_slice(&gor_after);
    }
    expected[2] = expected[2].with_data(&pool_after);
    expected[3] = expected[3].with_data(&gor_after);
    if plan.accounting.tokens_returned != 0 {
        let ix = spl_token_2022::instruction::transfer_checked(
            accounts[9].key,
            accounts[4].key,
            accounts[5].key,
            accounts[6].key,
            accounts[2].key,
            &[],
            plan.accounting.tokens_returned,
            pool.token_decimals,
        )
        .map_err(RuntimeError::Program)?;
        invoke(
            &ix,
            &[
                accounts[4].clone(),
                accounts[5].clone(),
                accounts[6].clone(),
                accounts[2].clone(),
                accounts[9].clone(),
            ],
            &[&[b"engine_pool", accounts[1].key.as_ref(), &bump]],
        )
        .map_err(RuntimeError::Program)?;
    }
    reconcile(accounts, &expected)?;
    if plan.vault_withheld_to_harvest != 0 {
        let harvested = crate::owner_close_harvest::harvest_vault_withheld_with(
            crate::owner_close_harvest::HarvestAccounts {
                mint: &accounts[5],
                vault: &accounts[4],
                token_program: &accounts[9],
            },
            &crate::owner_close_harvest::HarvestIdentity {
                mint: *accounts[5].key,
                vault: *accounts[4].key,
                vault_authority: *accounts[2].key,
            },
            |ix, infos| invoke(ix, infos, &[]),
        )?;
        if harvested != plan.vault_withheld_to_harvest {
            return Err(RuntimeError::TransferFeeBalanceMismatch);
        }
        expected[4] = Snapshot::read(&accounts[4])?;
        expected[5] = Snapshot::read(&accounts[5])?;
        reconcile(accounts, &expected)?;
    }
    {
        let mut owner_lamports = accounts[0]
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        let mut vault_lamports = accounts[3]
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        **owner_lamports = plan.recipient_gor_after;
        **vault_lamports = plan.accounting.gor_rent_retained;
    }
    expected[0].lamports = plan.recipient_gor_after;
    expected[3].lamports = plan.accounting.gor_rent_retained;
    reconcile(accounts, &expected)?;
    let returned = drain_return(pool, &plan, quote);
    let encoded = sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[1].key.to_bytes(),
        &accounts[2].key.to_bytes(),
        &returned,
    )
    .map_err(RuntimeError::Return)?;
    publish(&encoded);
    Ok(plan)
}

impl PreparedOwnerClose {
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

#[must_use = "The drain still needs an authenticated close event and subsequent cleanup"]
pub struct InvokedOwnerClose {
    prepared: PreparedOwnerClose,
    engine_return: DrainPool,
    event: OwnerSovereignClosedV1,
    coordinator: Pubkey,
    expected: Vec<Snapshot>,
}

impl InvokedOwnerClose {
    pub fn prepared(&self) -> &PreparedOwnerClose {
        &self.prepared
    }

    pub fn engine_return(&self) -> &DrainPool {
        &self.engine_return
    }

    pub fn verify_accounts(&self, accounts: &[AccountInfo<'_>]) -> Result<(), RuntimeError> {
        verify_coordinator_after(&self.prepared, accounts, &self.expected)
    }
}

fn verify_coordinator_after(
    prepared: &PreparedOwnerClose,
    accounts: &[AccountInfo<'_>],
    expected: &[Snapshot],
) -> Result<(), RuntimeError> {
    if accounts.len() != prepared.preimage.len() {
        return Err(RuntimeError::AccountRelationship);
    }
    for (account, (key, signer, writable, _)) in accounts.iter().zip(&prepared.preimage) {
        if account.key != key || account.is_signer != *signer || account.is_writable != *writable {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    reconcile(accounts, expected)
}

/// Performs the disposable-fixture drain stage. It does not emit a close event
/// or complete cleanup and must not be used as an instruction dispatcher.
pub fn invoke_coordinator_owner_drain(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InvokedOwnerClose, OwnershipOperationError> {
    invoke_coordinator_owner_drain_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
fn expected_coordinator_drain(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    prepared: &PreparedOwnerClose,
    rent: &Rent,
    clock: &Clock,
) -> Result<(Vec<Snapshot>, OwnerSovereignClosedV1, u64, u8), RuntimeError> {
    prepared.verify_preimage(accounts)?;
    let mut vaults = load_vaults(ids, accounts, rent)?;
    let sovereign_id = vaults.accounts.sovereign.sovereign_id;
    let bump = vaults.accounts.sovereign.bump;
    let mint = crate::mint::load_mint(&accounts[5], accounts[5].key, accounts[9].key)?;
    let has_fee = mint.transfer_fee_config.is_some();
    let withdraw_authority: Option<Pubkey> = mint
        .transfer_fee_config
        .and_then(|config| config.withdraw_withheld_authority.into());
    let withdraw_withheld_authority = match withdraw_authority {
        Some(key) => OptionalPubkey {
            present: true,
            key: key.to_bytes(),
        },
        None => OptionalPubkey {
            present: false,
            key: [0; 32],
        },
    };
    let original = &vaults.accounts.sovereign;
    let previous_lifecycle = original.lifecycle;
    let original_creator = original.creator;
    let sequence = original
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    unwind_vaults(&mut vaults);
    let mut expected = accounts
        .iter()
        .map(Snapshot::read)
        .collect::<Result<Vec<_>, _>>()?;
    expected[0].lamports = prepared.plan.recipient_gor_after;
    expected[1] = expected[1].with_data(&prepared.sovereign_after);
    expected[2] = expected[2].with_data(
        &sovereign_protocol_abi::encode_account(&vaults.accounts.pool)
            .map_err(RuntimeError::Abi)?,
    );
    expected[3] = expected[3].with_data(
        &sovereign_protocol_abi::encode_account(&vaults.gor_vault).map_err(RuntimeError::Abi)?,
    );
    expected[3].lamports = prepared.plan.accounting.gor_rent_retained;
    let [mut source, destination] = prepared.plan.transfer.expected_accounts();
    if prepared.plan.vault_withheld_to_harvest != 0 {
        source.balances.withheld_tokens = 0;
        expected[5] = crate::owner_close_harvest::expected_mint_after_harvest(
            &accounts[5],
            prepared.plan.vault_withheld_to_harvest,
        )?;
    }
    expected[4] = expected[4].with_data(&token_after(&accounts[4], source, has_fee)?);
    expected[6] = expected[6].with_data(&token_after(&accounts[6], destination, has_fee)?);
    let returned = drain_return(
        &vaults.accounts.pool,
        &prepared.plan,
        prepared.transfer_fee_quote,
    );
    let accounting = prepared.plan.accounting;
    let remaining_state_accounts = returned
        .snapshot
        .open_bin_array_count
        .checked_add(5)
        .and_then(|count| u8::try_from(count).ok())
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let event = OwnerSovereignClosedV1 {
        header: SovereignEventHeader {
            event_version: OwnerSovereignClosedV1::VERSION,
            sovereign_id,
            sovereign: accounts[1].key.to_bytes(),
            engine_pool: accounts[2].key.to_bytes(),
            sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        original_creator,
        current_owner: accounts[0].key.to_bytes(),
        ownership_revision: prepared.ownership_revision,
        token_mint: accounts[5].key.to_bytes(),
        token_program: accounts[9].key.to_bytes(),
        token_recipient: accounts[6].key.to_bytes(),
        gor_recipient: accounts[0].key.to_bytes(),
        withdraw_withheld_authority,
        previous_lifecycle,
        accounted_tokens: accounting.accounted_tokens,
        token_surplus: accounting.token_surplus,
        gor_returned: accounting.gor_returned,
        gor_rent_retained: accounting.gor_rent_retained,
        final_creator_fees_accrued: accounting.final_creator_fees_accrued,
        final_creator_fees_claimed: accounting.final_creator_fees_claimed,
        highest_allocated_page: vaults.accounts.pool.highest_allocated_page,
        remaining_bin_arrays: returned.snapshot.open_bin_array_count,
        remaining_state_accounts,
        engine_drain: returned,
    };
    event.encode_cpi().map_err(RuntimeError::Abi)?;
    prepared.verify_preimage(accounts)?;
    Ok((expected, event, sovereign_id, bump))
}

#[inline(never)]
pub(crate) fn invoke_coordinator_owner_drain_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<InvokedOwnerClose, OwnershipOperationError> {
    let (rent, clock) = sysvars()?;
    let prepared = prepare_owner_close_with(executing_program, ids, accounts, data, || {
        Ok((rent.clone(), clock.clone()))
    })?;
    let (expected, event, sovereign_id, bump) =
        expected_coordinator_drain(ids, accounts, &prepared, &rent, &clock)?;
    let engine_instruction = EngineOwnerCloseInstruction::DrainOwnerPoolV1 {};
    let metas = engine_instruction
        .account_schema()
        .declared
        .iter()
        .zip(accounts.iter())
        .map(|(spec, account)| solana_instruction::AccountMeta {
            pubkey: *account.key,
            is_signer: spec.privileges.signer,
            is_writable: spec.privileges.writable,
        })
        .collect();
    let cpi = Instruction {
        program_id: ids.engine,
        accounts: metas,
        data: engine_instruction.encode().map_err(RuntimeError::Abi)?,
    };
    let inner: Vec<_> = accounts[..10]
        .iter()
        .cloned()
        .chain(core::iter::once(accounts[10].clone()))
        .collect();
    let sovereign_id = sovereign_id.to_le_bytes();
    let bump = [bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    prepared.verify_preimage(accounts)?;
    {
        let mut sovereign = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if sovereign.len() != prepared.sovereign_after.len() {
            return Err(RuntimeError::AccountRelationship.into());
        }
        sovereign.copy_from_slice(&prepared.sovereign_after);
    }
    let returned =
        crate::cpi::invoke_owner_drain_with(backend, &cpi, &inner, &[&seeds], &ids.engine)?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let actual = decode_engine_return::<DrainPool>(
        view,
        &ids.engine.to_bytes(),
        &accounts[1].key.to_bytes(),
        &accounts[2].key.to_bytes(),
    )
    .map_err(RuntimeError::Return)?;
    if actual != event.engine_drain {
        return Err(RuntimeError::Return(ReturnError::SnapshotMismatch).into());
    }
    verify_coordinator_after(&prepared, accounts, &expected)?;
    Ok(InvokedOwnerClose {
        prepared,
        engine_return: actual,
        event,
        coordinator: ids.coordinator,
        expected,
    })
}

/// Emits the authenticated drain event after verifying the reconciled stage.
pub fn complete_owner_close_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerClose,
) -> Result<OwnerSovereignClosedV1, RuntimeError> {
    complete_owner_close_event_with(
        executing_program,
        accounts,
        invoked,
        &mut crate::cpi::SolanaCpi,
    )
}

/// Executes the fixture close drain and event. Account cleanup remains separate.
pub fn execute_coordinator_owner_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<OwnerSovereignClosedV1, OwnershipOperationError> {
    execute_coordinator_owner_close_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
pub(crate) fn execute_coordinator_owner_close_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerSovereignClosedV1, OwnershipOperationError> {
    let invoked = invoke_coordinator_owner_drain_with(
        executing_program,
        ids,
        accounts,
        data,
        sysvars,
        backend,
    )?;
    Ok(complete_owner_close_event_with(
        executing_program,
        accounts,
        invoked,
        backend,
    )?)
}

#[inline(never)]
pub(crate) fn complete_owner_close_event_with(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    invoked: InvokedOwnerClose,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<OwnerSovereignClosedV1, RuntimeError> {
    if executing_program != &invoked.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    invoked.verify_accounts(accounts)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&invoked.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[11].key.to_bytes() != authority.address
        || accounts[12].key != &invoked.coordinator
        || !accounts[12].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let instruction = Instruction {
        program_id: invoked.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[11].key,
            true
        )],
        data: invoked.event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    backend
        .invoke_signed(
            &instruction,
            &[accounts[11].clone(), accounts[12].clone()],
            &[&[b"__event_authority", &[authority.bump]]],
        )
        .map_err(RuntimeError::Program)?;
    invoked.verify_accounts(accounts)?;
    Ok(invoked.event)
}

pub fn process_owner_close_event_cpi(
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
    OwnerSovereignClosedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[inline(never)]
fn load_vaults(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    rent: &Rent,
) -> Result<Box<LoadedFeePolicyVaults>, RuntimeError> {
    Ok(Box::new(
        crate::fee_policy::load_fee_policy_vaults_with_rent(
            &accounts[1],
            &accounts[2],
            &accounts[3],
            &accounts[4],
            &accounts[5],
            ids,
            || Ok(rent.clone()),
        )?,
    ))
}

/// Prepares a disposable-ID close without changing accounts or moving assets.
pub fn prepare_owner_close(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedOwnerClose, OwnershipOperationError> {
    prepare_owner_close_with(executing_program, ids, accounts, data, || {
        Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?))
    })
}

#[inline(never)]
pub(crate) fn prepare_owner_close_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sysvars: impl FnOnce() -> Result<(Rent, Clock), RuntimeError>,
) -> Result<PreparedOwnerClose, OwnershipOperationError> {
    #[cfg(feature = "production-lifecycle")]
    crate::creation_eligibility::validate_production_ids(ids)?;
    #[cfg(not(feature = "production-lifecycle"))]
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let instruction = CoordinatorOwnerCloseInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    if accounts
        .iter()
        .enumerate()
        .any(|(i, account)| accounts[..i].iter().any(|other| other.key == account.key))
        || accounts[0].owner != &solana_sdk_ids::system_program::ID
        || !accounts[0].data_is_empty()
        || accounts[10].key != &ids.engine
        || accounts[12].key != &ids.coordinator
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let event_authority = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if accounts[11].key.to_bytes() != event_authority.address {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let (rent, clock) = sysvars()?;
    let mut vaults = load_vaults(ids, accounts, &rent)?;
    let ownership_accounts = [
        accounts[1].clone(),
        accounts[2].clone(),
        accounts[7].clone(),
        accounts[8].clone(),
    ];
    let ownership = Box::new(load_ownership_accounts(
        executing_program,
        ids,
        &ownership_accounts,
    )?);
    ownership.authorize_owner_close(&accounts[0], executing_program, ids, &ownership_accounts)?;
    let floor = &vaults.accounts.sovereign;
    let pool = &vaults.accounts.pool;
    if !matches!(
        (floor.lifecycle, pool.pool_state),
        (Lifecycle::Open, EngineState::Trading) | (Lifecycle::Paused, EngineState::Paused)
    ) || floor.engine_pool_closed
        || floor.closed_at != 0
        || floor.creator_token_recipient != [0; 32]
        || floor.highest_allocated_page_at_close != 0
        || floor.remaining_bin_arrays != 0
        || floor.remaining_vaults != 0
        || floor.cumulative_cleanup_rent != 0
        || floor.closure_token_transfer_fee != 0
        || floor.vault_withheld_harvested_to_mint != 0
        || [
            floor.gross_tokens_returned,
            floor.net_tokens_returned,
            floor.total_principal_gor_returned,
            floor.total_creator_fees_returned,
            floor.total_surplus_gor_returned,
            floor.pre_close_outstanding_settled_tokens,
            floor.final_creator_fees_accrued,
            floor.final_creator_fees_claimed,
        ]
        .iter()
        .any(|value| *value != 0)
        || pool.core_bins != u32::from(sovereign_engine_math::CORE_BINS)
        || pool.extension_bins != u32::from(sovereign_engine_math::EXTENSION_BINS)
        || pool.total_bins != u32::from(sovereign_engine_math::TOTAL_BINS)
        || pool.highest_allocated_page >= pool.total_bins.div_ceil(128)
        || pool.open_bin_array_count != pool.highest_allocated_page + 1
        || pool.active_bin >= pool.total_bins
        || pool.active_bin / 128 > pool.highest_allocated_page
        || pool.open_vault_count != 2
        || accounts[9].key.to_bytes() != pool.token_program
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    if accounts[6].lamports() < rent.minimum_balance(accounts[6].data_len()) {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let destination = crate::token_vault::load_wallet_token_snapshot(
        &accounts[6],
        &accounts[5],
        &ExpectedWalletTokenAccount {
            address: *accounts[6].key,
            mint: *accounts[5].key,
            authority: *accounts[0].key,
            token_program: *accounts[9].key,
            kind: WalletTokenAccountKind::Associated,
        },
    )?;
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &accounts[5],
        &Pubkey::new_from_array(pool.token_mint),
        accounts[9].key,
        || Ok(clock.epoch),
    )?;
    let plan = plan_owner_drain(
        pool,
        &vaults.gor_vault,
        accounts[3].try_lamports().map_err(RuntimeError::Program)?,
        rent.minimum_balance(GorVault::LEN),
        accounts[0].try_lamports().map_err(RuntimeError::Program)?,
        &fee,
        [
            TokenAccountSnapshot {
                address: *accounts[4].key,
                balances: vaults.token_balances,
            },
            destination,
        ],
    )?;
    if plan.vault_withheld_to_harvest != 0 {
        let mint = crate::mint::load_mint(&accounts[5], accounts[5].key, accounts[9].key)?;
        let config = mint
            .transfer_fee_config
            .ok_or(RuntimeError::TokenAccountPolicy)?;
        u64::from(config.withheld_amount)
            .checked_add(plan.vault_withheld_to_harvest)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    }
    if plan.recipient_gor_after != 0 && plan.recipient_gor_after < rent.minimum_balance(0) {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let amounts = plan.transfer.amounts();
    let accounting = plan.accounting;
    let floor = &mut vaults.accounts.sovereign;
    floor.event_sequence = floor
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    floor.lifecycle = Lifecycle::Closed;
    floor.closed_at = clock.unix_timestamp;
    floor.creator_token_recipient = accounts[6].key.to_bytes();
    floor.gross_tokens_returned = amounts.gross;
    floor.net_tokens_returned = amounts.net;
    floor.closure_token_transfer_fee = amounts.withheld;
    floor.vault_withheld_harvested_to_mint = plan.vault_withheld_to_harvest;
    floor.total_principal_gor_returned = accounting.principal_returned;
    floor.total_creator_fees_returned = accounting.creator_fees_returned;
    floor.total_surplus_gor_returned = accounting.gor_surplus;
    floor.pre_close_outstanding_settled_tokens = accounting.pre_close_outstanding_tokens;
    floor.final_creator_fees_accrued = accounting.final_creator_fees_accrued;
    floor.final_creator_fees_claimed = accounting.final_creator_fees_claimed;
    floor.highest_allocated_page_at_close = vaults.accounts.pool.highest_allocated_page;
    floor.remaining_bin_arrays = vaults.accounts.pool.open_bin_array_count;
    floor.remaining_vaults = vaults.accounts.pool.open_vault_count;
    let sovereign_after = floor.encode().map_err(RuntimeError::Abi)?;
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
    Ok(PreparedOwnerClose {
        plan,
        transfer_fee_quote: fee.quote(),
        ownership_revision: ownership.coordinator().authority.ownership_revision,
        sovereign_after,
        preimage,
    })
}
