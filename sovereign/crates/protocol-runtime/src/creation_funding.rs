use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{
    accounts::{
        BinArray, EnginePool, EnginePoolV2, GorVault, Sovereign, SovereignName, SovereignV2,
    },
    errors::CoordinatorError,
    pda::LEGACY_TOKEN_PROGRAM,
    AccountLayout,
};
use spl_token_2022::{extension::ExtensionType, state::Account};

use crate::{
    creation::{prepare_sovereign_creation, PreparedSovereignCreation},
    dispatch::ProgramIds,
    RuntimeError,
};

macro_rules! initial_sovereign_record {
    ($record:ident, $creation:expr, $returned:expr, $created_at:expr;
        $($evidence:ident: $value:expr),+ $(,)?) => {{
        let creation = $creation;
        let returned = $returned;
        let addresses = creation.addresses();
        let terms = creation.terms();
        let creator = creation.creator().to_bytes();
        $record {
            account_version: $record::VERSION,
            bump: addresses.sovereign.bump,
            lifecycle: sovereign_protocol_abi::accounts::Lifecycle::Open,
            trading_mode: sovereign_protocol_abi::accounts::TradingMode::Restricted,
            creator_control_renounced: false,
            token_decimals: creation.token().mint().base.decimals,
            display_name: terms.name().display_name.clone(),
            image_uri: terms.image_uri().clone(),
            sovereign_id: terms.sovereign_id(),
            normalized_name_hash: terms.name().normalized_name_hash,
            creator,
            token_mint: *crate::creation_approval::CreationTokenView::mint_address(creation.token()),
            token_program: *crate::creation_approval::CreationTokenView::token_program(creation.token()),
            $($evidence: $value,)+
            engine_pool: addresses.engine_pool.address,
            sovereign_name: addresses.name.address,
            engine_token_vault: addresses.token_vault.address,
            engine_gor_vault: addresses.gor_vault.address,
            rent_refund_recipient: creator,
            base_price: terms.base_price(),
            initial_spendable_inventory: returned.initialization.actual_inventory,
            fee_policy: returned.policy.clone(),
            created_at: $created_at,
            closed_at: 0,
            event_sequence: 0,
            cumulative_cleanup_rent: 0,
            creator_token_recipient: [0; 32],
            gross_tokens_returned: 0,
            closure_token_transfer_fee: 0,
            net_tokens_returned: 0,
            vault_withheld_harvested_to_mint: 0,
            total_principal_gor_returned: 0,
            total_creator_fees_returned: 0,
            total_surplus_gor_returned: 0,
            pre_close_outstanding_settled_tokens: 0,
            final_creator_fees_accrued: 0,
            final_creator_fees_claimed: 0,
            highest_allocated_page_at_close: 0,
            remaining_bin_arrays: 0,
            remaining_vaults: 0,
            engine_pool_closed: false,
        }
    }};
}

macro_rules! initial_creation_event {
    ($event:ident, $sovereign:expr, $pool:expr, $returned:expr, $protocol:expr, $address:expr, $slot:expr;
        $($evidence:ident: $value:expr),+ $(,)?) => {{
        let sovereign = $sovereign;
        let pool = $pool;
        let returned = $returned;
        let protocol = $protocol;
        let initial = &returned.initialization;
        let snapshot = &initial.snapshot;
        $event {
            header: sovereign_protocol_abi::events::SovereignEventHeader {
                event_version: $event::VERSION,
                sovereign_id: sovereign.sovereign_id,
                sovereign: $address,
                engine_pool: sovereign.engine_pool,
                sequence: sovereign.event_sequence,
                slot: $slot,
                unix_timestamp: sovereign.created_at,
            },
            creator: sovereign.creator,
            rent_refund_recipient: sovereign.rent_refund_recipient,
            display_name: sovereign.display_name.clone(),
            normalized_name_hash: sovereign.normalized_name_hash,
            image_uri: sovereign.image_uri.clone(),
            token_mint: sovereign.token_mint,
            token_program: sovereign.token_program,
            token_decimals: sovereign.token_decimals,
            $($evidence: $value,)+
            requested_inventory: initial.requested_inventory,
            source_debit: initial.source_debit,
            creation_transfer_fee: initial.creation_transfer_fee,
            actual_inventory_received: initial.actual_inventory,
            base_price: sovereign.base_price,
            virtual_gor_offset: initial.virtual_gor_offset,
            principal_gor_reserve: snapshot.principal_gor_reserve,
            spendable_token_reserve: snapshot.spendable_token_reserve,
            outstanding_settled_tokens: snapshot.outstanding_settled_tokens,
            core_bins: pool.core_bins,
            extension_bins: pool.extension_bins,
            total_bins: initial.total_bins,
            bin_zero_capacity: initial.bin_zero_capacity,
            p_end_bps: sovereign_engine_math::END_BPS as u16,
            active_bin: snapshot.active_bin,
            highest_allocated_page: pool.highest_allocated_page,
            open_bin_array_count: snapshot.open_bin_array_count,
            policy: sovereign.fee_policy.clone(),
            protocol_max_swap_fee_bps: protocol.max_swap_fee_bps,
            effective_buy_fee_bps: sovereign.fee_policy.buy_tiers[0].fee_bps.min(protocol.max_swap_fee_bps),
            effective_sell_fee_bps: sovereign.fee_policy.sell_fee_bps.min(protocol.max_swap_fee_bps),
            lifecycle: sovereign.lifecycle,
            trading_mode: sovereign.trading_mode,
            creator_control_renounced: sovereign.creator_control_renounced,
            token_vault: sovereign.engine_token_vault,
            gor_vault: sovereign.engine_gor_vault,
            sovereign_name: sovereign.sovereign_name,
            creation_fee_paid: protocol.creation_fee_lamports,
            min_initial_inventory_received: returned.minimum_inventory,
            fee_epoch: returned.transfer_fee.epoch,
            fee_bps: returned.transfer_fee.basis_points,
            maximum_fee: returned.transfer_fee.maximum_fee,
            actual_gor_vault_balance: snapshot.actual_gor_vault_balance,
            actual_spendable_token_vault_balance: snapshot.actual_spendable_token_vault_balance,
            token_vault_withheld_amount: snapshot.token_vault_withheld_amount,
        }
    }};
}

fn creation_identity_records<T: crate::creation_approval::CreationTokenView>(
    creation: &PreparedSovereignCreation<T>,
) -> Result<
    (
        sovereign_protocol_abi::accounts::ProtocolState,
        SovereignName,
    ),
    RuntimeError,
> {
    let terms = creation.terms();
    let mut protocol = creation.token().protocol().clone();
    if protocol.sovereign_counter != terms.sovereign_id() {
        return Err(RuntimeError::AccountRelationship);
    }
    protocol.sovereign_counter =
        protocol
            .sovereign_counter
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow,
            ))?;
    if protocol.sovereign_counter != terms.next_sovereign_counter() {
        return Err(RuntimeError::AccountRelationship);
    }
    let creator = creation.creator().to_bytes();
    Ok((
        protocol,
        SovereignName {
            account_version: SovereignName::VERSION,
            bump: creation.addresses().name.bump,
            creator,
            normalized_name_hash: terms.name().normalized_name_hash,
            sovereign: creation.addresses().sovereign.address,
            rent_refund_recipient: creator,
        },
    ))
}

fn initial_ownership_records(
    sovereign: [u8; 32],
    engine_pool: [u8; 32],
    creator: [u8; 32],
    coordinator_bump: u8,
    engine_bump: u8,
) -> (
    sovereign_protocol_abi::accounts::SovereignOwnershipV1,
    sovereign_protocol_abi::accounts::EngineOwnershipV1,
) {
    use sovereign_protocol_abi::{
        accounts::{
            EngineOwnershipV1, OwnershipAuthorityV1, OwnershipOfferV1, SovereignOwnershipV1,
        },
        primitives::OptionalPubkey,
    };
    let authority = OwnershipAuthorityV1 {
        sovereign,
        engine_pool,
        original_creator: creator,
        current_owner: creator,
        permanently_locked: false,
        ownership_revision: 0,
    };
    (
        SovereignOwnershipV1 {
            account_version: SovereignOwnershipV1::VERSION,
            bump: coordinator_bump,
            authority: authority.clone(),
            sale_nonce: 0,
            offer: OwnershipOfferV1 {
                active: false,
                price_lamports: 0,
                expires_at_slot: 0,
                designated_buyer: OptionalPubkey {
                    present: false,
                    key: [0; 32],
                },
            },
        },
        EngineOwnershipV1 {
            account_version: EngineOwnershipV1::VERSION,
            bump: engine_bump,
            authority,
        },
    )
}

#[cfg(feature = "creation-eligibility")]
pub mod eligibility;

pub fn check_legacy_creation_policy() -> Result<(), ProgramError> {
    // Legacy account lists cannot enforce the separate admin decision.
    if cfg!(feature = "admin-eligibility") {
        Err(ProgramError::InvalidInstructionData)
    } else {
        Ok(())
    }
}

#[inline(never)]
pub fn execute_coordinator_fee_policy_creation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<CompletedUnlockedFeePolicyCreation, RuntimeError> {
    check_legacy_creation_policy().map_err(RuntimeError::Program)?;
    let mut bounded;
    let mut fallback;
    let local = match <&[AccountInfo<'_>; 21]>::try_from(accounts) {
        Ok(accounts) => {
            bounded = (*accounts).clone();
            &mut bounded[..]
        }
        Err(_) => {
            fallback = accounts.to_vec();
            &mut fallback[..]
        }
    };
    execute_coordinator_fee_policy_creation_with(
        executing_program,
        ids,
        local,
        data,
        (crate::sysvars::read_rent, crate::sysvars::read_clock),
        (
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds, engine| {
                crate::cpi::invoke_fee_policy_initialization_with(
                    &mut crate::cpi::SolanaCpi,
                    instruction,
                    infos,
                    seeds,
                    engine,
                )
            },
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
            },
        ),
    )
}

#[inline(never)]
fn execute_coordinator_fee_policy_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    (read_rent, read_clock): (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    ),
    (invoke_system, invoke_engine, invoke_ownership, invoke_event): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
) -> Result<CompletedUnlockedFeePolicyCreation, RuntimeError> {
    let mut prepared = prepare_unlocked_creation_entry(
        executing_program,
        ids,
        accounts,
        data,
        (read_rent, read_clock),
    )?;
    execute_prepared_unlocked_creation_with(
        executing_program,
        ids,
        accounts,
        &mut prepared,
        (invoke_system, invoke_engine, invoke_ownership, invoke_event),
    )
}

#[inline(never)]
fn execute_prepared_unlocked_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    prepared: &mut PreparedUnlockedCreationEntry,
    (mut invoke_system, invoke_engine, invoke_ownership, invoke_event): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        impl FnOnce(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
) -> Result<CompletedUnlockedFeePolicyCreation, RuntimeError> {
    let funding = prepared
        .funding
        .take()
        .ok_or(RuntimeError::AccountRelationship)?;
    let committed = fund_prepared_fee_policy_creation_with(
        executing_program,
        ids,
        &mut accounts[..19],
        &prepared.internal,
        (funding, core::mem::take(&mut prepared.expected)),
        (prepared.rent.clone(), prepared.clock.clone()),
        (&mut invoke_system, invoke_engine),
    )?;
    verify_creation_accounts(
        &ids.coordinator,
        &ids.engine,
        &prepared.expected_ownership,
        executing_program,
        ids,
        &accounts[19..],
    )?;
    committed.complete_unlocked_creation_with(
        executing_program,
        ids,
        accounts,
        core::mem::take(&mut prepared.rent),
        (invoke_system, invoke_ownership, invoke_event),
    )
}

struct PreparedUnlockedCreationEntry {
    rent: Rent,
    clock: solana_sysvar::clock::Clock,
    internal: Vec<u8>,
    funding: Option<FeePolicyCreationFundingPlan>,
    expected: Vec<CreationAccountSnapshot>,
    expected_ownership: [CreationAccountSnapshot; 2],
}

#[inline(never)]
fn prepare_unlocked_creation_entry(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    (read_rent, read_clock): (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    ),
) -> Result<PreparedUnlockedCreationEntry, RuntimeError> {
    use sovereign_protocol_abi::{
        accounts::{EngineOwnershipV1, SovereignOwnershipV1},
        instructions::{CoordinatorFeePolicyCreateInstruction, CoordinatorInstruction},
    };
    let draft = CoordinatorFeePolicyCreateInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    if accounts.len() != 21 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let schema = draft.account_schema();
    let CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args } = draft;
    let internal = CoordinatorInstruction::CreateSovereign { args }
        .encode()
        .map_err(RuntimeError::Abi)?;
    let creation = prepare_sovereign_creation(executing_program, ids, &accounts[..19], &internal)?;
    let addresses: [[u8; 32]; 21] = core::array::from_fn(|index| accounts[index].key.to_bytes());
    crate::validate_runtime_metas(schema, accounts, &addresses)?;
    validate_creation_ownership_targets(ids, accounts)?;
    let mut expected = snapshot_creation_accounts(accounts)?;
    let rent = read_rent()?;
    let funding = FeePolicyCreationFundingPlan {
        inner: alloc::boxed::Box::new(prepare_creation_funding_from_prepared(
            ids,
            &accounts[..19],
            creation,
            || Ok(rent.clone()),
            [SovereignV2::LEN, EnginePoolV2::LEN],
        )?),
    };
    let mut ownership_top_up = 0_u64;
    for (role, length) in [
        (19, SovereignOwnershipV1::LEN),
        (20, EngineOwnershipV1::LEN),
    ] {
        ownership_top_up = ownership_top_up
            .checked_add(
                rent.minimum_balance(length)
                    .max(1)
                    .saturating_sub(expected[role].account.lamports),
            )
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow,
            ))?;
    }
    if funding.creator_balance_after() < ownership_top_up {
        return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
    }
    let clock = read_clock()?;
    verify_creation_accounts(
        &ids.coordinator,
        &ids.engine,
        &expected,
        executing_program,
        ids,
        accounts,
    )?;
    let engine_ownership = expected.pop().ok_or(RuntimeError::AccountRelationship)?;
    let coordinator_ownership = expected.pop().ok_or(RuntimeError::AccountRelationship)?;
    let expected_ownership = [coordinator_ownership, engine_ownership];
    Ok(PreparedUnlockedCreationEntry {
        rent,
        clock,
        internal,
        funding: Some(funding),
        expected,
        expected_ownership,
    })
}

#[derive(Debug, PartialEq)]
#[must_use = "Native completion is not SBF certification or permission to route creation"]
pub struct CompletedUnlockedFeePolicyCreation {
    ownership: CompletedOwnershipInitialization,
    event: alloc::boxed::Box<sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1>,
}

const _: () = {
    assert!(core::mem::size_of::<CompletedUnlockedFeePolicyCreation>() <= 1024);
    assert!(
        core::mem::size_of::<sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1>(
        ) <= 1536
    );
};

impl CompletedUnlockedFeePolicyCreation {
    pub fn ownership(&self) -> &CompletedOwnershipInitialization {
        &self.ownership
    }

    pub fn event(&self) -> &sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1 {
        &self.event
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.ownership
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

fn validate_creation_ownership_targets(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    use sovereign_protocol_abi::pda::OwnershipPda;
    if accounts.len() != 21 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let sovereign = accounts[6].key.to_bytes();
    let engine_pool = accounts[8].key.to_bytes();
    let canonical = [
        OwnershipPda::Coordinator {
            sovereign: &sovereign,
        }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?,
        OwnershipPda::Engine {
            engine_pool: &engine_pool,
        }
        .derive(&ids.engine.to_bytes())
        .map_err(RuntimeError::Pda)?,
    ];
    for (role, derived) in [19, 20].into_iter().zip(canonical) {
        let target = &accounts[role];
        if target.key.to_bytes() != derived.address
            || target.owner != &solana_system_interface::program::ID
            || target.is_signer
            || !target.is_writable
            || target.executable
            || accounts[..role].iter().any(|other| other.key == target.key)
            || !target
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    Ok(())
}

#[cfg(test)]
#[inline(never)]
fn prepare_coordinator_fee_policy_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    (read_rent, read_clock): (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    ),
    (invoke_system, invoke_engine): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
    ),
) -> Result<CommittedFeePolicyCreation, RuntimeError> {
    use sovereign_protocol_abi::instructions::{
        CoordinatorFeePolicyCreateInstruction, CoordinatorInstruction,
    };
    let draft = CoordinatorFeePolicyCreateInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    let mut schema = draft.account_schema();
    schema.declared = &schema.declared[..19];
    let CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args } = draft;
    let internal = CoordinatorInstruction::CreateSovereign { args }
        .encode()
        .map_err(RuntimeError::Abi)?;
    let _creation = prepare_sovereign_creation(executing_program, ids, accounts, &internal)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(schema, accounts, &addresses)?;
    let rent = read_rent()?;
    let clock = read_clock()?;
    let plan = prepare_fee_policy_creation_funding_with(
        executing_program,
        ids,
        accounts,
        &internal,
        || Ok(rent.clone()),
    )?;
    let expected = snapshot_creation_accounts(accounts)?;
    let snapshot_storage = (expected.as_ptr(), expected.capacity());
    let protected_storage: Vec<_> = [0, 2, 3, 4, 5, 12, 14, 15, 16, 17, 18]
        .into_iter()
        .map(|role| {
            (
                role,
                expected[role]
                    .account
                    .data
                    .as_ref()
                    .map(|bytes| (bytes.as_ptr(), bytes.capacity())),
            )
        })
        .collect();
    let committed = fund_prepared_fee_policy_creation_with(
        executing_program,
        ids,
        accounts,
        &internal,
        (plan, expected),
        (rent, clock),
        (invoke_system, invoke_engine),
    )?;
    let expected = &committed.invoked.verified.prepared.allocated.expected;
    assert_eq!((expected.as_ptr(), expected.capacity()), snapshot_storage);
    for (role, storage) in protected_storage {
        assert_eq!(
            expected[role]
                .account
                .data
                .as_ref()
                .map(|bytes| (bytes.as_ptr(), bytes.capacity())),
            storage,
            "protected account {role} snapshot must be reused",
        );
    }
    Ok(committed)
}

#[inline(never)]
fn fund_prepared_fee_policy_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    internal: &[u8],
    (plan, mut expected): (FeePolicyCreationFundingPlan, Vec<CreationAccountSnapshot>),
    (rent, clock): (Rent, solana_sysvar::clock::Clock),
    (mut invoke_system, invoke_engine): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
    ),
) -> Result<CommittedFeePolicyCreation, RuntimeError> {
    verify_creation_accounts(
        &ids.coordinator,
        &ids.engine,
        &expected,
        executing_program,
        ids,
        accounts,
    )?;
    let snapshots: &mut [CreationAccountSnapshot; 19] = expected
        .as_mut_slice()
        .try_into()
        .map_err(|_| RuntimeError::AccountRelationship)?;
    execute_creation_funding_with_snapshots(
        &plan.inner,
        accounts,
        &mut snapshots.each_mut().map(|snapshot| FundingAccountSnapshot {
            account: &mut snapshot.account,
            data_digest: snapshot.data_digest.as_ref(),
        }),
        |instruction, infos| {
            let mut inner = [infos[0].clone(), infos[1].clone(), infos[2].clone()];
            invoke_system(instruction, &mut inner, &[])
        },
    )?;
    let funded = FundedFeePolicySovereignCreation { plan };
    let expected = allocate_coordinator_creation_with(
        &funded.plan.inner,
        executing_program,
        ids,
        accounts,
        internal,
        Some(expected),
        &mut invoke_system,
    )?;
    let allocated = AllocatedFeePolicyCoordinatorCreation {
        funded,
        coordinator_program: *executing_program,
        engine_program: ids.engine,
        expected,
    };
    let prepared = allocated.prepare_engine_initialization_with(
        executing_program,
        ids,
        accounts,
        || Ok(rent),
        || Ok(clock.epoch),
    )?;
    let invoked = prepared.invoke_engine_with(executing_program, ids, accounts, invoke_engine)?;
    invoked.commit_coordinator_with(executing_program, ids, accounts, || Ok(clock))
}

#[cfg(test)]
fn execute_coordinator_fee_policy_market_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    sysvars: (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    ),
    (invoke_system, invoke_engine, invoke_event): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
        impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ),
) -> Result<CompletedFeePolicyCreation, RuntimeError> {
    let committed = prepare_coordinator_fee_policy_creation_with(
        executing_program,
        ids,
        accounts,
        data,
        sysvars,
        (invoke_system, invoke_engine),
    )?;
    committed.complete_event_with(executing_program, ids, accounts, invoke_event)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreationAccountFunding {
    pub address: Pubkey,
    pub owner: Pubkey,
    pub data_len: usize,
    pub balance_before: u64,
    pub rent_minimum: u64,
    pub top_up: u64,
    pub balance_after: u64,
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Funding plans require atomic creation and verified live balances before execution"]
pub struct CreationFundingPlan {
    creation: PreparedSovereignCreation,
    accounts: Vec<CreationAccountFunding>,
    creator_balance_before: u64,
    treasury_balance_before: u64,
    creator_balance_after: u64,
    treasury_balance_after: u64,
    total_rent_top_up: u64,
    required_creator_balance: u64,
}

impl CreationFundingPlan {
    pub fn creation(&self) -> &PreparedSovereignCreation {
        &self.creation
    }
    pub fn accounts(&self) -> &[CreationAccountFunding] {
        &self.accounts
    }
    pub fn creator_balance_before(&self) -> u64 {
        self.creator_balance_before
    }
    pub fn treasury_balance_before(&self) -> u64 {
        self.treasury_balance_before
    }
    pub fn creator_balance_after(&self) -> u64 {
        self.creator_balance_after
    }
    pub fn treasury_balance_after(&self) -> u64 {
        self.treasury_balance_after
    }
    pub fn total_rent_top_up(&self) -> u64 {
        self.total_rent_top_up
    }
    pub fn required_creator_balance(&self) -> u64 {
        self.required_creator_balance
    }

    pub fn transfer_instructions(&self) -> Vec<Instruction> {
        funding_transfer_instructions(
            self.creation.creator(),
            &Pubkey::new_from_array(self.creation.token().protocol().treasury),
            self.creation.token().protocol().creation_fee_lamports,
            &self.accounts,
        )
    }

    fn transfers(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        core::iter::once((2, self.creation.token().protocol().creation_fee_lamports))
            .chain(
                self.accounts
                    .iter()
                    .enumerate()
                    .map(|(index, account)| (index + 6, account.top_up)),
            )
            .filter(|(_, amount)| *amount != 0)
    }
}

fn funding_transfer_instructions(
    creator: &Pubkey,
    treasury: &Pubkey,
    fee: u64,
    targets: &[CreationAccountFunding],
) -> Vec<Instruction> {
    core::iter::once((*treasury, fee))
        .chain(targets.iter().map(|target| (target.address, target.top_up)))
        .filter(|(_, amount)| *amount != 0)
        .map(|(destination, amount)| {
            solana_system_interface::instruction::transfer(creator, &destination, amount)
        })
        .collect()
}

fn funding_transfer_instruction<'a>(
    stored: &'a mut Option<Instruction>,
    creator: &Pubkey,
    destination: &Pubkey,
    amount: u64,
) -> Result<&'a Instruction, RuntimeError> {
    let instruction = stored.get_or_insert_with(|| {
        solana_system_interface::instruction::transfer(creator, destination, amount)
    });
    instruction.accounts[1].pubkey = *destination;
    instruction.data.clear();
    bincode::serialize_into(
        &mut instruction.data,
        &solana_system_interface::instruction::SystemInstruction::Transfer { lamports: amount },
    )
    .map_err(|_| RuntimeError::Program(ProgramError::InvalidInstructionData))?;
    Ok(instruction)
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Draft V2 funding is a read-only plan, not verified funding or authorization to use frozen allocation paths"]
pub struct FeePolicyCreationFundingPlan {
    inner: alloc::boxed::Box<CreationFundingPlan>,
}

impl FeePolicyCreationFundingPlan {
    pub fn creation(&self) -> &PreparedSovereignCreation {
        self.inner.creation()
    }
    pub fn accounts(&self) -> &[CreationAccountFunding] {
        self.inner.accounts()
    }
    pub fn creator_balance_before(&self) -> u64 {
        self.inner.creator_balance_before()
    }
    pub fn treasury_balance_before(&self) -> u64 {
        self.inner.treasury_balance_before()
    }
    pub fn creator_balance_after(&self) -> u64 {
        self.inner.creator_balance_after()
    }
    pub fn treasury_balance_after(&self) -> u64 {
        self.inner.treasury_balance_after()
    }
    pub fn total_rent_top_up(&self) -> u64 {
        self.inner.total_rent_top_up()
    }
    pub fn required_creator_balance(&self) -> u64 {
        self.inner.required_creator_balance()
    }
    pub fn transfer_instructions(&self) -> Vec<Instruction> {
        self.inner.transfer_instructions()
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Draft V2 funding must be followed by revised allocation, measured inventory and atomic creation commit"]
pub struct FundedFeePolicySovereignCreation {
    plan: FeePolicyCreationFundingPlan,
}

impl FundedFeePolicySovereignCreation {
    pub fn plan(&self) -> &FeePolicyCreationFundingPlan {
        &self.plan
    }

    pub fn allocate_coordinator_accounts_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
    ) -> Result<AllocatedFeePolicyCoordinatorCreation, RuntimeError> {
        self.allocate_coordinator_accounts_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            data,
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    #[inline(never)]
    fn allocate_coordinator_accounts_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<AllocatedFeePolicyCoordinatorCreation, RuntimeError> {
        let expected = allocate_coordinator_creation_with(
            &self.plan.inner,
            executing_program,
            ids,
            accounts,
            data,
            None,
            invoke,
        )?;
        Ok(AllocatedFeePolicyCoordinatorCreation {
            funded: self,
            coordinator_program: *executing_program,
            engine_program: ids.engine,
            expected,
        })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Draft V2 Coordinator allocation still requires revised Engine initialization, measured inventory and atomic state commit"]
pub struct AllocatedFeePolicyCoordinatorCreation {
    funded: FundedFeePolicySovereignCreation,
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    expected: Vec<CreationAccountSnapshot>,
}

macro_rules! trace_creation_phase {
    ($phase:expr) => {
        #[cfg(feature = "creation-heap-trace")]
        solana_program::log::sol_log_64(0x50484153, $phase, 0, 0, 0);
    };
}

impl AllocatedFeePolicyCoordinatorCreation {
    pub fn funded(&self) -> &FundedFeePolicySovereignCreation {
        &self.funded
    }

    pub fn invoke_engine_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InvokedFeePolicyEngineCreation, RuntimeError> {
        let prepared =
            self.prepare_engine_initialization_checked(executing_program, ids, accounts)?;
        prepared.invoke_engine_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            |instruction, infos, seeds, expected_engine| {
                crate::cpi::invoke_fee_policy_initialization_with(
                    &mut crate::cpi::SolanaCpi,
                    instruction,
                    infos,
                    seeds,
                    expected_engine,
                )
            },
        )
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        verify_creation_accounts(
            &self.coordinator_program,
            &self.engine_program,
            &self.expected,
            executing_program,
            ids,
            accounts,
        )
    }

    pub fn prepare_engine_initialization_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<PreparedFeePolicyEngineCreation, RuntimeError> {
        self.prepare_engine_initialization_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            || crate::sysvars::read_clock().map(|clock| clock.epoch),
        )
    }

    #[inline(never)]
    fn prepare_engine_initialization_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    ) -> Result<PreparedFeePolicyEngineCreation, RuntimeError> {
        trace_creation_phase!(1);
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let rent = read_rent()?;
        let model = prepare_fee_policy_engine_model(
            self.funded.plan().creation(),
            &self.funded.plan().accounts()[2..6],
            (accounts, [8, 9, 10, 11, 12, 13]),
            &rent,
            read_epoch,
            || self.verify_current_accounts(executing_program, ids, accounts),
        )?;
        Ok(PreparedFeePolicyEngineCreation {
            allocated: self,
            state: model.state,
            returned: model.returned,
            expected: model.expected,
        })
    }
}

struct FeePolicyEngineModel {
    state: alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>,
    returned: sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1,
    expected: CreationAccountChanges,
}

#[inline(never)]
fn prepare_fee_policy_engine_model<T: crate::creation_approval::CreationTokenView>(
    creation: &PreparedSovereignCreation<T>,
    funding: &[CreationAccountFunding],
    (accounts, roles): (&[AccountInfo<'_>], [usize; 6]),
    rent: &Rent,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    verify: impl FnOnce() -> Result<(), RuntimeError>,
) -> Result<FeePolicyEngineModel, RuntimeError> {
    use sovereign_protocol_abi::return_data::{
        EngineStateSnapshot, InitializePool, InitializePoolInventoryFeePolicyV1,
    };
    let [pool_role, page_role, gor_role, vault_role, mint_role, source_role] = roles;
    for target in funding {
        if target.balance_after < rent.minimum_balance(target.data_len).max(1) {
            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
        }
    }
    let mint = Pubkey::new_from_array(*creation.token().mint_address());
    let token_program = Pubkey::new_from_array(*creation.token().token_program());
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &accounts[mint_role],
        &mint,
        &token_program,
        read_epoch,
    )?;
    let has_fee = creation.token().mint().transfer_fee_config.is_some();
    trace_creation_phase!(2);
    let vault_bytes = crate::engine_initialization::InitialTokenVaultInputs {
        mint,
        token_program,
        authority: Pubkey::new_from_array(creation.addresses().engine_pool.address),
        data_len: funding[3].data_len,
        lamports: funding[3].balance_after,
        has_transfer_fee: has_fee,
    }
    .encode(rent, true)?;
    trace_creation_phase!(3);
    let vault_base =
        Account::unpack(&vault_bytes[..Account::LEN]).map_err(RuntimeError::Program)?;
    let transfer = fee.plan_transfer(
        creation.terms().requested_inventory(),
        *creation.source(),
        crate::transfer_fee::TokenAccountSnapshot {
            address: funding[3].address,
            balances: crate::token_vault::TokenVaultBalances {
                spendable_tokens: vault_base.amount,
                withheld_tokens: 0,
            },
        },
    )?;
    let amounts = transfer.amounts();
    trace_creation_phase!(4);
    let state = creation.plan_initial_fee_policy_engine_state(amounts.net)?;
    trace_creation_phase!(5);
    verify()?;
    let mut expected = CreationAccountChanges::snapshot_engine_targets(
        accounts,
        [pool_role, page_role, gor_role, vault_role, source_role],
    )?;
    trace_creation_phase!(6);
    for (role, target) in [pool_role, page_role, gor_role, vault_role]
        .into_iter()
        .zip(funding)
    {
        expected.account_mut(role)?.owner = target.owner;
    }
    expected.account_mut(pool_role)?.data =
        Some(sovereign_protocol_abi::encode_account(state.pool()).map_err(RuntimeError::Abi)?);
    trace_creation_phase!(7);
    sovereign_protocol_abi::AccountLayout::validate_encoding(state.page_zero())
        .map_err(RuntimeError::Abi)?;
    expected.account_mut(page_role)?.data = None;
    trace_creation_phase!(8);
    expected.account_mut(gor_role)?.data =
        Some(sovereign_protocol_abi::encode_account(state.gor_vault()).map_err(RuntimeError::Abi)?);
    trace_creation_phase!(9);
    expected.account_mut(vault_role)?.data = Some(vault_bytes);
    let [source_after, vault_after] = transfer.expected_accounts();
    crate::coordinator_sell::update_expected_token(
        expected.account_mut(source_role)?,
        &token_program,
        source_after.balances.spendable_tokens,
        source_after.balances.withheld_tokens,
        false,
    )?;
    crate::coordinator_sell::update_expected_token(
        expected.account_mut(vault_role)?,
        &token_program,
        vault_after.balances.spendable_tokens,
        vault_after.balances.withheld_tokens,
        has_fee,
    )?;
    let source_bytes = accounts[source_role]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?;
    let source_base =
        Account::unpack(&source_bytes[..Account::LEN]).map_err(RuntimeError::Program)?;
    if source_base.is_native.is_some() {
        expected.account_mut(source_role)?.lamports = expected
            .account(source_role)?
            .lamports
            .checked_sub(amounts.gross)
            .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
        expected.account_mut(vault_role)?.lamports = expected
            .account(vault_role)?
            .lamports
            .checked_add(amounts.gross)
            .ok_or(RuntimeError::TokenCreditOverflow)?;
    }
    let pool = state.pool();
    let returned = InitializePoolInventoryFeePolicyV1 {
        policy: pool.fee_policy.clone(),
        minimum_inventory: creation.terms().min_initial_inventory_received(),
        transfer_fee: fee.quote(),
        initialization: InitializePool {
            requested_inventory: creation.terms().requested_inventory(),
            source_debit: amounts.gross,
            creation_transfer_fee: amounts.withheld,
            actual_inventory: amounts.net,
            virtual_gor_offset: pool.virtual_gor_offset,
            bin_zero_capacity: pool.bin_zero_capacity,
            total_bins: pool.total_bins,
            initialized_bins: state.page_zero().initialized_bins,
            snapshot: EngineStateSnapshot {
                principal_gor_reserve: pool.principal_gor_reserve,
                spendable_token_reserve: pool.spendable_token_reserve,
                unclaimed_creator_fees: pool.unclaimed_creator_fees,
                cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
                cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
                outstanding_settled_tokens: pool.outstanding_settled_tokens,
                actual_gor_vault_balance: expected.account(gor_role)?.lamports,
                actual_spendable_token_vault_balance: vault_after.balances.spendable_tokens,
                token_vault_withheld_amount: vault_after.balances.withheld_tokens,
                active_bin: pool.active_bin,
                active_page: state.page_zero().page_index,
                open_bin_array_count: pool.open_bin_array_count,
                open_vault_count: pool.open_vault_count,
                pool_state: pool.pool_state,
            },
        },
    };
    trace_creation_phase!(10);
    let mut encoded_return = [0; sovereign_protocol_abi::return_data::ENGINE_HEADER_LEN
            + <InitializePoolInventoryFeePolicyV1 as sovereign_protocol_abi::return_data::EnginePayload>::LEN as usize];
    sovereign_protocol_abi::return_data::encode_engine_return_into(
        &creation.addresses().sovereign.address,
        &creation.addresses().engine_pool.address,
        &returned,
        &mut encoded_return,
    )
    .map_err(RuntimeError::Return)?;
    trace_creation_phase!(11);
    Ok(FeePolicyEngineModel {
        state: alloc::boxed::Box::new(state),
        returned,
        expected,
    })
}

fn fee_policy_creation_engine_instruction<T: crate::creation_approval::CreationTokenView>(
    creation: &PreparedSovereignCreation<T>,
    transfer_fee_quote: sovereign_protocol_abi::instructions::TransferFeeQuote,
) -> Result<Instruction, RuntimeError> {
    use sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction;
    let data = EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
        sovereign_id: creation.terms().sovereign_id(),
        base_price: creation.terms().base_price(),
        requested_inventory: creation.terms().requested_inventory(),
        min_initial_inventory_received: creation.terms().min_initial_inventory_received(),
        transfer_fee_quote,
    }
    .encode()
    .map_err(RuntimeError::Abi)?;
    Ok(creation.initialize_pool_instruction_with_data(data))
}

#[derive(Debug, PartialEq)]
#[must_use = "Expected creation state is not execution: invoke the Engine, capture its runtime return immediately, and reconcile all accounts"]
pub struct PreparedFeePolicyEngineCreation {
    allocated: AllocatedFeePolicyCoordinatorCreation,
    state: alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>,
    returned: sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1,
    expected: CreationAccountChanges,
}

const _: () = {
    assert!(core::mem::size_of::<PreparedFeePolicyEngineCreation>() <= 768);
    assert!(
        core::mem::size_of::<CreationFundingPlan>()
            + core::mem::size_of::<crate::creation::InitialFeePolicyEngineState>()
            <= 3072
    );
};

impl PreparedFeePolicyEngineCreation {
    pub fn engine_instruction(&self) -> Result<Instruction, RuntimeError> {
        fee_policy_creation_engine_instruction(
            self.allocated.funded.plan().creation(),
            self.returned.transfer_fee,
        )
    }

    #[inline(never)]
    fn invoke_engine_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
            &Pubkey,
        ) -> Result<Option<(Pubkey, Vec<u8>)>, RuntimeError>,
    ) -> Result<InvokedFeePolicyEngineCreation, RuntimeError> {
        trace_creation_phase!(12);
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let instruction = self.engine_instruction()?;
        trace_creation_phase!(13);
        let creation = self.allocated.funded.plan().creation();
        let sovereign_id = creation.terms().sovereign_id().to_le_bytes();
        let bump = [creation.addresses().sovereign.bump];
        let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
        let roles = [6, 8, 0, 12, 13, 11, 10, 9, 14, 16, 15];
        let mut inner = roles.map(|role| accounts[role].clone());
        trace_creation_phase!(14);
        let returned = invoke(&instruction, &mut inner, &[&seeds], &ids.engine)?;
        trace_creation_phase!(15);
        for (role, account) in roles.into_iter().zip(inner) {
            accounts[role] = account;
        }
        let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
        let view = returned
            .as_ref()
            .zip(producer.as_ref())
            .map(
                |((_, data), program)| sovereign_protocol_abi::return_data::RuntimeReturn {
                    program,
                    data,
                },
            );
        let verified = self.reconcile_return_checked(executing_program, ids, accounts, view)?;
        trace_creation_phase!(16);
        Ok(InvokedFeePolicyEngineCreation { verified })
    }

    pub fn allocated(&self) -> &AllocatedFeePolicyCoordinatorCreation {
        &self.allocated
    }
    pub fn state(&self) -> &crate::creation::InitialFeePolicyEngineState {
        &self.state
    }
    pub fn expected_return(
        &self,
    ) -> &sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1 {
        &self.returned
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.allocated
            .verify_current_accounts(executing_program, ids, accounts)
    }

    pub fn reconcile_return_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        runtime_return: Option<sovereign_protocol_abi::return_data::RuntimeReturn<'_>>,
    ) -> Result<VerifiedFeePolicyEngineCreation, RuntimeError> {
        let addresses = self.allocated.funded.plan().creation().addresses();
        let returned = sovereign_protocol_abi::return_data::decode_engine_return::<
            sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1,
        >(
            runtime_return,
            &self.allocated.engine_program.to_bytes(),
            &addresses.sovereign.address,
            &addresses.engine_pool.address,
        )
        .map_err(RuntimeError::Return)?;
        if returned != self.returned {
            return Err(RuntimeError::Return(
                sovereign_protocol_abi::return_data::ReturnError::SnapshotMismatch,
            ));
        }
        self.verify_expected_accounts(executing_program, ids, accounts)?;
        Ok(VerifiedFeePolicyEngineCreation { prepared: self })
    }

    fn verify_expected_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        verify_creation_accounts_with_changes(
            &self.allocated.coordinator_program,
            &self.allocated.engine_program,
            &self.allocated.expected,
            executing_program,
            ids,
            accounts,
            &self.expected.accounts,
        )?;
        verify_creation_page(
            &accounts[9],
            &self.allocated.expected[9].key,
            &ids.engine,
            self.state.page_zero(),
        )?;
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Reconciled Engine creation still requires matching Coordinator state commit and events in the same atomic transaction"]
pub struct VerifiedFeePolicyEngineCreation {
    prepared: PreparedFeePolicyEngineCreation,
}

#[derive(Debug, PartialEq)]
#[must_use = "Invoked Engine creation still requires matching Coordinator commit and events in the same transaction"]
pub struct InvokedFeePolicyEngineCreation {
    verified: VerifiedFeePolicyEngineCreation,
}

impl InvokedFeePolicyEngineCreation {
    pub fn commit_coordinator_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CommittedFeePolicyCreation, RuntimeError> {
        self.commit_coordinator_with(executing_program, ids, accounts, crate::sysvars::read_clock)
    }

    #[inline(never)]
    fn commit_coordinator_with(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_clock: impl FnOnce() -> Result<solana_sysvar::clock::Clock, RuntimeError>,
    ) -> Result<CommittedFeePolicyCreation, RuntimeError> {
        trace_creation_phase!(17);
        self.verify_current_accounts(executing_program, ids, accounts)?;
        trace_creation_phase!(18);
        let clock = read_clock()?;
        trace_creation_phase!(19);
        let created_at = clock.unix_timestamp;
        let creation = self.verified.prepared.allocated.funded.plan().creation();
        let (protocol, name) = creation_identity_records(creation)?;
        let sovereign = initial_sovereign_record!(SovereignV2, creation, self.verified.returned(), created_at;
            approved_token: accounts[3].key.to_bytes(),
            vetted_launcher: accounts[4].key.to_bytes(),
            launcher_verifier: accounts[5].key.to_bytes(),
        );
        let mut writes = [
            (
                1,
                self.verified.prepared.allocated.expected[1]
                    .account
                    .data
                    .take()
                    .ok_or(RuntimeError::AccountRelationship)?,
            ),
            (
                6,
                self.verified.prepared.allocated.expected[6]
                    .account
                    .data
                    .take()
                    .ok_or(RuntimeError::AccountRelationship)?,
            ),
            (
                7,
                self.verified.prepared.allocated.expected[7]
                    .account
                    .data
                    .take()
                    .ok_or(RuntimeError::AccountRelationship)?,
            ),
        ];
        trace_creation_phase!(20);
        sovereign_protocol_abi::encode_account_into(&protocol, &mut writes[0].1)
            .map_err(RuntimeError::Abi)?;
        trace_creation_phase!(21);
        sovereign_protocol_abi::encode_account_into(&sovereign, &mut writes[1].1)
            .map_err(RuntimeError::Abi)?;
        sovereign_protocol_abi::encode_account_into(&name, &mut writes[2].1)
            .map_err(RuntimeError::Abi)?;
        trace_creation_phase!(22);
        {
            let mut protocol_bytes = accounts[1]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            let mut sovereign_bytes = accounts[6]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            let mut name_bytes = accounts[7]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            if protocol_bytes.len() != writes[0].1.len()
                || sovereign_bytes.len() != writes[1].1.len()
                || name_bytes.len() != writes[2].1.len()
            {
                return Err(RuntimeError::AccountRelationship);
            }
            protocol_bytes.copy_from_slice(&writes[0].1);
            sovereign_bytes.copy_from_slice(&writes[1].1);
            name_bytes.copy_from_slice(&writes[2].1);
        }
        for (role, bytes) in writes {
            let original = &self.verified.prepared.allocated.expected[role].account;
            self.verified.prepared.expected.accounts.push((
                role,
                crate::coordinator_sell::ExpectedAccount {
                    owner: original.owner,
                    executable: original.executable,
                    lamports: original.lamports,
                    data: Some(bytes),
                },
            ));
        }
        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(CommittedFeePolicyCreation {
            invoked: self,
            sovereign,
            name,
            protocol,
            creation_slot: clock.slot,
        })
    }

    pub fn verified(&self) -> &VerifiedFeePolicyEngineCreation {
        &self.verified
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.verified
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Coordinator creation state is installed, but creation events must still succeed in the same atomic transaction"]
pub struct CommittedFeePolicyCreation {
    invoked: InvokedFeePolicyEngineCreation,
    sovereign: SovereignV2,
    name: SovereignName,
    protocol: sovereign_protocol_abi::accounts::ProtocolState,
    creation_slot: u64,
}

impl CommittedFeePolicyCreation {
    pub fn complete_event_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CompletedFeePolicyCreation, RuntimeError> {
        self.complete_event_with(
            executing_program,
            ids,
            accounts,
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds).map_err(RuntimeError::Program)
            },
        )
    }

    fn complete_event_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
    ) -> Result<CompletedFeePolicyCreation, RuntimeError> {
        let event = self.prepare_event_checked(executing_program, ids, accounts)?;
        emit_fee_policy_creation_event_with(executing_program, accounts, &event, invoke)?;
        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(CompletedFeePolicyCreation {
            committed: self,
            event,
        })
    }

    #[inline(never)]
    fn prepare_event_checked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1, RuntimeError>
    {
        use sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1;
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let sovereign = &self.sovereign;
        let prepared = self.invoked.verified().prepared();
        let approval = prepared
            .allocated()
            .funded()
            .plan()
            .creation()
            .token()
            .approval();
        let pool = prepared.state().pool();
        let returned = self.invoked.verified().returned();
        let event = initial_creation_event!(
            SovereignInventoryFeePolicyCreatedV1, sovereign, pool, returned,
            &self.protocol, accounts[6].key.to_bytes(), self.creation_slot;
            vetted_launcher: sovereign.vetted_launcher,
            launcher_program: approval.launcher_program,
            approved_token: sovereign.approved_token,
            launcher_verifier: sovereign.launcher_verifier,
            verifier_program: approval.verifier_program,
            verifier_version: approval.verifier_version,
            approval_generation: approval.approval_generation,
            proof_type: approval.proof_type,
            canonical_origin_account: approval.canonical_origin_account,
            proof_hash: approval.proof_hash,
            verification_slot: approval.verification_slot,
            extension_snapshot_hash: approval.extension_snapshot_hash,
            token_policy_version: approval.token_policy_version,
        );
        Ok(event)
    }

    pub fn sovereign(&self) -> &SovereignV2 {
        &self.sovereign
    }
    pub fn name(&self) -> &SovereignName {
        &self.name
    }
    pub fn protocol(&self) -> &sovereign_protocol_abi::accounts::ProtocolState {
        &self.protocol
    }
    pub fn invoked(&self) -> &InvokedFeePolicyEngineCreation {
        &self.invoked
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.invoked
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
pub struct CompletedFeePolicyCreation {
    committed: CommittedFeePolicyCreation,
    event: sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1,
}

impl CompletedFeePolicyCreation {
    pub fn initialize_ownership_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CompletedOwnershipInitialization, RuntimeError> {
        self.initialize_ownership_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            crate::sysvars::read_rent,
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    fn initialize_ownership_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        invoke_engine: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<CompletedOwnershipInitialization, RuntimeError> {
        self.committed.initialize_ownership_with(
            executing_program,
            ids,
            accounts,
            read_rent,
            invoke_system,
            invoke_engine,
        )
    }

    pub fn prepare_ownership_initialization_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<PreparedOwnershipInitialization, RuntimeError> {
        self.prepare_ownership_initialization_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
        )
    }

    fn prepare_ownership_initialization_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    ) -> Result<PreparedOwnershipInitialization, RuntimeError> {
        self.committed.prepare_ownership_initialization_with(
            executing_program,
            ids,
            accounts,
            read_rent,
        )
    }
}

impl CommittedFeePolicyCreation {
    #[inline(never)]
    fn complete_unlocked_creation_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        rent: Rent,
        (invoke_system, invoke_ownership, invoke_event): (
            impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
            impl FnOnce(
                &Instruction,
                &mut [AccountInfo<'info>],
                &[&[&[u8]]],
            ) -> Result<(), ProgramError>,
            impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
        ),
    ) -> Result<CompletedUnlockedFeePolicyCreation, RuntimeError> {
        let event = alloc::boxed::Box::new(self.prepare_event_checked(
            executing_program,
            ids,
            &accounts[..19],
        )?);
        let ownership = self.initialize_ownership_with(
            executing_program,
            ids,
            accounts,
            || Ok(rent),
            invoke_system,
            invoke_ownership,
        )?;
        emit_fee_policy_creation_event_with(executing_program, accounts, &event, invoke_event)?;
        ownership.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(CompletedUnlockedFeePolicyCreation { ownership, event })
    }

    #[inline(never)]
    fn initialize_ownership_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        invoke_engine: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<CompletedOwnershipInitialization, RuntimeError> {
        let mut cached_rent = None;
        let prepared =
            self.prepare_ownership_initialization_with(executing_program, ids, accounts, || {
                let rent = read_rent()?;
                cached_rent = Some(rent.clone());
                Ok(rent)
            })?;
        let rent = cached_rent.ok_or(RuntimeError::AccountRelationship)?;
        prepared.complete_with(
            executing_program,
            ids,
            accounts,
            rent,
            invoke_system,
            invoke_engine,
        )
    }

    #[inline(never)]
    fn prepare_ownership_initialization_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    ) -> Result<PreparedOwnershipInitialization, RuntimeError> {
        use sovereign_protocol_abi::{
            accounts::{EngineOwnershipV1, SovereignOwnershipV1},
            pda::OwnershipPda,
        };
        if accounts.len() != 21 {
            return Err(RuntimeError::Metas(
                sovereign_protocol_abi::account_metas::MetaError::AccountCount,
            ));
        }
        self.verify_current_accounts(executing_program, ids, &accounts[..19])?;
        validate_creation_ownership_targets(ids, accounts)?;
        let sovereign = accounts[6].key.to_bytes();
        let engine_pool = accounts[8].key.to_bytes();
        let coordinator_pda = OwnershipPda::Coordinator {
            sovereign: &sovereign,
        }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
        let engine_pda = OwnershipPda::Engine {
            engine_pool: &engine_pool,
        }
        .derive(&ids.engine.to_bytes())
        .map_err(RuntimeError::Pda)?;
        let expected_ownership = alloc::boxed::Box::new([
            snapshot_creation_account(&accounts[19])?,
            snapshot_creation_account(&accounts[20])?,
        ]);
        let rent = read_rent()?;
        let creator = self.sovereign().creator;
        let mut expected = self.invoked.verified.prepared.allocated.expected;
        for (role, account) in self.invoked.verified.prepared.expected.accounts {
            expected[role].account = account;
        }
        let state = self.invoked.verified.prepared.state;
        let (coordinator, engine) = initial_ownership_records(
            sovereign,
            engine_pool,
            creator,
            coordinator_pda.bump,
            engine_pda.bump,
        );
        let mut encoded_coordinator = [0; SovereignOwnershipV1::LEN];
        sovereign_protocol_abi::encode_account_into(&coordinator, &mut encoded_coordinator)
            .map_err(RuntimeError::Abi)?;
        let mut encoded_engine = [0; EngineOwnershipV1::LEN];
        sovereign_protocol_abi::encode_account_into(&engine, &mut encoded_engine)
            .map_err(RuntimeError::Abi)?;
        let mut funding = self
            .invoked
            .verified
            .prepared
            .allocated
            .funded
            .plan
            .inner
            .accounts;
        funding.clear();
        let mut total_top_up = 0_u64;
        for (index, (owner, data_len)) in [
            (ids.coordinator, encoded_coordinator.len()),
            (ids.engine, encoded_engine.len()),
        ]
        .into_iter()
        .enumerate()
        {
            let role = index + 19;
            let balance_before = expected_ownership[index].account.lamports;
            let rent_minimum = rent.minimum_balance(data_len).max(1);
            let top_up = rent_minimum.saturating_sub(balance_before);
            total_top_up = total_top_up
                .checked_add(top_up)
                .ok_or(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow,
                ))?;
            funding.push(CreationAccountFunding {
                address: *accounts[role].key,
                owner,
                data_len,
                balance_before,
                rent_minimum,
                top_up,
                balance_after: balance_before.checked_add(top_up).ok_or(
                    RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow),
                )?,
            });
        }
        let creator_balance_after = expected[0]
            .account
            .lamports
            .checked_sub(total_top_up)
            .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
        Ok(PreparedOwnershipInitialization {
            coordinator_program: ids.coordinator,
            engine_program: ids.engine,
            coordinator,
            engine,
            funding,
            creator_balance_after,
            total_top_up,
            expected,
            expected_ownership,
            state,
        })
    }
}

impl CompletedFeePolicyCreation {
    pub fn committed(&self) -> &CommittedFeePolicyCreation {
        &self.committed
    }
    pub fn event(&self) -> &sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1 {
        &self.event
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.committed
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Fresh-creation ownership plan: both records still require funding, signed allocation and atomic installation"]
pub struct PreparedOwnershipInitialization {
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    coordinator: sovereign_protocol_abi::accounts::SovereignOwnershipV1,
    engine: sovereign_protocol_abi::accounts::EngineOwnershipV1,
    funding: Vec<CreationAccountFunding>,
    creator_balance_after: u64,
    total_top_up: u64,
    expected: Vec<CreationAccountSnapshot>,
    // Boxed to keep the staged by-value ownership chain under the SBF frame
    // limit after snapshots gained digest expectations.
    expected_ownership: alloc::boxed::Box<[CreationAccountSnapshot; 2]>,
    state: alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>,
}

impl PreparedOwnershipInitialization {
    #[inline(never)]
    fn complete_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        rent: Rent,
        mut invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
        invoke_engine: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<CompletedOwnershipInitialization, RuntimeError> {
        let funded = self.fund_with(
            executing_program,
            ids,
            accounts,
            || Ok(rent.clone()),
            |instruction, infos| {
                let mut inner = [infos[0].clone(), infos[1].clone(), infos[2].clone()];
                invoke_system(instruction, &mut inner, &[])
            },
        )?;
        let allocated = funded.allocate_coordinator_with(
            executing_program,
            ids,
            accounts,
            || Ok(rent),
            invoke_system,
        )?;
        let initialized =
            allocated.initialize_engine_with(executing_program, ids, accounts, invoke_engine)?;
        let completed =
            initialized.install_coordinator_checked(executing_program, ids, accounts)?;
        completed.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(completed)
    }

    pub fn coordinator(&self) -> &sovereign_protocol_abi::accounts::SovereignOwnershipV1 {
        &self.coordinator
    }
    pub fn engine(&self) -> &sovereign_protocol_abi::accounts::EngineOwnershipV1 {
        &self.engine
    }
    pub fn funding(&self) -> &[CreationAccountFunding] {
        &self.funding
    }
    pub fn total_top_up(&self) -> u64 {
        self.total_top_up
    }
    pub fn creator_balance_after(&self) -> u64 {
        self.creator_balance_after
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        if accounts.len() != 21 {
            return Err(RuntimeError::AccountRelationship);
        }
        verify_creation_accounts(
            &self.coordinator_program,
            &self.engine_program,
            &self.expected,
            executing_program,
            ids,
            &accounts[..19],
        )?;
        verify_creation_accounts(
            &self.coordinator_program,
            &self.engine_program,
            &self.expected_ownership[..],
            executing_program,
            ids,
            &accounts[19..],
        )?;
        if self.expected_ownership[1].account.owner == self.engine_program {
            let mut encoded = [0; sovereign_protocol_abi::accounts::EngineOwnershipV1::LEN];
            sovereign_protocol_abi::encode_account_into(&self.engine, &mut encoded)
                .map_err(RuntimeError::Abi)?;
            if &**accounts[20]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                != encoded.as_slice()
            {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        verify_creation_page(
            &accounts[9],
            &self.expected[9].key,
            &ids.engine,
            self.state.page_zero(),
        )
    }

    pub fn fund_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<FundedOwnershipInitialization, RuntimeError> {
        self.fund_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
        )
    }

    #[inline(never)]
    fn fund_with<'info>(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'info>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>]) -> Result<(), ProgramError>,
    ) -> Result<FundedOwnershipInitialization, RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let rent = read_rent()?;
        if self
            .funding
            .iter()
            .any(|target| target.balance_after < rent.minimum_balance(target.data_len).max(1))
        {
            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
        }
        for (index, target) in self.funding.iter().enumerate() {
            if target.top_up == 0 {
                continue;
            }
            for snapshot in &mut self.expected {
                if snapshot.key == *accounts[0].key {
                    snapshot.account.lamports = snapshot
                        .account
                        .lamports
                        .checked_sub(target.top_up)
                        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
                }
            }
            self.expected_ownership[index].account.lamports = target.balance_after;
            let instruction = solana_system_interface::instruction::transfer(
                accounts[0].key,
                &target.address,
                target.top_up,
            );
            invoke(
                &instruction,
                &[
                    accounts[0].clone(),
                    accounts[index + 19].clone(),
                    accounts[16].clone(),
                ],
            )
            .map_err(RuntimeError::Program)?;
            self.verify_current_accounts(executing_program, ids, accounts)?;
        }
        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(FundedOwnershipInitialization { prepared: self })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Ownership rent is funded, but both records still require signed allocation and atomic installation"]
pub struct FundedOwnershipInitialization {
    prepared: PreparedOwnershipInitialization,
}

impl FundedOwnershipInitialization {
    pub fn allocate_coordinator_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<AllocatedCoordinatorOwnershipInitialization, RuntimeError> {
        self.allocate_coordinator_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            crate::sysvars::read_rent,
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    #[inline(never)]
    fn allocate_coordinator_with<'info>(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        mut invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<AllocatedCoordinatorOwnershipInitialization, RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let rent = read_rent()?;
        if self
            .prepared
            .funding
            .iter()
            .any(|target| target.balance_after < rent.minimum_balance(target.data_len).max(1))
        {
            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
        }
        let sovereign = self.prepared.coordinator.authority.sovereign;
        let canonical = sovereign_protocol_abi::pda::OwnershipPda::Coordinator {
            sovereign: &sovereign,
        }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
        canonical
            .validate(&accounts[19].key.to_bytes(), self.prepared.coordinator.bump)
            .map_err(RuntimeError::Pda)?;
        let bump = [canonical.bump];
        let seeds: &[&[u8]] = &[b"sovereign_ownership_v1", &sovereign, &bump];
        let target = *accounts[19].key;
        let data_len = sovereign_protocol_abi::accounts::SovereignOwnershipV1::LEN;
        let mut instruction =
            solana_system_interface::instruction::assign(&target, &ids.coordinator);
        for allocate in [true, false] {
            let operation = if allocate {
                self.prepared.expected_ownership[0].account.data = Some(alloc::vec![0; data_len]);
                solana_system_interface::instruction::SystemInstruction::Allocate {
                    space: data_len as u64,
                }
            } else {
                self.prepared.expected_ownership[0].account.owner = ids.coordinator;
                solana_system_interface::instruction::SystemInstruction::Assign {
                    owner: ids.coordinator,
                }
            };
            instruction.data.clear();
            bincode::serialize_into(&mut instruction.data, &operation)
                .map_err(|_| RuntimeError::Program(ProgramError::InvalidInstructionData))?;
            let mut infos = [accounts[19].clone(), accounts[16].clone()];
            invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
            accounts[19] = infos[0].clone();
            accounts[16] = infos[1].clone();
            self.verify_current_accounts(executing_program, ids, accounts)?;
        }
        Ok(AllocatedCoordinatorOwnershipInitialization { funded: self })
    }

    pub fn prepared(&self) -> &PreparedOwnershipInitialization {
        &self.prepared
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.prepared
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Coordinator ownership is allocated but zeroed: Engine allocation and paired ownership installation must still succeed atomically"]
pub struct AllocatedCoordinatorOwnershipInitialization {
    funded: FundedOwnershipInitialization,
}

#[derive(Debug, PartialEq)]
#[must_use = "Engine ownership is installed: Coordinator ownership must still be installed in the same atomic instruction"]
pub struct InitializedEngineOwnershipInitialization {
    allocated: AllocatedCoordinatorOwnershipInitialization,
}

impl InitializedEngineOwnershipInitialization {
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.allocated
            .verify_current_accounts(executing_program, ids, accounts)
    }

    #[inline(never)]
    pub fn install_coordinator_checked(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<CompletedOwnershipInitialization, RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let prepared = &mut self.allocated.funded.prepared;
        let encoded = prepared.expected_ownership[0]
            .account
            .data
            .as_mut()
            .ok_or(RuntimeError::AccountRelationship)?;
        sovereign_protocol_abi::encode_account_into(&prepared.coordinator, encoded)
            .map_err(RuntimeError::Abi)?;
        accounts[19]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?
            .copy_from_slice(encoded);
        Ok(CompletedOwnershipInitialization { initialized: self })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Paired ownership initialization must be included in the atomic amended creation flow before it can be routed"]
pub struct CompletedOwnershipInitialization {
    initialized: InitializedEngineOwnershipInitialization,
}

impl CompletedOwnershipInitialization {
    pub fn coordinator(&self) -> &sovereign_protocol_abi::accounts::SovereignOwnershipV1 {
        self.initialized.allocated.funded.prepared.coordinator()
    }

    pub fn engine(&self) -> &sovereign_protocol_abi::accounts::EngineOwnershipV1 {
        self.initialized.allocated.funded.prepared.engine()
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.initialized
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

impl AllocatedCoordinatorOwnershipInitialization {
    pub fn initialize_engine_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InitializedEngineOwnershipInitialization, RuntimeError> {
        self.initialize_engine_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    #[inline(never)]
    fn initialize_engine_with<'info>(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        invoke: impl FnOnce(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<InitializedEngineOwnershipInitialization, RuntimeError> {
        let instruction =
            self.engine_initialization_instruction_checked(executing_program, ids, accounts)?;
        let sovereign: SovereignV2 =
            crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.coordinator)?;
        let sovereign_id = sovereign.sovereign_id.to_le_bytes();
        let bump = [sovereign.bump];
        let seeds: &[&[u8]] = &[b"sovereign", &sovereign_id, &bump];
        let engine_role = accounts
            .iter()
            .position(|account| account.key == &ids.engine)
            .ok_or(RuntimeError::AccountRelationship)?;
        let mut infos = [
            accounts[6].clone(),
            accounts[8].clone(),
            accounts[19].clone(),
            accounts[20].clone(),
            accounts[16].clone(),
            accounts[engine_role].clone(),
        ];
        self.funded.prepared.expected_ownership[1].account.owner = ids.engine;
        self.funded.prepared.expected_ownership[1].account.data = None;
        invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
        for (role, account) in [6, 8, 19, 20, 16, engine_role]
            .into_iter()
            .zip(infos.iter())
        {
            accounts[role] = account.clone();
        }
        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(InitializedEngineOwnershipInitialization { allocated: self })
    }

    pub fn engine_initialization_instruction_checked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<Instruction, RuntimeError> {
        use solana_instruction::AccountMeta;
        use sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction;

        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(Instruction {
            program_id: ids.engine,
            accounts: alloc::vec![
                AccountMeta::new_readonly(*accounts[6].key, true),
                AccountMeta::new_readonly(*accounts[8].key, false),
                AccountMeta::new_readonly(*accounts[19].key, false),
                AccountMeta::new(*accounts[20].key, false),
                AccountMeta::new_readonly(*accounts[16].key, false),
            ],
            data: EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {}
                .encode()
                .map_err(RuntimeError::Abi)?,
        })
    }

    pub fn funded(&self) -> &FundedOwnershipInitialization {
        &self.funded
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.funded
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[inline(never)]
fn emit_fee_policy_creation_event_with(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    event: &sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    emit_creation_event_with(
        executing_program,
        (&accounts[17], &accounts[18]),
        event.encode_cpi().map_err(RuntimeError::Abi)?,
        invoke,
    )
}

fn emit_creation_event_with<'info>(
    executing_program: &Pubkey,
    (authority_account, program_account): (&AccountInfo<'info>, &AccountInfo<'info>),
    data: Vec<u8>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    let authority = sovereign_protocol_abi::pda::CoordinatorPda::EventAuthority
        .derive(&executing_program.to_bytes())
        .map_err(RuntimeError::Pda)?;
    if authority_account.key.to_bytes() != authority.address {
        return Err(RuntimeError::AccountRelationship);
    }
    let instruction = Instruction {
        program_id: *executing_program,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *authority_account.key,
            true,
        )],
        data,
    };
    invoke(
        &instruction,
        &[authority_account.clone(), program_account.clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )
}

pub fn process_fee_policy_creation_event_cpi(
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
    sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1::decode_cpi(data)
        .map_err(RuntimeError::Abi)?;
    Ok(())
}

impl VerifiedFeePolicyEngineCreation {
    pub fn prepared(&self) -> &PreparedFeePolicyEngineCreation {
        &self.prepared
    }
    pub fn returned(
        &self,
    ) -> &sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1 {
        &self.prepared.returned
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.prepared
            .verify_expected_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
struct CreationAccountChanges {
    accounts: Vec<(usize, crate::coordinator_sell::ExpectedAccount)>,
}

impl CreationAccountChanges {
    fn snapshot_engine_targets(
        accounts: &[AccountInfo<'_>],
        roles: [usize; 5],
    ) -> Result<Self, RuntimeError> {
        let mut changes = Vec::with_capacity(8);
        for role in roles {
            let account = &accounts[role];
            changes.push((
                role,
                crate::coordinator_sell::ExpectedAccount {
                    owner: *account.owner,
                    executable: account.executable,
                    lamports: account.try_lamports().map_err(RuntimeError::Program)?,
                    data: Some(
                        account
                            .try_borrow_data()
                            .map_err(RuntimeError::Program)?
                            .to_vec(),
                    ),
                },
            ));
        }
        Ok(Self { accounts: changes })
    }

    fn account(
        &self,
        role: usize,
    ) -> Result<&crate::coordinator_sell::ExpectedAccount, RuntimeError> {
        self.accounts
            .iter()
            .find(|(index, _)| *index == role)
            .map(|(_, account)| account)
            .ok_or(RuntimeError::AccountRelationship)
    }

    fn account_mut(
        &mut self,
        role: usize,
    ) -> Result<&mut crate::coordinator_sell::ExpectedAccount, RuntimeError> {
        self.accounts
            .iter_mut()
            .find(|(index, _)| *index == role)
            .map(|(_, account)| account)
            .ok_or(RuntimeError::AccountRelationship)
    }
}

#[derive(Debug, PartialEq)]
struct CreationAccountSnapshot {
    key: Pubkey,
    is_signer: bool,
    is_writable: bool,
    account: crate::coordinator_sell::ExpectedAccount,
    data_digest: Option<CreationDataDigest>,
}

/// SHA-256 drift expectation for creation account data that is only ever
/// compared, never reused as an encoding buffer or rewritten in place. Hashing
/// the borrowed bytes avoids retaining a heap copy of arbitrary account data,
/// matching the settlement snapshot policy.
#[derive(Debug, PartialEq)]
pub(crate) struct CreationDataDigest {
    length: usize,
    sha256: [u8; 32],
}

impl CreationDataDigest {
    pub(crate) fn from_lock(locked: &crate::account_snapshot::DataReadLock<'_>) -> Self {
        let (length, sha256) = locked.digest();
        Self { length, sha256 }
    }

    pub(crate) fn read(account: &AccountInfo<'_>) -> Result<Self, RuntimeError> {
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        Ok(Self {
            length: data.len(),
            sha256: solana_sha256_hasher::hash(&data).to_bytes(),
        })
    }

    pub(crate) fn matches(&self, data: &[u8]) -> bool {
        self.length == data.len() && self.sha256 == solana_sha256_hasher::hash(data).to_bytes()
    }

    pub(crate) fn matches_locked(
        &self,
        account: &AccountInfo<'_>,
        locked: &crate::account_snapshot::DataReadLock<'_>,
    ) -> Result<bool, RuntimeError> {
        locked.matches(account, self.length, &self.sha256)
    }
}

/// Creation roles whose snapshot bytes are never taken as encoding buffers or
/// mutated into later expectations: the approved-token registry, vetted
/// launcher, launcher verifier, mint, and wallet token source. Their drift
/// checks use [`CreationDataDigest`]; post-change expectations for the source
/// account are carried separately by [`CreationAccountChanges`].
const DIGESTED_CREATION_ROLES: [usize; 5] = [3, 4, 5, 12, 13];

fn snapshot_creation_accounts(
    accounts: &[AccountInfo<'_>],
) -> Result<Vec<CreationAccountSnapshot>, RuntimeError> {
    let mut snapshots = Vec::with_capacity(accounts.len());
    for (role, account) in accounts.iter().enumerate() {
        snapshots.push(if DIGESTED_CREATION_ROLES.contains(&role) {
            snapshot_creation_account_digest(account)?
        } else {
            snapshot_creation_account(account)?
        });
    }
    Ok(snapshots)
}

fn snapshot_creation_account(
    account: &AccountInfo<'_>,
) -> Result<CreationAccountSnapshot, RuntimeError> {
    Ok(CreationAccountSnapshot {
        key: *account.key,
        is_signer: account.is_signer,
        is_writable: account.is_writable,
        account: crate::coordinator_sell::ExpectedAccount {
            owner: *account.owner,
            executable: account.executable,
            lamports: account.try_lamports().map_err(RuntimeError::Program)?,
            data: if account.executable {
                None
            } else {
                Some(
                    account
                        .try_borrow_data()
                        .map_err(RuntimeError::Program)?
                        .to_vec(),
                )
            },
        },
        data_digest: None,
    })
}

fn snapshot_creation_account_digest(
    account: &AccountInfo<'_>,
) -> Result<CreationAccountSnapshot, RuntimeError> {
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    Ok(CreationAccountSnapshot {
        key: *account.key,
        is_signer: account.is_signer,
        is_writable: account.is_writable,
        account: crate::coordinator_sell::ExpectedAccount {
            owner: *account.owner,
            executable: account.executable,
            lamports: account.try_lamports().map_err(RuntimeError::Program)?,
            data: None,
        },
        data_digest: Some(CreationDataDigest::read(account)?),
    })
}

fn verify_creation_page(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    engine_program: &Pubkey,
    expected: &BinArray,
) -> Result<(), RuntimeError> {
    let bytes = account.try_borrow_data().map_err(RuntimeError::Program)?;
    let address = account.key.to_bytes();
    let owner = account.owner.to_bytes();
    let page = sovereign_protocol_abi::decode_bin_array_view(
        sovereign_protocol_abi::AccountView {
            address: &address,
            owner: &owner,
            data: &bytes,
        },
        &expected_address.to_bytes(),
        &engine_program.to_bytes(),
    )
    .map_err(|_| RuntimeError::AccountRelationship)?;
    if page.sovereign != expected.sovereign
        || page.engine_pool != expected.engine_pool
        || page.rent_refund_recipient != expected.rent_refund_recipient
        || page.page_index != expected.page_index
        || page.initialized_bins != expected.initialized_bins
        || page.account_version != expected.account_version
        || page.bump != expected.bump
        || !page.bins_match(&expected.bins)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

fn verify_creation_accounts(
    coordinator_program: &Pubkey,
    engine_program: &Pubkey,
    expected: &[CreationAccountSnapshot],
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<(), RuntimeError> {
    verify_creation_accounts_with_changes(
        coordinator_program,
        engine_program,
        expected,
        executing_program,
        ids,
        accounts,
        &[],
    )
}

fn verify_creation_accounts_with_changes(
    coordinator_program: &Pubkey,
    engine_program: &Pubkey,
    expected: &[CreationAccountSnapshot],
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    changes: &[(usize, crate::coordinator_sell::ExpectedAccount)],
) -> Result<(), RuntimeError> {
    if executing_program != coordinator_program
        || ids.coordinator != *coordinator_program
        || ids.engine != *engine_program
        || accounts.len() != expected.len()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for (role, (account, snapshot)) in accounts.iter().zip(expected).enumerate() {
        let change = changes
            .iter()
            .find(|(index, _)| *index == role)
            .map(|(_, state)| state);
        let state = change.unwrap_or(&snapshot.account);
        if account.key != &snapshot.key
            || account.is_signer != snapshot.is_signer
            || account.is_writable != snapshot.is_writable
            || account.owner != &state.owner
            || account.executable != state.executable
            || account.try_lamports().map_err(RuntimeError::Program)? != state.lamports
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if let Some(bytes) = &state.data {
            if &**account.try_borrow_data().map_err(RuntimeError::Program)? != bytes.as_slice() {
                return Err(RuntimeError::AccountRelationship);
            }
        } else if change.is_none() {
            if let Some(digest) = &snapshot.data_digest {
                if !digest.matches(&account.try_borrow_data().map_err(RuntimeError::Program)?) {
                    return Err(RuntimeError::AccountRelationship);
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
#[must_use = "Verified funding must be followed by atomic allocation, initialization and commit"]
pub struct FundedSovereignCreation {
    plan: CreationFundingPlan,
}

impl FundedSovereignCreation {
    pub fn plan(&self) -> &CreationFundingPlan {
        &self.plan
    }

    pub fn allocate_coordinator_accounts_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
    ) -> Result<AllocatedCoordinatorCreation, RuntimeError> {
        self.allocate_coordinator_accounts_with(
            executing_program,
            ids,
            &mut accounts.to_vec(),
            data,
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
        )
    }

    fn allocate_coordinator_accounts_with<'info>(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<AllocatedCoordinatorCreation, RuntimeError> {
        allocate_coordinator_creation_with(
            &self.plan,
            executing_program,
            ids,
            accounts,
            data,
            None,
            invoke,
        )?;
        Ok(AllocatedCoordinatorCreation { funded: self })
    }
}

fn allocate_coordinator_creation_with<'info>(
    plan: &CreationFundingPlan,
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    expected: Option<Vec<CreationAccountSnapshot>>,
    mut invoke: impl FnMut(
        &Instruction,
        &mut [AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<Vec<CreationAccountSnapshot>, RuntimeError> {
    let prepared = prepare_sovereign_creation(executing_program, ids, accounts, data)?;
    if prepared != plan.creation
        || accounts[0].try_lamports().map_err(RuntimeError::Program)? != plan.creator_balance_after
        || accounts[2].try_lamports().map_err(RuntimeError::Program)? != plan.treasury_balance_after
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for (account, funding) in accounts[6..12].iter().zip(&plan.accounts) {
        if account.try_lamports().map_err(RuntimeError::Program)? != funding.balance_after {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let mut expected = match expected {
        Some(expected) => {
            verify_creation_accounts(
                &ids.coordinator,
                &ids.engine,
                &expected,
                executing_program,
                ids,
                accounts,
            )?;
            expected
        }
        None => snapshot_creation_accounts(accounts)?,
    };
    let sovereign_id = prepared.terms().sovereign_id().to_le_bytes();
    let sovereign_bump = [prepared.addresses().sovereign.bump];
    let name_bump = [prepared.addresses().name.bump];
    let sovereign_seeds: &[&[u8]] = &[b"sovereign", &sovereign_id, &sovereign_bump];
    let name_seeds: &[&[u8]] = &[
        b"sovereign_name",
        prepared.creator().as_ref(),
        &prepared.terms().name().normalized_name_hash,
        &name_bump,
    ];
    for (target, seeds) in [(6, sovereign_seeds), (7, name_seeds)] {
        let funding = &plan.accounts[target - 6];
        for allocate in [true, false] {
            let instruction = if allocate {
                expected[target].account.data = Some(alloc::vec![0; funding.data_len]);
                solana_system_interface::instruction::allocate(
                    &funding.address,
                    funding.data_len as u64,
                )
            } else {
                expected[target].account.owner = ids.coordinator;
                solana_system_interface::instruction::assign(&funding.address, &ids.coordinator)
            };
            let mut infos = [accounts[target].clone(), accounts[16].clone()];
            invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
            accounts[target] = infos[0].clone();
            accounts[16] = infos[1].clone();
            verify_creation_accounts(
                executing_program,
                &ids.engine,
                &expected,
                executing_program,
                ids,
                accounts,
            )?;
        }
    }
    Ok(expected)
}

#[derive(Debug, PartialEq)]
#[must_use = "Coordinator allocation still requires Engine initialization, state commit and events in the same transaction"]
pub struct AllocatedCoordinatorCreation {
    funded: FundedSovereignCreation,
}

impl AllocatedCoordinatorCreation {
    pub fn funded(&self) -> &FundedSovereignCreation {
        &self.funded
    }
}

pub fn fund_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<FundedSovereignCreation, RuntimeError> {
    fund_creation_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

fn fund_creation_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<FundedSovereignCreation, RuntimeError> {
    let plan = prepare_creation_funding_with(executing_program, ids, accounts, data, read_rent)?;
    execute_creation_funding(&plan, accounts, invoke)?;
    Ok(FundedSovereignCreation { plan })
}

pub fn fund_fee_policy_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<FundedFeePolicySovereignCreation, RuntimeError> {
    fund_fee_policy_creation_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

#[inline(never)]
fn fund_fee_policy_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &[AccountInfo<'info>]) -> Result<(), ProgramError>,
) -> Result<FundedFeePolicySovereignCreation, RuntimeError> {
    let plan = prepare_fee_policy_creation_funding_with(
        executing_program,
        ids,
        accounts,
        data,
        read_rent,
    )?;
    execute_creation_funding(&plan.inner, accounts, invoke)?;
    Ok(FundedFeePolicySovereignCreation { plan })
}

#[inline(never)]
fn execute_creation_funding<'info>(
    plan: &CreationFundingPlan,
    accounts: &[AccountInfo<'info>],
    invoke: impl FnMut(&Instruction, &[AccountInfo<'info>]) -> Result<(), ProgramError>,
) -> Result<(), RuntimeError> {
    if accounts.len() != 19 {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut expected: [_; 19] = core::array::from_fn(|_| {
        (
            crate::coordinator_sell::ExpectedAccount {
                data: None,
                lamports: 0,
                owner: Pubkey::default(),
                executable: false,
            },
            None,
        )
    });
    for (role, (account, snapshot)) in accounts.iter().zip(&mut expected).enumerate() {
        if DIGESTED_CREATION_ROLES.contains(&role) {
            if account.executable {
                return Err(RuntimeError::ExecutableDataAccount);
            }
            snapshot.1 = Some(CreationDataDigest::read(account)?);
        }
        snapshot.0 = crate::coordinator_sell::ExpectedAccount {
            data: if account.executable || snapshot.1.is_some() {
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
        };
    }
    execute_creation_funding_with_snapshots(
        plan,
        accounts,
        &mut expected
            .each_mut()
            .map(|(account, digest)| FundingAccountSnapshot {
                account,
                data_digest: digest.as_ref(),
            }),
        invoke,
    )
}

/// Mutable funding-stage drift expectation: lamports/owner/executable are
/// tracked in `account`; data is verified against either the exact retained
/// bytes or the creation data digest for digested roles.
struct FundingAccountSnapshot<'a> {
    account: &'a mut crate::coordinator_sell::ExpectedAccount,
    data_digest: Option<&'a CreationDataDigest>,
}

#[inline(never)]
fn execute_creation_funding_with_snapshots<'info>(
    plan: &CreationFundingPlan,
    accounts: &[AccountInfo<'info>],
    expected: &mut [FundingAccountSnapshot<'_>],
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>]) -> Result<(), ProgramError>,
) -> Result<(), RuntimeError> {
    if accounts.len() != 19 || expected.len() != 19 {
        return Err(RuntimeError::AccountRelationship);
    }
    let mut transfer_instruction = None;
    for (destination, amount) in plan.transfers() {
        if accounts[0].key != accounts[destination].key {
            for (account, snapshot) in accounts.iter().zip(expected.iter_mut()) {
                if account.key == accounts[0].key {
                    snapshot.account.lamports = snapshot
                        .account
                        .lamports
                        .checked_sub(amount)
                        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
                } else if account.key == accounts[destination].key {
                    snapshot.account.lamports =
                        snapshot.account.lamports.checked_add(amount).ok_or(
                            RuntimeError::Coordinator(CoordinatorError::ArithmeticOverflow),
                        )?;
                }
            }
        }
        let instruction = funding_transfer_instruction(
            &mut transfer_instruction,
            accounts[0].key,
            accounts[destination].key,
            amount,
        )?;
        invoke(
            instruction,
            &[
                accounts[0].clone(),
                accounts[destination].clone(),
                accounts[16].clone(),
            ],
        )
        .map_err(RuntimeError::Program)?;
        for (account, snapshot) in accounts.iter().zip(expected.iter()) {
            if account.try_lamports().map_err(RuntimeError::Program)? != snapshot.account.lamports
                || account.owner != &snapshot.account.owner
                || account.executable != snapshot.account.executable
            {
                return Err(RuntimeError::AccountRelationship);
            }
            if let Some(bytes) = &snapshot.account.data {
                if &**account.try_borrow_data().map_err(RuntimeError::Program)? != bytes.as_slice()
                {
                    return Err(RuntimeError::AccountRelationship);
                }
            } else if let Some(digest) = snapshot.data_digest {
                if !digest.matches(&account.try_borrow_data().map_err(RuntimeError::Program)?) {
                    return Err(RuntimeError::AccountRelationship);
                }
            }
        }
    }
    if expected[0].account.lamports != plan.creator_balance_after
        || expected[2].account.lamports != plan.treasury_balance_after
        || expected[6..12]
            .iter()
            .zip(&plan.accounts)
            .any(|(snapshot, funding)| snapshot.account.lamports != funding.balance_after)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(())
}

pub fn prepare_creation_funding(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<CreationFundingPlan, RuntimeError> {
    prepare_creation_funding_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
    )
}

fn prepare_creation_funding_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
) -> Result<CreationFundingPlan, RuntimeError> {
    prepare_creation_funding_for_lengths(
        executing_program,
        ids,
        accounts,
        data,
        read_rent,
        [Sovereign::LEN, EnginePool::LEN],
    )
}

pub fn prepare_fee_policy_creation_funding(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<FeePolicyCreationFundingPlan, RuntimeError> {
    prepare_fee_policy_creation_funding_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
    )
}

#[inline(never)]
fn prepare_fee_policy_creation_funding_with(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
) -> Result<FeePolicyCreationFundingPlan, RuntimeError> {
    let inner = prepare_creation_funding_for_lengths(
        executing_program,
        ids,
        accounts,
        data,
        read_rent,
        [SovereignV2::LEN, EnginePoolV2::LEN],
    )?;
    Ok(FeePolicyCreationFundingPlan {
        inner: alloc::boxed::Box::new(inner),
    })
}

#[inline(never)]
fn prepare_creation_funding_for_lengths(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    [sovereign_len, pool_len]: [usize; 2],
) -> Result<CreationFundingPlan, RuntimeError> {
    let creation = prepare_sovereign_creation(executing_program, ids, accounts, data)?;
    prepare_creation_funding_from_prepared(
        ids,
        accounts,
        creation,
        read_rent,
        [sovereign_len, pool_len],
    )
}

#[inline(never)]
fn prepare_creation_funding_from_prepared(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    creation: PreparedSovereignCreation,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    [sovereign_len, pool_len]: [usize; 2],
) -> Result<CreationFundingPlan, RuntimeError> {
    let rent = read_rent()?;
    let token_program = *accounts[14].key;
    let token_vault_len = creation_token_vault_len(
        &token_program,
        creation.token().mint().transfer_fee_config.is_some(),
    )?;
    let lengths = [
        sovereign_len,
        SovereignName::LEN,
        pool_len,
        BinArray::LEN,
        GorVault::LEN,
        token_vault_len,
    ];
    let owners = [
        ids.coordinator,
        ids.coordinator,
        ids.engine,
        ids.engine,
        ids.engine,
        token_program,
    ];
    let FundingBudget {
        targets,
        creator_balance_before,
        treasury_balance_before,
        creator_balance_after,
        treasury_balance_after,
        total_rent_top_up,
        required_creator_balance,
    } = quote_creation_funding(
        accounts,
        &rent,
        creation.token().protocol().creation_fee_lamports,
        lengths
            .into_iter()
            .zip(owners)
            .enumerate()
            .map(|(index, (length, owner))| (index + 6, owner, length)),
    )?;
    Ok(CreationFundingPlan {
        creation,
        accounts: targets,
        creator_balance_before,
        treasury_balance_before,
        creator_balance_after,
        treasury_balance_after,
        total_rent_top_up,
        required_creator_balance,
    })
}

fn creation_token_vault_len(
    token_program: &Pubkey,
    has_transfer_fee: bool,
) -> Result<usize, RuntimeError> {
    if *token_program == LEGACY_TOKEN_PROGRAM {
        return Ok(Account::LEN);
    }
    let mut extensions = alloc::vec![ExtensionType::ImmutableOwner];
    if has_transfer_fee {
        extensions.push(ExtensionType::TransferFeeAmount);
    }
    ExtensionType::try_calculate_account_len::<Account>(&extensions).map_err(RuntimeError::Program)
}

#[derive(Debug, Clone, PartialEq)]
struct FundingBudget {
    targets: Vec<CreationAccountFunding>,
    creator_balance_before: u64,
    treasury_balance_before: u64,
    creator_balance_after: u64,
    treasury_balance_after: u64,
    total_rent_top_up: u64,
    required_creator_balance: u64,
}

fn quote_creation_funding(
    accounts: &[AccountInfo<'_>],
    rent: &Rent,
    fee: u64,
    target_layouts: impl ExactSizeIterator<Item = (usize, Pubkey, usize)>,
) -> Result<FundingBudget, RuntimeError> {
    let mut targets = Vec::with_capacity(target_layouts.len());
    let mut total_rent_top_up = 0_u64;
    for (role, owner, data_len) in target_layouts {
        let account = &accounts[role];
        let balance_before = account.try_lamports().map_err(RuntimeError::Program)?;
        let rent_minimum = rent.minimum_balance(data_len).max(1);
        let top_up = rent_minimum.saturating_sub(balance_before);
        total_rent_top_up =
            total_rent_top_up
                .checked_add(top_up)
                .ok_or(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow,
                ))?;
        targets.push(CreationAccountFunding {
            address: *account.key,
            owner,
            data_len,
            balance_before,
            rent_minimum,
            top_up,
            balance_after: balance_before.max(rent_minimum),
        });
    }
    let creator_balance_before = accounts[0].try_lamports().map_err(RuntimeError::Program)?;
    let treasury_balance_before = accounts[2].try_lamports().map_err(RuntimeError::Program)?;
    let self_treasury = accounts[0].key == accounts[2].key;
    let net_fee_debit = if self_treasury { 0 } else { fee };
    let total_debit =
        total_rent_top_up
            .checked_add(net_fee_debit)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow,
            ))?;
    let required_creator_balance = if self_treasury {
        total_debit.max(fee)
    } else {
        total_debit
    };
    if creator_balance_before < required_creator_balance {
        return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
    }
    let creator_balance_after = creator_balance_before
        .checked_sub(total_debit)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let treasury_balance_after = if self_treasury {
        creator_balance_after
    } else {
        treasury_balance_before
            .checked_add(fee)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow,
            ))?
    };
    Ok(FundingBudget {
        targets,
        creator_balance_before,
        treasury_balance_before,
        creator_balance_after,
        treasury_balance_after,
        total_rent_top_up,
        required_creator_balance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_protocol_abi::{
        accounts::ProtocolState, encode_account, pda::TOKEN_2022_PROGRAM,
    };

    fn with_accounts(
        program: Pubkey,
        withheld: Option<u64>,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        crate::creation::tests::with_source_accounts(program, withheld, |accounts, ids, data| {
            let balance = accounts[0].lamports();
            let protocol_bytes = accounts[1].try_borrow_data().unwrap().to_vec();
            let mut protocol: ProtocolState =
                crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator)
                    .unwrap();
            protocol.creation_fee_lamports = 50_000_000;
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&protocol).unwrap());
            **accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
            let before = snapshot(accounts);
            test(accounts, ids, data);
            assert_eq!(snapshot(accounts), before);
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&protocol_bytes);
            **accounts[0].try_borrow_mut_lamports().unwrap() = balance;
        });
    }

    fn snapshot(accounts: &[AccountInfo<'_>]) -> Vec<(u64, Vec<u8>)> {
        accounts
            .iter()
            .map(|account| {
                (
                    account.lamports(),
                    account.try_borrow_data().unwrap().to_vec(),
                )
            })
            .collect()
    }

    fn plan(
        accounts: &[AccountInfo<'_>],
        ids: &ProgramIds,
        data: &[u8],
        rent: Rent,
    ) -> Result<CreationFundingPlan, RuntimeError> {
        prepare_creation_funding_with(&ids.coordinator, ids, accounts, data, || Ok(rent))
    }

    #[test]
    fn creation_snapshots_reserve_exact_account_capacity() {
        for (program, withheld) in [(LEGACY_TOKEN_PROGRAM, None), (TOKEN_2022_PROGRAM, Some(0))] {
            with_accounts(program, withheld, |accounts, ids, _data| {
                let expected = snapshot_creation_accounts(accounts).unwrap();
                assert_eq!(expected.capacity(), accounts.len());
                verify_creation_accounts(
                    &ids.coordinator,
                    &ids.engine,
                    &expected,
                    &ids.coordinator,
                    ids,
                    accounts,
                )
                .unwrap();
            });
        }
    }

    #[test]
    fn creation_snapshots_digest_protected_roles_without_retaining_bytes() {
        for (program, withheld) in [(LEGACY_TOKEN_PROGRAM, None), (TOKEN_2022_PROGRAM, Some(0))] {
            with_accounts(program, withheld, |accounts, _ids, _data| {
                let expected = snapshot_creation_accounts(accounts).unwrap();
                assert_eq!(expected.len(), accounts.len());
                for (role, (snapshot, account)) in expected.iter().zip(accounts.iter()).enumerate()
                {
                    if DIGESTED_CREATION_ROLES.contains(&role) {
                        let data = account.try_borrow_data().unwrap();
                        assert!(!data.is_empty(), "digested role {role} fixture data");
                        assert!(snapshot.account.data.is_none(), "digested role {role}");
                        assert_eq!(
                            snapshot.data_digest,
                            Some(CreationDataDigest {
                                length: data.len(),
                                sha256: solana_sha256_hasher::hash(&data).to_bytes(),
                            }),
                            "digested role {role}",
                        );
                    } else {
                        assert!(snapshot.data_digest.is_none(), "exact role {role}");
                        assert_eq!(
                            snapshot.account.data.is_some(),
                            !account.executable,
                            "exact role {role}",
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn creation_verification_detects_digested_data_drift_at_both_boundaries() {
        for (program, withheld) in [(LEGACY_TOKEN_PROGRAM, None), (TOKEN_2022_PROGRAM, Some(0))] {
            with_accounts(program, withheld, |accounts, ids, _data| {
                let expected = snapshot_creation_accounts(accounts).unwrap();
                let verify = |accounts: &[AccountInfo<'_>]| {
                    verify_creation_accounts(
                        &ids.coordinator,
                        &ids.engine,
                        &expected,
                        &ids.coordinator,
                        ids,
                        accounts,
                    )
                };
                verify(accounts).unwrap();
                for role in DIGESTED_CREATION_ROLES {
                    let length = accounts[role].data_len();
                    for index in [0, length - 1] {
                        accounts[role].try_borrow_mut_data().unwrap()[index] ^= 1;
                        assert_eq!(
                            verify(accounts),
                            Err(RuntimeError::AccountRelationship),
                            "role {role}, byte {index}",
                        );
                        accounts[role].try_borrow_mut_data().unwrap()[index] ^= 1;
                    }
                }
                verify(accounts).unwrap();
            });
        }
    }

    #[test]
    fn creation_data_digest_rejects_length_and_content_changes() {
        let bytes = [7_u8; 64];
        let digest = CreationDataDigest {
            length: bytes.len(),
            sha256: solana_sha256_hasher::hash(&bytes).to_bytes(),
        };
        assert!(digest.matches(&bytes));
        assert!(!digest.matches(&bytes[..63]));
        assert!(!digest.matches(&[7; 65]));
        let mut changed = bytes;
        changed[31] ^= 1;
        assert!(!digest.matches(&changed));
        assert!(!digest.matches(&[]));
        let empty = CreationDataDigest {
            length: 0,
            sha256: solana_sha256_hasher::hash(&[]).to_bytes(),
        };
        assert!(empty.matches(&[]));
        assert!(!empty.matches(&bytes));
    }

    #[test]
    fn creation_digest_snapshots_reject_executable_accounts() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, _ids, _data| {
            for (role, account) in accounts.iter().enumerate() {
                if account.executable {
                    assert_eq!(
                        snapshot_creation_account_digest(account),
                        Err(RuntimeError::ExecutableDataAccount),
                        "role {role}",
                    );
                }
            }
            assert!(accounts.iter().any(|account| account.executable));
        });
    }

    #[test]
    fn fee_policy_creation_funding_uses_revised_sizes_and_preserves_frozen_plans() {
        for (program, withheld, token_length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
            (TOKEN_2022_PROGRAM, Some(999), 182),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let before = snapshot(accounts);
                let rent = Rent::default();
                let frozen = plan(accounts, ids, data, rent.clone()).unwrap();
                let mut rent_reads = 0;
                let revised = prepare_fee_policy_creation_funding_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || {
                        rent_reads += 1;
                        Ok(rent.clone())
                    },
                )
                .unwrap();
                assert_eq!(rent_reads, 1);
                assert_eq!(revised.creation(), frozen.creation());
                let lengths = [910, 138, 490, 3184, 123, token_length];
                let owners = [
                    ids.coordinator,
                    ids.coordinator,
                    ids.engine,
                    ids.engine,
                    ids.engine,
                    program,
                ];
                let mut total = 0;
                for (index, funding) in revised.accounts().iter().enumerate() {
                    assert_eq!(funding.address, *accounts[index + 6].key);
                    assert_eq!(funding.owner, owners[index]);
                    assert_eq!(funding.data_len, lengths[index]);
                    assert_eq!(funding.balance_before, 333);
                    assert_eq!(funding.rent_minimum, rent.minimum_balance(lengths[index]));
                    assert_eq!(funding.top_up, funding.rent_minimum - 333);
                    assert_eq!(funding.balance_after, funding.rent_minimum);
                    total += funding.top_up;
                    if !matches!(index, 0 | 2) {
                        assert_eq!(funding, &frozen.accounts()[index]);
                    }
                }
                assert_eq!(frozen.accounts()[0].data_len, 812);
                assert_eq!(frozen.accounts()[2].data_len, 392);
                let extra_rent = rent.minimum_balance(910) - rent.minimum_balance(812)
                    + rent.minimum_balance(490)
                    - rent.minimum_balance(392);
                assert_eq!(
                    revised.total_rent_top_up(),
                    frozen.total_rent_top_up() + extra_rent
                );
                assert_eq!(revised.total_rent_top_up(), total);
                assert_eq!(revised.required_creator_balance(), total + 50_000_000);
                assert_eq!(revised.creator_balance_before(), 1_000_000_000);
                assert_eq!(
                    revised.creator_balance_after(),
                    1_000_000_000 - total - 50_000_000
                );
                assert_eq!(revised.treasury_balance_before(), accounts[2].lamports());
                assert_eq!(
                    revised.treasury_balance_after(),
                    accounts[2].lamports() + 50_000_000
                );
                let instructions = revised.transfer_instructions();
                assert_eq!(instructions.len(), 7);
                assert_eq!(
                    instructions[0],
                    solana_system_interface::instruction::transfer(
                        accounts[0].key,
                        accounts[2].key,
                        50_000_000
                    )
                );
                for (funding, instruction) in revised.accounts().iter().zip(&instructions[1..]) {
                    assert_eq!(
                        instruction,
                        &solana_system_interface::instruction::transfer(
                            accounts[0].key,
                            &funding.address,
                            funding.top_up
                        )
                    );
                }
                assert_eq!(snapshot(accounts), before);
            });
        }
    }

    fn fee_policy_plan(
        accounts: &[AccountInfo<'_>],
        ids: &ProgramIds,
        data: &[u8],
        rent: Rent,
    ) -> Result<FeePolicyCreationFundingPlan, RuntimeError> {
        prepare_fee_policy_creation_funding_with(&ids.coordinator, ids, accounts, data, || Ok(rent))
    }

    #[test]
    fn fee_policy_creation_funding_preserves_donations_and_minimum_lamports() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let baseline = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
            for case in 0..5 {
                for (index, funding) in baseline.accounts().iter().enumerate() {
                    **accounts[index + 6].try_borrow_mut_lamports().unwrap() = match case {
                        0 => 0,
                        1 => funding.rent_minimum - 1,
                        2 => funding.rent_minimum,
                        3 => funding.rent_minimum + 123,
                        _ => u64::MAX,
                    };
                }
                let before = snapshot(accounts);
                let revised = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                let mut total = 0;
                for (index, funding) in revised.accounts().iter().enumerate() {
                    let balance = accounts[index + 6].lamports();
                    assert_eq!(funding.balance_before, balance);
                    assert_eq!(funding.top_up, funding.rent_minimum.saturating_sub(balance));
                    assert_eq!(funding.balance_after, balance.max(funding.rent_minimum));
                    total += funding.top_up;
                }
                assert_eq!(revised.total_rent_top_up(), total);
                assert_eq!(
                    revised.transfer_instructions().len(),
                    if case < 2 { 7 } else { 1 }
                );
                assert_eq!(snapshot(accounts), before);
            }
            for account in &accounts[6..12] {
                **account.try_borrow_mut_lamports().unwrap() = 0;
            }
            let free = fee_policy_plan(accounts, ids, data, Rent::free()).unwrap();
            assert_eq!(free.total_rent_top_up(), 6);
            for funding in free.accounts() {
                assert_eq!(
                    (funding.rent_minimum, funding.top_up, funding.balance_after),
                    (1, 1, 1)
                );
            }
            for account in &accounts[6..12] {
                **account.try_borrow_mut_lamports().unwrap() = 333;
            }
            let saved = accounts[1].try_borrow_data().unwrap().to_vec();
            update_protocol(accounts, ids, |protocol| protocol.creation_fee_lamports = 0);
            let zero = fee_policy_plan(accounts, ids, data, Rent::free()).unwrap();
            assert_eq!(zero.required_creator_balance(), 0);
            assert_eq!(zero.creator_balance_after(), zero.creator_balance_before());
            assert_eq!(
                zero.treasury_balance_after(),
                zero.treasury_balance_before()
            );
            assert!(zero.transfer_instructions().is_empty());
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&saved);
        });
    }

    #[test]
    fn fee_policy_creation_funding_requires_revised_affordability_and_checked_sums() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let frozen_required = plan(accounts, ids, data, Rent::default())
                .unwrap()
                .required_creator_balance();
            let required = fee_policy_plan(accounts, ids, data, Rent::default())
                .unwrap()
                .required_creator_balance();
            assert!(required > frozen_required);
            for balance in [frozen_required, required - 1] {
                **accounts[0].try_borrow_mut_lamports().unwrap() = balance;
                assert!(plan(accounts, ids, data, Rent::default()).is_ok());
                let before = snapshot(accounts);
                assert_eq!(
                    fee_policy_plan(accounts, ids, data, Rent::default()),
                    Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                );
                assert_eq!(snapshot(accounts), before);
            }
            **accounts[0].try_borrow_mut_lamports().unwrap() = required;
            assert_eq!(
                fee_policy_plan(accounts, ids, data, Rent::default())
                    .unwrap()
                    .creator_balance_after(),
                0
            );
            **accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
            let treasury_balance = accounts[2].lamports();
            **accounts[2].try_borrow_mut_lamports().unwrap() = u64::MAX;
            assert_eq!(
                fee_policy_plan(accounts, ids, data, Rent::default()),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
            **accounts[2].try_borrow_mut_lamports().unwrap() = treasury_balance;
            let saved = accounts[1].try_borrow_data().unwrap().to_vec();
            update_protocol(accounts, ids, |protocol| {
                protocol.creation_fee_lamports = u64::MAX
            });
            assert_eq!(
                fee_policy_plan(accounts, ids, data, Rent::default()),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&saved);
            let excessive_rent = Rent {
                lamports_per_byte_year: 1,
                exemption_threshold: f64::MAX,
                burn_percent: 0,
            };
            assert_eq!(
                fee_policy_plan(accounts, ids, data, excessive_rent),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
        });
    }

    #[test]
    fn fee_policy_creation_funding_self_treasury_preserves_fee_headroom() {
        for fee in [10, 50_000_000, u64::MAX] {
            with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
                let treasury = accounts[2].clone();
                let saved = accounts[1].try_borrow_data().unwrap().to_vec();
                let creator = accounts[0].key.to_bytes();
                update_protocol(accounts, ids, |protocol| {
                    protocol.treasury = creator;
                    protocol.creation_fee_lamports = fee;
                });
                accounts[2] = accounts[0].clone();
                **accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
                let revised = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                let rent = revised.total_rent_top_up();
                assert_eq!(revised.required_creator_balance(), rent.max(fee));
                assert_eq!(revised.creator_balance_before(), u64::MAX);
                assert_eq!(revised.treasury_balance_before(), u64::MAX);
                assert_eq!(revised.creator_balance_after(), u64::MAX - rent);
                assert_eq!(
                    revised.treasury_balance_after(),
                    revised.creator_balance_after()
                );
                assert_eq!(
                    revised.transfer_instructions()[0],
                    solana_system_interface::instruction::transfer(
                        accounts[0].key,
                        accounts[0].key,
                        fee
                    )
                );
                **accounts[0].try_borrow_mut_lamports().unwrap() =
                    revised.required_creator_balance();
                assert_eq!(
                    fee_policy_plan(accounts, ids, data, Rent::default())
                        .unwrap()
                        .creator_balance_after(),
                    revised.required_creator_balance() - rent
                );
                **accounts[0].try_borrow_mut_lamports().unwrap() -= 1;
                assert_eq!(
                    fee_policy_plan(accounts, ids, data, Rent::default()),
                    Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                );
                accounts[2] = treasury;
                **accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&saved);
            });
        }
    }

    #[test]
    fn fee_policy_creation_funding_authenticates_before_rent_and_propagates_errors() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            assert!(prepare_fee_policy_creation_funding_with(
                &ids.engine,
                ids,
                accounts,
                data,
                || panic!("wrong context must precede Rent")
            )
            .is_err());
            for length in 0..data.len() {
                assert!(prepare_fee_policy_creation_funding_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    &data[..length],
                    || panic!("invalid data must precede Rent")
                )
                .is_err());
            }
            let mut trailing = data.to_vec();
            trailing.push(0);
            assert!(prepare_fee_policy_creation_funding_with(
                &ids.coordinator,
                ids,
                accounts,
                &trailing,
                || panic!("trailing data must precede Rent")
            )
            .is_err());
            accounts[0].is_signer = false;
            assert!(prepare_fee_policy_creation_funding_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || panic!("unsigned creator must precede Rent")
            )
            .is_err());
            accounts[0].is_signer = true;
            for index in 6..12 {
                accounts[index].is_writable = false;
                assert!(prepare_fee_policy_creation_funding_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || panic!("readonly target must precede Rent")
                )
                .is_err());
                accounts[index].is_writable = true;
            }
            for index in [0, 2, 6, 7, 8, 9, 10, 11] {
                let account = accounts[index].clone();
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    fee_policy_plan(accounts, ids, data, Rent::default()),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
            }
            assert_eq!(
                prepare_fee_policy_creation_funding_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Err(RuntimeError::Program(ProgramError::Custom(5432)))
                ),
                Err(RuntimeError::Program(ProgramError::Custom(5432)))
            );
            assert_eq!(
                prepare_fee_policy_creation_funding(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
        });
    }

    #[test]
    fn creation_funding_uses_exact_rent_lengths_and_orders_fee_before_topups() {
        for (program, withheld, token_length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(999), 182),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let rent = Rent::default();
                let planned = plan(accounts, ids, data, rent.clone()).unwrap();
                let lengths = [812, 138, 392, 3184, 123, token_length];
                let owners = [
                    ids.coordinator,
                    ids.coordinator,
                    ids.engine,
                    ids.engine,
                    ids.engine,
                    program,
                ];
                let mut total = 0;
                for (index, funding) in planned.accounts().iter().enumerate() {
                    assert_eq!(funding.address, *accounts[index + 6].key);
                    assert_eq!(funding.owner, owners[index]);
                    assert_eq!(funding.data_len, lengths[index]);
                    assert_eq!(funding.balance_before, 333);
                    assert_eq!(funding.rent_minimum, rent.minimum_balance(lengths[index]));
                    assert_eq!(funding.top_up, funding.rent_minimum - 333);
                    assert_eq!(funding.balance_after, funding.rent_minimum);
                    total += funding.top_up;
                }
                assert_eq!(planned.creation().terms().sovereign_id(), 0);
                assert_eq!(planned.total_rent_top_up(), total);
                assert_eq!(planned.required_creator_balance(), total + 50_000_000);
                assert_eq!(planned.creator_balance_before(), 1_000_000_000);
                assert_eq!(
                    planned.creator_balance_after(),
                    1_000_000_000 - total - 50_000_000
                );
                assert_eq!(
                    planned.treasury_balance_after(),
                    planned.treasury_balance_before() + 50_000_000
                );
                let instructions = planned.transfer_instructions();
                assert_eq!(instructions.len(), 7);
                assert_eq!(
                    instructions[0],
                    solana_system_interface::instruction::transfer(
                        accounts[0].key,
                        accounts[2].key,
                        50_000_000
                    )
                );
                for (funding, instruction) in planned.accounts().iter().zip(&instructions[1..]) {
                    assert_eq!(
                        instruction,
                        &solana_system_interface::instruction::transfer(
                            accounts[0].key,
                            &funding.address,
                            funding.top_up
                        )
                    );
                    assert_eq!(
                        instruction
                            .accounts
                            .iter()
                            .filter(|meta| meta.is_signer)
                            .count(),
                        1
                    );
                }
            });
        }
    }

    #[test]
    fn creation_funding_preserves_donations_and_skips_unneeded_transfers() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            let rent = Rent::default();
            let baseline = plan(accounts, ids, data, rent.clone()).unwrap();
            for case in 0..5 {
                for (index, funding) in baseline.accounts().iter().enumerate() {
                    let balance = match case {
                        0 => 0,
                        1 => funding.rent_minimum / 2,
                        2 => funding.rent_minimum,
                        3 => funding.rent_minimum + 17,
                        _ => u64::MAX,
                    };
                    **accounts[index + 6].try_borrow_mut_lamports().unwrap() = balance;
                }
                let planned = plan(accounts, ids, data, rent.clone()).unwrap();
                let mut total = 0;
                for (index, funding) in planned.accounts().iter().enumerate() {
                    let balance = accounts[index + 6].lamports();
                    assert_eq!(funding.balance_before, balance);
                    assert_eq!(funding.balance_after, balance.max(funding.rent_minimum));
                    assert_eq!(funding.top_up, funding.rent_minimum.saturating_sub(balance));
                    total += funding.top_up;
                }
                assert_eq!(planned.total_rent_top_up(), total);
                assert_eq!(
                    planned.transfer_instructions().len(),
                    if case < 2 { 7 } else { 1 }
                );
            }
            for account in &accounts[6..12] {
                **account.try_borrow_mut_lamports().unwrap() = 0;
            }
            let free = plan(accounts, ids, data, Rent::free()).unwrap();
            assert_eq!(free.total_rent_top_up(), 6);
            for funding in free.accounts() {
                assert_eq!(
                    (funding.rent_minimum, funding.top_up, funding.balance_after),
                    (1, 1, 1)
                );
            }
            for account in &accounts[6..12] {
                **account.try_borrow_mut_lamports().unwrap() = 333;
            }
            let before = accounts[1].try_borrow_data().unwrap().to_vec();
            update_protocol(accounts, ids, |protocol| protocol.creation_fee_lamports = 0);
            let zero = plan(accounts, ids, data, Rent::free()).unwrap();
            assert_eq!(zero.required_creator_balance(), 0);
            assert!(zero.transfer_instructions().is_empty());
            assert_eq!(zero.creator_balance_after(), zero.creator_balance_before());
            assert_eq!(
                zero.treasury_balance_after(),
                zero.treasury_balance_before()
            );
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before);
        });
    }

    #[test]
    fn creation_funding_requires_exact_affordability_and_checks_all_sums() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            let required = plan(accounts, ids, data, Rent::default())
                .unwrap()
                .required_creator_balance();
            **accounts[0].try_borrow_mut_lamports().unwrap() = required - 1;
            assert_eq!(
                plan(accounts, ids, data, Rent::default()),
                Err(RuntimeError::Program(ProgramError::InsufficientFunds))
            );
            **accounts[0].try_borrow_mut_lamports().unwrap() = required;
            assert_eq!(
                plan(accounts, ids, data, Rent::default())
                    .unwrap()
                    .creator_balance_after(),
                0
            );
            **accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
            let before = accounts[1].try_borrow_data().unwrap().to_vec();
            let treasury = accounts[2].lamports();
            **accounts[2].try_borrow_mut_lamports().unwrap() = u64::MAX;
            assert_eq!(
                plan(accounts, ids, data, Rent::default()),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
            **accounts[2].try_borrow_mut_lamports().unwrap() = treasury;
            update_protocol(accounts, ids, |protocol| {
                protocol.creation_fee_lamports = u64::MAX
            });
            assert_eq!(
                plan(accounts, ids, data, Rent::default()),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before);
            let excessive_rent = Rent {
                lamports_per_byte_year: 1,
                exemption_threshold: f64::MAX,
                burn_percent: 0,
            };
            assert_eq!(
                plan(accounts, ids, data, excessive_rent),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::ArithmeticOverflow
                ))
            );
        });
    }

    #[test]
    fn creation_funding_self_treasury_requires_fee_headroom_without_double_debit() {
        for fee in [10, 50_000_000, u64::MAX] {
            with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
                let original_treasury = accounts[2].clone();
                let before = accounts[1].try_borrow_data().unwrap().to_vec();
                let creator = accounts[0].key.to_bytes();
                update_protocol(accounts, ids, |protocol| {
                    protocol.treasury = creator;
                    protocol.creation_fee_lamports = fee;
                });
                accounts[2] = accounts[0].clone();
                **accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
                let planned = plan(accounts, ids, data, Rent::default()).unwrap();
                let rent = planned.total_rent_top_up();
                assert_eq!(planned.required_creator_balance(), rent.max(fee));
                assert_eq!(planned.creator_balance_after(), u64::MAX - rent);
                assert_eq!(planned.treasury_balance_before(), u64::MAX);
                assert_eq!(
                    planned.treasury_balance_after(),
                    planned.creator_balance_after()
                );
                assert_eq!(
                    planned.transfer_instructions()[0],
                    solana_system_interface::instruction::transfer(
                        accounts[0].key,
                        accounts[0].key,
                        fee
                    )
                );
                **accounts[0].try_borrow_mut_lamports().unwrap() =
                    planned.required_creator_balance();
                let exact = plan(accounts, ids, data, Rent::default()).unwrap();
                assert_eq!(
                    exact.creator_balance_after(),
                    exact.required_creator_balance() - rent
                );
                **accounts[0].try_borrow_mut_lamports().unwrap() -= 1;
                assert_eq!(
                    plan(accounts, ids, data, Rent::default()),
                    Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                );
                accounts[2] = original_treasury;
                **accounts[0].try_borrow_mut_lamports().unwrap() = 1_000_000_000;
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&before);
            });
        }
    }

    #[test]
    fn creation_funding_authenticates_before_rent_and_propagates_runtime_errors() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            accounts[0].is_signer = false;
            assert!(prepare_creation_funding_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || panic!("invalid preflight must precede Rent")
            )
            .is_err());
            accounts[0].is_signer = true;
            assert_eq!(
                prepare_creation_funding(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            for index in [0, 2, 6, 7, 8, 9, 10, 11] {
                let account = accounts[index].clone();
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    plan(accounts, ids, data, Rent::default()),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
            }
            assert_eq!(
                prepare_creation_funding_with(&ids.coordinator, ids, accounts, data, || Err(
                    RuntimeError::Program(ProgramError::Custom(5432))
                )),
                Err(RuntimeError::Program(ProgramError::Custom(5432)))
            );
        });
    }

    #[test]
    fn fee_policy_creation_funding_execution_uses_revised_plan_and_exact_transfers() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(10)),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let before = snapshot(accounts);
                let expected = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                let instructions = expected.transfer_instructions();
                let mut rent_reads = 0;
                let mut calls = 0;
                let mut instruction_storage = None;
                let funded = fund_fee_policy_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || {
                        rent_reads += 1;
                        Ok(Rent::default())
                    },
                    |instruction, infos| {
                        let storage = (
                            instruction.accounts.as_ptr(),
                            instruction.accounts.capacity(),
                            instruction.data.as_ptr(),
                            instruction.data.capacity(),
                        );
                        assert_eq!(*instruction_storage.get_or_insert(storage), storage);
                        assert_eq!(instruction, &instructions[calls]);
                        assert_eq!(infos.len(), 3);
                        assert_eq!(infos[0].key, accounts[0].key);
                        assert_eq!(infos[1].key, &instruction.accounts[1].pubkey);
                        assert_eq!(infos[2].key, accounts[16].key);
                        assert!(infos[0].is_signer && infos[0].is_writable);
                        assert!(infos[1].is_writable);
                        assert!(infos[2].executable);
                        calls += 1;
                        simulate_transfer(instruction, infos)
                    },
                )
                .unwrap();
                assert_eq!(rent_reads, 1);
                assert_eq!(calls, 7);
                assert_eq!(funded.plan(), &expected);
                assert_eq!(funded.plan().accounts()[0].data_len, 910);
                assert_eq!(funded.plan().accounts()[2].data_len, 490);
                assert_eq!(accounts[0].lamports(), expected.creator_balance_after());
                assert_eq!(accounts[2].lamports(), expected.treasury_balance_after());
                for (account, funding) in accounts[6..12].iter().zip(expected.accounts()) {
                    assert_eq!(account.lamports(), funding.balance_after);
                    assert_eq!(account.owner, &solana_sdk_ids::system_program::ID);
                    assert!(account.data_is_empty());
                }
                for (account, (_, bytes)) in accounts.iter().zip(&before) {
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes.as_slice());
                    drop(account.try_borrow_mut_lamports().unwrap());
                    drop(account.try_borrow_mut_data().unwrap());
                }
                restore_snapshot(accounts, &before);
            });
        }
    }

    #[test]
    fn fee_policy_creation_funding_execution_stops_at_each_cpi_failure() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let before = snapshot(accounts);
            for failure in 0..7 {
                for mutate_before_error in [false, true] {
                    let mut calls = 0;
                    let result = fund_fee_policy_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |instruction, infos| {
                            let current = calls;
                            calls += 1;
                            if current != failure || mutate_before_error {
                                simulate_transfer(instruction, infos)?;
                            }
                            if current == failure {
                                return Err(ProgramError::Custom(5432));
                            }
                            Ok(())
                        },
                    );
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(5432)))
                    );
                    assert_eq!(calls, failure + 1);
                    if failure > 0 || mutate_before_error {
                        assert!(accounts[0].lamports() < before[0].0);
                    } else {
                        assert_eq!(snapshot(accounts), before);
                    }
                    restore_snapshot(accounts, &before);
                }
            }
        });
    }

    #[test]
    fn fee_policy_creation_funding_execution_rejects_bad_effects_and_all_role_drift() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let before = snapshot(accounts);
            for failure in 0..7 {
                for mode in 0..3 {
                    let mut calls = 0;
                    let result = fund_fee_policy_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |instruction, infos| {
                            let current = calls;
                            calls += 1;
                            if current == failure && mode == 0 {
                                return Ok(());
                            }
                            simulate_transfer(instruction, infos)?;
                            if current == failure {
                                if mode == 1 {
                                    **infos[0].try_borrow_mut_lamports()? += 1;
                                    **infos[1].try_borrow_mut_lamports()? -= 1;
                                } else {
                                    **infos[0].try_borrow_mut_lamports()? -= 1;
                                    **infos[1].try_borrow_mut_lamports()? += 1;
                                }
                            }
                            Ok(())
                        },
                    );
                    assert_eq!(
                        result,
                        Err(RuntimeError::AccountRelationship),
                        "transfer {failure}, mode {mode}"
                    );
                    assert_eq!(calls, failure + 1);
                    restore_snapshot(accounts, &before);
                }
                for (index, account) in accounts.iter().enumerate() {
                    for change_data in [false, true] {
                        if change_data && (account.executable || account.data_is_empty()) {
                            continue;
                        }
                        let mut calls = 0;
                        let result = fund_fee_policy_creation_with(
                            &ids.coordinator,
                            ids,
                            accounts,
                            data,
                            || Ok(Rent::default()),
                            |instruction, infos| {
                                let current = calls;
                                calls += 1;
                                simulate_transfer(instruction, infos)?;
                                if current == failure {
                                    if change_data {
                                        account.try_borrow_mut_data()?[0] ^= 1;
                                    } else {
                                        **account.try_borrow_mut_lamports()? ^= 1;
                                    }
                                }
                                Ok(())
                            },
                        );
                        assert_eq!(
                            result,
                            Err(RuntimeError::AccountRelationship),
                            "transfer {failure}, role {index}, data {change_data}"
                        );
                        assert_eq!(calls, failure + 1);
                        restore_snapshot(accounts, &before);
                    }
                }
            }
        });
    }

    #[test]
    fn borrowed_funding_snapshots_preserve_storage_and_reject_role_drift() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let before = snapshot(accounts);
            let plan = prepare_fee_policy_creation_funding_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok(Rent::default()),
            )
            .unwrap();
            for role in core::iter::once(None).chain((0..accounts.len()).map(Some)) {
                for change_data in [false, true] {
                    if role.is_some_and(|index| {
                        change_data
                            && (accounts[index].executable || accounts[index].data_is_empty())
                    }) {
                        continue;
                    }
                    let mut expected = snapshot_creation_accounts(accounts).unwrap();
                    let storage: Vec<_> = expected
                        .iter()
                        .map(|snapshot| {
                            snapshot
                                .account
                                .data
                                .as_ref()
                                .map(|bytes| (bytes.as_ptr(), bytes.len(), bytes.capacity()))
                        })
                        .collect();
                    let snapshots: &mut [CreationAccountSnapshot; 19] =
                        expected.as_mut_slice().try_into().unwrap();
                    let mut calls = 0;
                    let result = execute_creation_funding_with_snapshots(
                        &plan.inner,
                        accounts,
                        &mut snapshots.each_mut().map(|snapshot| FundingAccountSnapshot {
                            account: &mut snapshot.account,
                            data_digest: snapshot.data_digest.as_ref(),
                        }),
                        |instruction, infos| {
                            calls += 1;
                            simulate_transfer(instruction, infos)?;
                            if let Some(index) = role {
                                if change_data {
                                    let mut bytes = accounts[index].try_borrow_mut_data()?;
                                    *bytes.last_mut().unwrap() ^= 1;
                                } else {
                                    **accounts[index].try_borrow_mut_lamports()? ^= 1;
                                }
                            }
                            Ok(())
                        },
                    );
                    assert_eq!(
                        result,
                        if role.is_some() {
                            Err(RuntimeError::AccountRelationship)
                        } else {
                            Ok(())
                        },
                        "role {role:?}, data {change_data}",
                    );
                    assert_eq!(calls, if role.is_some() { 1 } else { 7 });
                    for (snapshot, original) in expected.iter().zip(&storage) {
                        assert_eq!(
                            snapshot
                                .account
                                .data
                                .as_ref()
                                .map(|bytes| { (bytes.as_ptr(), bytes.len(), bytes.capacity()) }),
                            *original,
                        );
                    }
                    restore_snapshot(accounts, &before);
                }
            }
        });
    }

    #[test]
    fn fee_policy_creation_funding_execution_handles_self_treasury_donations_and_no_cpi() {
        for fee in [0, 10, 50_000_000, u64::MAX] {
            with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
                let before = snapshot(accounts);
                let treasury = accounts[2].clone();
                let creator = accounts[0].key.to_bytes();
                update_protocol(accounts, ids, |protocol| {
                    protocol.treasury = creator;
                    protocol.creation_fee_lamports = fee;
                });
                accounts[2] = accounts[0].clone();
                **accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
                let initial = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                for index in [0, 2] {
                    **accounts[index + 6].try_borrow_mut_lamports().unwrap() =
                        initial.accounts()[index].rent_minimum + 123;
                }
                let donated = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                **accounts[0].try_borrow_mut_lamports().unwrap() =
                    donated.required_creator_balance();
                let expected = fee_policy_plan(accounts, ids, data, Rent::default()).unwrap();
                let instructions = expected.transfer_instructions();
                let mut calls = 0;
                let funded = fund_fee_policy_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        assert_eq!(instruction, &instructions[calls]);
                        calls += 1;
                        simulate_transfer(instruction, infos)
                    },
                )
                .unwrap();
                assert_eq!(calls, if fee == 0 { 4 } else { 5 });
                assert_eq!(funded.plan(), &expected);
                assert_eq!(
                    accounts[0].lamports(),
                    expected.required_creator_balance() - expected.total_rent_top_up()
                );
                assert_eq!(accounts[2].lamports(), expected.treasury_balance_after());
                for (account, funding) in accounts[6..12].iter().zip(expected.accounts()) {
                    assert_eq!(account.lamports(), funding.balance_after);
                }
                for index in [0, 2] {
                    assert_eq!(expected.accounts()[index].top_up, 0);
                }
                accounts[2] = treasury;
                restore_snapshot(accounts, &before);
            });
        }
        with_accounts(LEGACY_TOKEN_PROGRAM, None, |accounts, ids, data| {
            let before = snapshot(accounts);
            update_protocol(accounts, ids, |protocol| protocol.creation_fee_lamports = 0);
            let updated = snapshot(accounts);
            let funded = fund_fee_policy_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok(Rent::free()),
                |_, _| panic!("fully prefunded zero-fee creation must not invoke"),
            )
            .unwrap();
            assert_eq!(funded.plan().required_creator_balance(), 0);
            assert_eq!(snapshot(accounts), updated);
            restore_snapshot(accounts, &before);
        });
    }

    #[test]
    fn fee_policy_creation_funding_execution_rejects_preflight_and_borrow_failures() {
        with_accounts(TOKEN_2022_PROGRAM, Some(0), |accounts, ids, data| {
            let before = snapshot(accounts);
            assert!(fund_fee_policy_creation_with(
                &ids.engine,
                ids,
                accounts,
                data,
                || panic!("invalid context must precede Rent"),
                |_, _| panic!("invalid context must not invoke")
            )
            .is_err());
            assert!(fund_fee_policy_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                &[],
                || panic!("invalid wire must precede Rent"),
                |_, _| panic!("invalid wire must not invoke")
            )
            .is_err());
            accounts[0].is_signer = false;
            assert!(fund_fee_policy_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || panic!("invalid signer must precede Rent"),
                |_, _| panic!("invalid signer must not invoke")
            )
            .is_err());
            accounts[0].is_signer = true;
            let frozen_required = plan(accounts, ids, data, Rent::default())
                .unwrap()
                .required_creator_balance();
            **accounts[0].try_borrow_mut_lamports().unwrap() = frozen_required;
            assert_eq!(
                fund_fee_policy_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |_, _| panic!("insufficient V2 rent must not invoke")
                ),
                Err(RuntimeError::Program(ProgramError::InsufficientFunds))
            );
            assert_eq!(accounts[0].lamports(), frozen_required);
            restore_snapshot(accounts, &before);
            assert_eq!(
                fund_fee_policy_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Err(RuntimeError::Program(ProgramError::Custom(1234))),
                    |_, _| panic!("Rent failure must not invoke")
                ),
                Err(RuntimeError::Program(ProgramError::Custom(1234)))
            );
            assert_eq!(
                fund_fee_policy_creation_checked(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            for account in accounts.iter() {
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    fund_fee_policy_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |_, _| panic!("snapshot borrow failure must not invoke")
                    ),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
                if !account.executable {
                    let held = account.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        fund_fee_policy_creation_with(
                            &ids.coordinator,
                            ids,
                            accounts,
                            data,
                            || Ok(Rent::default()),
                            |_, _| panic!("data borrow failure must not invoke")
                        ),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    drop(held);
                }
            }
            assert_eq!(snapshot(accounts), before);
            for change_data in [false, true] {
                let mut held_lamports = None;
                let mut held_data = None;
                let mut calls = 0;
                let result = fund_fee_policy_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        calls += 1;
                        simulate_transfer(instruction, infos)?;
                        if change_data {
                            held_data = Some(accounts[13].try_borrow_mut_data()?);
                        } else {
                            held_lamports = Some(accounts[6].try_borrow_mut_lamports()?);
                        }
                        Ok(())
                    },
                );
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                assert_eq!(calls, 1);
                drop(held_lamports);
                drop(held_data);
                assert!(accounts[0].lamports() < before[0].0);
                restore_snapshot(accounts, &before);
            }
        });
    }

    #[test]
    fn creation_funding_executes_exact_transfers_and_verifies_balances() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(10)),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let before = snapshot(accounts);
                let expected = plan(accounts, ids, data, Rent::default()).unwrap();
                let instructions = expected.transfer_instructions();
                let mut calls = 0;
                let funded = fund_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        assert_eq!(instruction, &instructions[calls]);
                        calls += 1;
                        simulate_transfer(instruction, infos)
                    },
                )
                .unwrap();
                assert_eq!(calls, 7);
                assert_eq!(funded.plan(), &expected);
                assert_eq!(accounts[0].lamports(), expected.creator_balance_after());
                assert_eq!(accounts[2].lamports(), expected.treasury_balance_after());
                for (account, funding) in accounts[6..12].iter().zip(expected.accounts()) {
                    assert_eq!(account.lamports(), funding.balance_after);
                }
                for (account, (balance, bytes)) in accounts.iter().zip(&before) {
                    assert_eq!(&**account.try_borrow_data().unwrap(), bytes.as_slice());
                    **account.try_borrow_mut_lamports().unwrap() = *balance;
                }
            });
        }
    }

    #[test]
    fn creation_funding_execution_propagates_each_cpi_failure() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            let before = snapshot(accounts);
            for failure in 0..7 {
                let mut calls = 0;
                let result = fund_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        let current = calls;
                        calls += 1;
                        if current == failure {
                            return Err(ProgramError::Custom(5432));
                        }
                        simulate_transfer(instruction, infos)
                    },
                );
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(5432)))
                );
                assert_eq!(calls, failure + 1);
                if failure > 0 {
                    assert!(accounts[0].lamports() < before[0].0);
                }
                restore_snapshot(accounts, &before);
            }
        });
    }

    #[test]
    fn creation_funding_execution_rejects_bad_effects_after_each_transfer() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            let before = snapshot(accounts);
            for failure in 0..7 {
                for mode in 0..5 {
                    let mut calls = 0;
                    let result = fund_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |instruction, infos| {
                            let current = calls;
                            calls += 1;
                            if current == failure && mode == 0 {
                                return Ok(());
                            }
                            simulate_transfer(instruction, infos)?;
                            if current == failure {
                                match mode {
                                    1 => {
                                        **infos[0].try_borrow_mut_lamports()? += 1;
                                        **infos[1].try_borrow_mut_lamports()? -= 1;
                                    }
                                    2 => {
                                        **infos[0].try_borrow_mut_lamports()? -= 1;
                                        **infos[1].try_borrow_mut_lamports()? += 1;
                                    }
                                    3 => accounts[1].try_borrow_mut_data()?[8] ^= 1,
                                    4 => accounts[13].try_borrow_mut_data()?[0] ^= 1,
                                    _ => unreachable!(),
                                }
                            }
                            Ok(())
                        },
                    );
                    assert_eq!(
                        result,
                        Err(RuntimeError::AccountRelationship),
                        "transfer {failure}, mode {mode}"
                    );
                    assert_eq!(calls, failure + 1);
                    restore_snapshot(accounts, &before);
                }
            }
        });
    }

    #[test]
    fn creation_funding_execution_handles_self_treasury_and_zero_transfers() {
        for fee in [0, 10, 50_000_000, u64::MAX] {
            with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
                let before = snapshot(accounts);
                let treasury = accounts[2].clone();
                let creator = accounts[0].key.to_bytes();
                update_protocol(accounts, ids, |protocol| {
                    protocol.treasury = creator;
                    protocol.creation_fee_lamports = fee;
                });
                accounts[2] = accounts[0].clone();
                **accounts[0].try_borrow_mut_lamports().unwrap() = u64::MAX;
                let expected = plan(accounts, ids, data, Rent::default()).unwrap();
                **accounts[0].try_borrow_mut_lamports().unwrap() =
                    expected.required_creator_balance();
                let mut calls = 0;
                let funded = fund_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |instruction, infos| {
                        calls += 1;
                        simulate_transfer(instruction, infos)
                    },
                )
                .unwrap();
                assert_eq!(calls, if fee == 0 { 6 } else { 7 });
                assert_eq!(
                    accounts[0].lamports(),
                    expected.required_creator_balance() - expected.total_rent_top_up()
                );
                assert_eq!(
                    accounts[2].lamports(),
                    funded.plan().treasury_balance_after()
                );
                accounts[2] = treasury;
                restore_snapshot(accounts, &before);
            });
        }
        with_accounts(LEGACY_TOKEN_PROGRAM, None, |accounts, ids, data| {
            let before = snapshot(accounts);
            update_protocol(accounts, ids, |protocol| protocol.creation_fee_lamports = 0);
            let funded = fund_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok(Rent::free()),
                |_, _| panic!("fully funded zero-fee creation must skip transfers"),
            )
            .unwrap();
            assert_eq!(funded.plan().required_creator_balance(), 0);
            assert_eq!(accounts[0].lamports(), before[0].0);
            for account in &accounts[6..12] {
                assert_eq!(account.lamports(), 333);
            }
            restore_snapshot(accounts, &before);
        });
    }

    #[test]
    fn creation_funding_execution_checks_preflight_and_borrows_before_cpi() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            accounts[0].is_signer = false;
            assert!(fund_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || panic!("preflight must precede Rent"),
                |_, _| panic!("invalid preflight must not invoke")
            )
            .is_err());
            accounts[0].is_signer = true;
            assert_eq!(
                fund_creation_checked(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            assert_eq!(
                fund_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Err(RuntimeError::Program(ProgramError::Custom(1234))),
                    |_, _| panic!("Rent failure must not invoke")
                ),
                Err(RuntimeError::Program(ProgramError::Custom(1234)))
            );
            let account = accounts[13].clone();
            let held = account.try_borrow_mut_lamports().unwrap();
            assert_eq!(
                fund_creation_with(
                    &ids.coordinator,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::default()),
                    |_, _| panic!("snapshot borrow failure must not invoke")
                ),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            );
            drop(held);
            let before = snapshot(accounts);
            let mut held = None;
            let mut calls = 0;
            let result = fund_creation_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok(Rent::default()),
                |instruction, infos| {
                    calls += 1;
                    simulate_transfer(instruction, infos)?;
                    held = Some(accounts[6].try_borrow_mut_lamports()?);
                    Ok(())
                },
            );
            assert_eq!(
                result,
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            );
            assert_eq!(calls, 1);
            drop(held);
            restore_snapshot(accounts, &before);
        });
    }

    #[test]
    fn fee_policy_creation_allocation_uses_revised_size_and_canonical_signers() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(10)),
        ] {
            for mode in ["success", "self_treasury", "donations"] {
                allocation_case(program, withheld, None, mode, true);
            }
        }
    }

    #[test]
    fn fee_policy_creation_allocation_rejects_each_cpi_failure_and_bad_result() {
        for failure in 0..4 {
            for mode in [
                "error",
                "error_after",
                "noop",
                "dirty",
                "wrong_size",
                "frozen_size",
                "lamports",
                "owner",
                "identity",
                "privilege",
                "signer",
                "executable",
                "system_identity",
                "system_privilege",
                "unrelated",
                "borrow",
            ] {
                allocation_case(TOKEN_2022_PROGRAM, Some(0), Some(failure), mode, true);
            }
        }
    }

    #[test]
    fn creation_funding_allocates_only_coordinator_accounts_with_canonical_signers() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(10)),
        ] {
            allocation_case(program, withheld, None, "success", false);
        }
    }

    #[test]
    fn creation_funding_allocation_rejects_each_cpi_failure_and_bad_result() {
        for failure in 0..4 {
            for mode in [
                "error",
                "noop",
                "dirty",
                "wrong_size",
                "lamports",
                "owner",
                "identity",
                "privilege",
                "unrelated",
                "borrow",
            ] {
                allocation_case(TOKEN_2022_PROGRAM, None, Some(failure), mode, false);
            }
        }
    }

    enum AllocationFundingCase {
        Frozen(alloc::boxed::Box<FundedSovereignCreation>),
        FeePolicy(FundedFeePolicySovereignCreation),
    }

    impl AllocationFundingCase {
        fn allocate<'info>(
            self,
            executing_program: &Pubkey,
            ids: &ProgramIds,
            accounts: &mut [AccountInfo<'info>],
            data: &[u8],
            invoke: impl FnMut(
                &Instruction,
                &mut [AccountInfo<'info>],
                &[&[&[u8]]],
            ) -> Result<(), ProgramError>,
        ) -> Result<(u64, Option<AllocatedFeePolicyCoordinatorCreation>), RuntimeError> {
            match self {
                Self::Frozen(receipt) => receipt
                    .allocate_coordinator_accounts_with(
                        executing_program,
                        ids,
                        accounts,
                        data,
                        invoke,
                    )
                    .map(|allocated| (allocated.funded().plan().creator_balance_after(), None)),
                Self::FeePolicy(receipt) => receipt
                    .allocate_coordinator_accounts_with(
                        executing_program,
                        ids,
                        accounts,
                        data,
                        invoke,
                    )
                    .map(|allocated| {
                        assert_eq!(allocated.funded().plan().accounts()[0].data_len, 910);
                        assert_eq!(allocated.funded().plan().accounts()[2].data_len, 490);
                        (
                            allocated.funded().plan().creator_balance_after(),
                            Some(allocated),
                        )
                    }),
            }
        }
    }

    fn allocation_case(
        program: Pubkey,
        withheld: Option<u64>,
        failure: Option<usize>,
        mode: &str,
        fee_policy: bool,
    ) {
        with_accounts(program, withheld, |accounts, ids, data| {
            let mut keys: Vec<_> = accounts.iter().map(|account| *account.key).collect();
            let owners: Vec<_> = accounts.iter().map(|account| *account.owner).collect();
            let mut balances: Vec<_> = accounts.iter().map(AccountInfo::lamports).collect();
            let mut storage: Vec<_> = accounts
                .iter()
                .map(|account| account.try_borrow_data().unwrap().to_vec())
                .collect();
            if mode.ends_with("_native") {
                use sovereign_protocol_abi::{accounts::ApprovedToken, pda::CoordinatorPda};
                let mint = if program == LEGACY_TOKEN_PROGRAM {
                    solana_pubkey::pubkey!("So11111111111111111111111111111111111111112")
                } else {
                    spl_token_2022::native_mint::ID
                };
                let approved = CoordinatorPda::ApprovedToken {
                    mint: &mint.to_bytes(),
                }
                .derive(&ids.coordinator.to_bytes())
                .unwrap();
                let mut approval: ApprovedToken =
                    crate::decode_runtime_account(&accounts[3], accounts[3].key, &ids.coordinator)
                        .unwrap();
                approval.mint = mint.to_bytes();
                approval.bump = approved.bump;
                keys[3] = Pubkey::new_from_array(approved.address);
                keys[12] = mint;
                storage[3] = encode_account(&approval).unwrap();
                let mut source = Account::unpack(&storage[13][..Account::LEN]).unwrap();
                source.mint = mint;
                let reserve = Rent::default().minimum_balance(storage[13].len());
                source.is_native = Some(reserve).into();
                balances[13] = source.amount + reserve;
                Account::pack(source, &mut storage[13][..Account::LEN]).unwrap();
                balances[11] =
                    Rent::default().minimum_balance(if program == LEGACY_TOKEN_PROGRAM {
                        165
                    } else {
                        170
                    }) + 333;
                balances[10] = Rent::default().minimum_balance(GorVault::LEN) + 777;
            }
            if mode == "engine_delegate" || mode == "entry_delegate" {
                let mut source = Account::unpack(&storage[13][..Account::LEN]).unwrap();
                source.delegate = Some(source.owner).into();
                source.delegated_amount = source.amount;
                Account::pack(source, &mut storage[13][..Account::LEN]).unwrap();
            }
            let sovereign_len = if fee_policy {
                SovereignV2::LEN
            } else {
                Sovereign::LEN
            };
            let mut sovereign_storage = alloc::vec![0; sovereign_len];
            let mut name_storage = alloc::vec![0; SovereignName::LEN];
            let mut frozen_storage = alloc::vec![0; Sovereign::LEN];
            let mut sovereign_balance = 0;
            let mut name_balance = 0;
            let mut frozen_balance = 0;
            let mut local: Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut balances)
                .zip(&mut storage)
                .enumerate()
                .map(|(index, (((key, owner), balance), bytes))| {
                    AccountInfo::new(
                        key,
                        accounts[index].is_signer,
                        accounts[index].is_writable,
                        balance,
                        bytes,
                        owner,
                        accounts[index].executable,
                        0,
                    )
                })
                .collect();
            let allocated = [
                AccountInfo::new(
                    &keys[6],
                    false,
                    true,
                    &mut sovereign_balance,
                    &mut sovereign_storage,
                    &ids.coordinator,
                    false,
                    0,
                ),
                AccountInfo::new(
                    &keys[7],
                    false,
                    true,
                    &mut name_balance,
                    &mut name_storage,
                    &ids.coordinator,
                    false,
                    0,
                ),
                AccountInfo::new(
                    &keys[6],
                    false,
                    true,
                    &mut frozen_balance,
                    &mut frozen_storage,
                    &ids.coordinator,
                    false,
                    0,
                ),
            ];
            if mode == "self_treasury"
                || mode == "entry_self_treasury"
                || mode == "entry_ownership_self_treasury"
                || mode == "entry_ownership_allocate_self_treasury"
                || mode == "entry_ownership_compose_self_treasury"
                || mode == "entry_full_self_treasury"
            {
                let creator = local[0].key.to_bytes();
                update_protocol(&local, ids, |protocol| protocol.treasury = creator);
                local[2] = local[0].clone();
            }
            if mode == "donations" || mode == "entry_donations" {
                **local[6].try_borrow_mut_lamports().unwrap() =
                    Rent::default().minimum_balance(sovereign_len) + 123;
                **local[7].try_borrow_mut_lamports().unwrap() = u64::MAX;
            }
            if (mode.starts_with("engine_") || mode.starts_with("entry_")) && withheld.is_some() {
                use spl_token_2022::extension::{
                    transfer_fee::{TransferFee, TransferFeeConfig},
                    BaseStateWithExtensionsMut, StateWithExtensionsMut,
                };
                let mut bytes = local[12].try_borrow_mut_data().unwrap();
                let mut mint =
                    StateWithExtensionsMut::<spl_token_2022::state::Mint>::unpack(&mut bytes)
                        .unwrap();
                let config = mint.get_extension_mut::<TransferFeeConfig>().unwrap();
                config.older_transfer_fee = TransferFee {
                    epoch: 0.into(),
                    transfer_fee_basis_points: (if mode.ends_with("zero_fee") {
                        0_u16
                    } else if mode == "engine_pre_minimum" {
                        2000
                    } else {
                        100
                    })
                    .into(),
                    maximum_fee: u64::MAX.into(),
                };
                config.newer_transfer_fee = TransferFee {
                    epoch: 42.into(),
                    transfer_fee_basis_points: 250_u16.into(),
                    maximum_fee: 19_u64.into(),
                };
            }
            if let Some(full_mode) = mode.strip_prefix("entry_full_") {
                full_creation_entry_case(&local, ids, data, full_mode);
                return;
            }
            if mode.starts_with("entry_") {
                coordinator_creation_entry_case(
                    &local,
                    ids,
                    data,
                    mode.strip_prefix("entry_").unwrap(),
                );
                return;
            }
            let funded = if fee_policy {
                AllocationFundingCase::FeePolicy(
                    fund_fee_policy_creation_with(
                        &ids.coordinator,
                        ids,
                        &local,
                        data,
                        || Ok(Rent::default()),
                        simulate_transfer,
                    )
                    .unwrap(),
                )
            } else {
                AllocationFundingCase::Frozen(
                    fund_creation_with(
                        &ids.coordinator,
                        ids,
                        &local,
                        data,
                        || Ok(Rent::default()),
                        simulate_transfer,
                    )
                    .map(alloc::boxed::Box::new)
                    .unwrap(),
                )
            };
            let creation = match &funded {
                AllocationFundingCase::Frozen(receipt) => receipt.plan().creation().clone(),
                AllocationFundingCase::FeePolicy(receipt) => receipt.plan().creation().clone(),
            };
            let before = snapshot(&local);
            let protocol = local[1].clone();
            let empty_data = local[6].data.clone();
            let mut held = None;
            let mut calls = 0;
            let result = funded.allocate(
                &ids.coordinator,
                ids,
                &mut local,
                data,
                |instruction, infos, seeds| {
                    let target = 6 + calls / 2;
                    let allocating = calls % 2 == 0;
                    let inject = failure == Some(calls);
                    calls += 1;
                    assert_eq!(infos.len(), 2);
                    assert_eq!(infos[0].key, &keys[target]);
                    assert_eq!(infos[1].key, &solana_sdk_ids::system_program::ID);
                    assert_eq!(seeds.len(), 1);
                    let expected_seeds = if target == 6 {
                        alloc::vec![
                            b"sovereign".to_vec(),
                            creation.terms().sovereign_id().to_le_bytes().to_vec(),
                            alloc::vec![creation.addresses().sovereign.bump]
                        ]
                    } else {
                        alloc::vec![
                            b"sovereign_name".to_vec(),
                            creation.creator().to_bytes().to_vec(),
                            creation.terms().name().normalized_name_hash.to_vec(),
                            alloc::vec![creation.addresses().name.bump]
                        ]
                    };
                    assert_eq!(
                        seeds[0]
                            .iter()
                            .map(|seed| seed.to_vec())
                            .collect::<Vec<_>>(),
                        expected_seeds
                    );
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[target]
                    );
                    if inject && mode == "error" {
                        return Err(ProgramError::Custom(4321));
                    }
                    if inject && mode == "noop" {
                        return Ok(());
                    }
                    if allocating {
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::allocate(
                                &keys[target],
                                if target == 6 {
                                    sovereign_len
                                } else {
                                    SovereignName::LEN
                                } as u64
                            )
                        );
                        infos[0].data = allocated[target - 6].data.clone();
                    } else {
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::assign(
                                &keys[target],
                                &ids.coordinator
                            )
                        );
                        infos[0].owner = &ids.coordinator;
                    }
                    if inject {
                        match mode {
                            "error_after" => return Err(ProgramError::Custom(4321)),
                            "dirty" => infos[0].try_borrow_mut_data()?[0] = 1,
                            "wrong_size" => infos[0].data = empty_data.clone(),
                            "frozen_size" => infos[0].data = allocated[2].data.clone(),
                            "lamports" => **infos[0].try_borrow_mut_lamports()? += 1,
                            "owner" => {
                                infos[0].owner = if allocating {
                                    &ids.coordinator
                                } else {
                                    &solana_sdk_ids::system_program::ID
                                }
                            }
                            "identity" => infos[0].key = &ids.engine,
                            "privilege" => infos[0].is_writable = false,
                            "signer" => infos[0].is_signer = true,
                            "executable" => infos[0].executable = true,
                            "system_identity" => infos[1].key = &ids.engine,
                            "system_privilege" => infos[1].is_writable = true,
                            "unrelated" => protocol.try_borrow_mut_data()?[8] ^= 1,
                            "borrow" => held = Some(allocated[target - 6].try_borrow_mut_data()?),
                            _ => unreachable!(),
                        }
                    }
                    Ok(())
                },
            );
            drop(held);
            if let Some(failure) = failure {
                let error = match mode {
                    "error" | "error_after" => RuntimeError::Program(ProgramError::Custom(4321)),
                    "borrow" => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                    _ => RuntimeError::AccountRelationship,
                };
                assert_eq!(result, Err(error), "CPI {failure}, mode {mode}");
                assert_eq!(calls, failure + 1);
                if failure > 0 && mode == "error" {
                    assert_ne!(local[6].data_len(), 0);
                }
                return;
            }
            let result = result.unwrap();
            assert_eq!(calls, 4);
            assert_eq!(result.0, local[0].lamports());
            for (index, account) in local.iter().enumerate() {
                assert_eq!(account.lamports(), before[index].0);
                if [6, 7].contains(&index) {
                    assert_eq!(account.owner, &ids.coordinator);
                    let bytes = account.try_borrow_data().unwrap();
                    assert_eq!(
                        bytes.len(),
                        if index == 6 {
                            sovereign_len
                        } else {
                            SovereignName::LEN
                        }
                    );
                    assert!(bytes.iter().all(|byte| *byte == 0));
                } else {
                    assert_eq!(account.owner, &owners[index]);
                    assert_eq!(
                        &**account.try_borrow_data().unwrap(),
                        before[index].1.as_slice()
                    );
                }
            }
            if mode.starts_with("engine_") {
                creation_engine_case(result.1.unwrap(), &local, ids, mode);
            }
        });
    }

    #[test]
    fn fee_policy_creation_engine_reconciles_independent_native_engine_results() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in ["engine_success", "engine_new_epoch", "engine_zero_fee"] {
                allocation_case(program, withheld, None, mode, true);
            }
        }
    }

    #[test]
    fn fee_policy_creation_engine_preserves_native_surplus_and_self_delegate_effects() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            allocation_case(program, None, None, "engine_native", true);
            allocation_case(program, None, None, "engine_delegate", true);
        }
        allocation_case(TOKEN_2022_PROGRAM, Some(999), None, "engine_delegate", true);
    }

    #[test]
    fn fee_policy_creation_compact_snapshot_rejects_every_page_byte_change() {
        allocation_case(LEGACY_TOKEN_PROGRAM, None, None, "engine_page_bytes", true);
        allocation_case(
            TOKEN_2022_PROGRAM,
            Some(999),
            None,
            "engine_page_bytes",
            true,
        );
    }

    #[test]
    fn fee_policy_creation_engine_preflight_rejects_drift_and_sysvar_failures() {
        for mode in [
            "engine_pre_context",
            "engine_pre_count",
            "engine_pre_rent",
            "engine_pre_higher_rent",
            "engine_pre_epoch",
            "engine_pre_minimum",
        ] {
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, mode, true);
        }
        for role in 0..19 {
            for change in [
                "balance",
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "hold_lamports",
            ] {
                let mode = alloc::format!("engine_pre_{change}_{role}");
                allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
            }
        }
        for role in [1, 3, 4, 5, 6, 7, 12, 13] {
            let mode = alloc::format!("engine_pre_data_{role}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
    }

    #[test]
    fn fee_policy_creation_engine_reconciliation_rejects_changed_returns_and_producers() {
        for mode in [
            "engine_return_missing",
            "engine_return_producer",
            "engine_return_short",
            "engine_return_trailing",
        ] {
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, mode, true);
        }
        for offset in [
            0, 8, 9, 10, 12, 44, 76, 77, 80, 88, 96, 104, 106, 176, 184, 192, 194, 202, 210, 218,
            226, 234, 242, 250, 254, 256, 264, 272, 280, 288, 296, 304, 312, 320, 328, 332, 336,
            340, 341,
        ] {
            let mode = alloc::format!("engine_return_byte_{offset}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
    }

    #[test]
    fn fee_policy_creation_engine_reconciliation_rejects_all_role_drift_and_borrows() {
        for mode in ["engine_post_context", "engine_post_count"] {
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, mode, true);
        }
        for role in 0..19 {
            for change in [
                "balance",
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "hold_lamports",
            ] {
                let mode = alloc::format!("engine_post_{change}_{role}");
                allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
            }
        }
        for role in 0..14 {
            for stage in ["pre", "post"] {
                let mode = alloc::format!("engine_{stage}_hold_data_{role}");
                allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
            }
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            let mode = alloc::format!("engine_post_data_{role}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
    }

    fn change_creation_role(accounts: &mut [AccountInfo<'_>], suffix: &str) -> usize {
        let role = suffix
            .rsplit('_')
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap_or(0);
        if suffix.starts_with("balance_") {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
        }
        if suffix.starts_with("data_") {
            accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
        }
        if suffix.starts_with("signer_") {
            accounts[role].is_signer = !accounts[role].is_signer;
        }
        if suffix.starts_with("writable_") {
            accounts[role].is_writable = !accounts[role].is_writable;
        }
        if suffix.starts_with("executable_") {
            accounts[role].executable = !accounts[role].executable;
        }
        if suffix.starts_with("key_") {
            accounts[role].key = if accounts[role].key == &LEGACY_TOKEN_PROGRAM {
                &TOKEN_2022_PROGRAM
            } else {
                &LEGACY_TOKEN_PROGRAM
            };
        }
        if suffix.starts_with("owner_") {
            accounts[role].owner = if accounts[role].owner == &LEGACY_TOKEN_PROGRAM {
                &TOKEN_2022_PROGRAM
            } else {
                &LEGACY_TOKEN_PROGRAM
            };
        }
        role
    }

    fn creation_engine_case(
        allocated: AllocatedFeePolicyCoordinatorCreation,
        accounts: &[AccountInfo<'_>],
        ids: &ProgramIds,
        mode: &str,
    ) {
        use sovereign_protocol_abi::return_data::RuntimeReturn;
        let keys: Vec<_> = accounts.iter().map(|account| *account.key).collect();
        let owners: Vec<_> = accounts.iter().map(|account| *account.owner).collect();
        let mut balances: Vec<_> = accounts.iter().map(AccountInfo::lamports).collect();
        let mut bytes: Vec<_> = accounts
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        let mut local: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut bytes)
            .enumerate()
            .map(|(index, (((key, owner), balance), data))| {
                AccountInfo::new(
                    key,
                    accounts[index].is_signer,
                    accounts[index].is_writable,
                    balance,
                    data,
                    owner,
                    accounts[index].executable,
                    0,
                )
            })
            .collect();
        allocated
            .verify_current_accounts(&ids.coordinator, ids, &local)
            .unwrap();
        let epoch = if mode.ends_with("new_epoch") { 42 } else { 0 };
        let has_fee = allocated
            .funded()
            .plan()
            .creation()
            .token()
            .mint()
            .transfer_fee_config
            .is_some();
        let suffix = mode.strip_prefix("engine_pre_").unwrap_or("");
        let role = change_creation_role(&mut local, suffix);
        let before = snapshot(&local);
        let borrowed = local[role].clone();
        let held_data = if suffix.starts_with("hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if suffix.starts_with("hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let mut rent_reads = 0;
        let mut epoch_reads = 0;
        let prepared = allocated.prepare_engine_initialization_with(
            if suffix == "context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if suffix == "count" {
                &local[..local.len() - 1]
            } else {
                &local
            },
            || {
                rent_reads += 1;
                if suffix == "rent" {
                    Err(RuntimeError::Program(ProgramError::Custom(111)))
                } else {
                    let mut rent = Rent::default();
                    if suffix == "higher_rent" {
                        rent.exemption_threshold *= 2.0;
                    }
                    Ok(rent)
                }
            },
            || {
                epoch_reads += 1;
                if suffix == "epoch" {
                    Err(RuntimeError::Program(ProgramError::Custom(222)))
                } else {
                    Ok(epoch)
                }
            },
        );
        drop(held_data);
        drop(held_lamports);
        assert_eq!(snapshot(&local), before);
        if !suffix.is_empty() {
            assert!(prepared.is_err(), "{mode}");
            if suffix.starts_with("hold_") {
                assert_eq!(
                    prepared,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            if suffix == "minimum" {
                assert_eq!(
                    prepared,
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::InitialInventoryBelowMinimum
                    ))
                );
            }
            if !["rent", "higher_rent", "epoch", "minimum"].contains(&suffix) {
                assert_eq!(rent_reads, 0);
                assert_eq!(epoch_reads, 0);
            }
            return;
        }
        let prepared = prepared.unwrap();
        assert_eq!(prepared.expected.accounts.len(), 5);
        assert_eq!(prepared.expected.accounts.capacity(), 8);
        assert_eq!(prepared.allocated.expected.len(), 19);
        assert!(prepared.expected.account(9).unwrap().data.is_none());
        assert_eq!(rent_reads, 1);
        assert_eq!(epoch_reads, usize::from(has_fee));
        prepared
            .verify_current_accounts(&ids.coordinator, ids, &local)
            .unwrap();
        let expected_return = prepared.expected_return().clone();
        let creation = prepared.allocated().funded().plan().creation();
        assert_eq!(
            expected_return.minimum_inventory,
            creation.terms().min_initial_inventory_received()
        );
        let gross = creation.terms().requested_inventory();
        let fee = if !has_fee || mode.ends_with("zero_fee") {
            0
        } else if epoch == 42 {
            gross.div_ceil(40).min(19)
        } else {
            gross.div_ceil(100)
        };
        assert_eq!(
            (
                expected_return.initialization.source_debit,
                expected_return.initialization.creation_transfer_fee,
                expected_return.policy.initial_inventory
            ),
            (gross, fee, gross - fee)
        );
        if mode.ends_with("_native") {
            assert_eq!(
                expected_return
                    .initialization
                    .snapshot
                    .actual_spendable_token_vault_balance,
                gross + 333
            );
            assert_eq!(
                expected_return
                    .initialization
                    .snapshot
                    .spendable_token_reserve,
                gross
            );
            assert_eq!(
                expected_return
                    .initialization
                    .snapshot
                    .actual_gor_vault_balance,
                Rent::default().minimum_balance(GorVault::LEN) + 777
            );
            assert_eq!(
                expected_return
                    .initialization
                    .snapshot
                    .principal_gor_reserve,
                0
            );
        }
        let instruction = creation.initialize_pool_instruction().unwrap();
        let lengths = [
            490,
            3184,
            123,
            prepared.allocated().funded().plan().accounts()[5].data_len,
        ];
        let mut target_bytes: Vec<_> = lengths
            .iter()
            .map(|length| alloc::vec![0; *length])
            .collect();
        let mut target_balances = [0; 4];
        let targets: Vec<_> = keys[8..12]
            .iter()
            .zip(&mut target_bytes)
            .zip(&mut target_balances)
            .map(|((key, bytes), balance)| {
                AccountInfo::new(key, false, true, balance, bytes, &ids.engine, false, 0)
            })
            .collect();
        if mode.starts_with("engine_invoke_") {
            invoke_creation_case(prepared, &mut local, ids, &targets, epoch, mode);
            return;
        }
        let roles = [6, 8, 0, 12, 13, 11, 10, 9, 14, 16];
        let mut engine: Vec<_> = roles.iter().map(|role| local[*role].clone()).collect();
        engine[0].is_signer = true;
        engine[0].is_writable = false;
        let published = crate::engine_initialization::tests::initialize_for_coordinator_test(
            ids,
            &mut engine,
            &instruction.data,
            &targets,
            epoch,
        )
        .unwrap();
        assert_eq!(published.returned(), &expected_return);
        assert_eq!(published.installed().state(), prepared.state());
        for (engine_account, role) in engine.iter().zip(roles) {
            local[role].data = engine_account.data.clone();
            local[role].owner = engine_account.owner;
        }
        if mode == "engine_page_bytes" {
            for offset in 0..local[9].data_len() {
                local[9].try_borrow_mut_data().unwrap()[offset] ^= 1;
                assert_eq!(
                    prepared.verify_expected_accounts(&ids.coordinator, ids, &local),
                    Err(RuntimeError::AccountRelationship),
                    "page byte {offset}"
                );
                local[9].try_borrow_mut_data().unwrap()[offset] ^= 1;
            }
            prepared
                .verify_expected_accounts(&ids.coordinator, ids, &local)
                .unwrap();
        }
        let mut frame = published.encoded_return().to_vec();
        if let Some(offset) = mode.strip_prefix("engine_return_byte_") {
            frame[offset.parse::<usize>().unwrap()] ^= 1;
        }
        if mode == "engine_return_short" {
            frame.pop();
        }
        if mode == "engine_return_trailing" {
            frame.push(0);
        }
        let suffix = mode.strip_prefix("engine_post_").unwrap_or("");
        let role = change_creation_role(&mut local, suffix);
        let before = snapshot(&local);
        let borrowed = local[role].clone();
        let held_data = if suffix.starts_with("hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if suffix.starts_with("hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let producer = if mode == "engine_return_producer" {
            ids.coordinator.to_bytes()
        } else {
            ids.engine.to_bytes()
        };
        let result = prepared.reconcile_return_checked(
            if suffix == "context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if suffix == "count" {
                &local[..local.len() - 1]
            } else {
                &local
            },
            if mode == "engine_return_missing" {
                None
            } else {
                Some(RuntimeReturn {
                    program: &producer,
                    data: &frame,
                })
            },
        );
        drop(held_data);
        drop(held_lamports);
        assert_eq!(snapshot(&local), before);
        if !suffix.is_empty() || mode.starts_with("engine_return_") {
            assert!(result.is_err(), "{mode}");
            if suffix.starts_with("hold_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            return;
        }
        let verified = result.unwrap();
        assert_eq!(verified.returned(), &expected_return);
        verified
            .verify_current_accounts(&ids.coordinator, ids, &local)
            .unwrap();
        for role in 0..local.len() {
            **local[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(verified
                .verify_current_accounts(&ids.coordinator, ids, &local)
                .is_err());
            **local[role].try_borrow_mut_lamports().unwrap() ^= 1;
            if !local[role].executable && !local[role].data_is_empty() {
                local[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                assert!(verified
                    .verify_current_accounts(&ids.coordinator, ids, &local)
                    .is_err());
                local[role].try_borrow_mut_data().unwrap()[0] ^= 1;
            }
        }
        verified
            .verify_current_accounts(&ids.coordinator, ids, &local)
            .unwrap();
        assert_eq!(snapshot(&local), before);
    }

    #[test]
    fn legacy_creation_policy_blocks_checked_entries_in_eligibility_builds() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            allocation_case(program, withheld, None, "entry_full_policy_gate", true);
        }
    }

    #[test]
    fn full_creation_entry_installs_unlocked_ownership_before_event() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "success",
                "prefunded",
                "partial",
                "self_treasury",
                "exact_funds",
                "zero_fee",
            ] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_full_{mode}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(program, withheld, None, "entry_full_native", true);
            }
        }
    }

    #[test]
    fn full_creation_entry_preflights_ownership_and_total_funding_without_cpis() {
        for mode in [
            "frozen",
            "trailing",
            "context",
            "count",
            "occupied19",
            "occupied20",
            "alias",
            "insufficient",
            "rent_error",
            "clock_error",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_full_{mode}"),
                true,
            );
        }
        for role in [19, 20] {
            for change in [
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "hold_data",
                "hold_lamports",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_full_pre_{change}_{role}"),
                    true,
                );
            }
        }
    }

    #[test]
    fn full_creation_entry_rejects_sysvar_account_drift_before_cpis() {
        for (program, withheld) in [(LEGACY_TOKEN_PROGRAM, None), (TOKEN_2022_PROGRAM, Some(0))] {
            for phase in ["rent", "clock"] {
                for role in 0..21 {
                    allocation_case(
                        program,
                        withheld,
                        None,
                        &alloc::format!("entry_full_sysvar_{phase}_balance_{role}"),
                        true,
                    );
                }
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_full_sysvar_{phase}_data_1"),
                    true,
                );
            }
        }
    }

    #[test]
    fn full_creation_entry_stops_at_failed_system_cpis_without_event() {
        for step in 0..15 {
            for mode in ["system_error", "system_error_after", "system_noop"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_full_{mode}_{step}"),
                    true,
                );
            }
        }
    }

    #[test]
    fn full_creation_entry_rejects_engine_ownership_and_event_failures() {
        for mode in [
            "engine_error",
            "engine_error_after",
            "engine_no_return",
            "engine_bad_return",
            "engine_target19",
            "engine_target20",
            "ownership_error",
            "ownership_noop",
            "ownership_error_after",
            "ownership_dirty",
            "event_error",
            "event_dirty",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_full_{mode}"),
                true,
            );
        }
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_full_event_balance_{role}"),
                true,
            );
        }
    }

    fn full_creation_entry_case(
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        frozen_data: &[u8],
        mode: &str,
    ) {
        use core::cell::Cell;
        use sovereign_protocol_abi::{
            accounts::{EngineOwnershipV1, SovereignOwnershipV1},
            instructions::{CoordinatorFeePolicyCreateInstruction, CoordinatorInstruction},
            pda::OwnershipPda,
        };
        let rent = Rent::default();
        let plan = prepare_fee_policy_creation_funding_with(
            &ids.coordinator,
            ids,
            original,
            frozen_data,
            || Ok(rent.clone()),
        )
        .unwrap();
        let sovereign = original[6].key.to_bytes();
        let engine_pool = original[8].key.to_bytes();
        let mut keys: Vec<_> = original.iter().map(|account| *account.key).collect();
        keys.extend([
            Pubkey::new_from_array(
                OwnershipPda::Coordinator {
                    sovereign: &sovereign,
                }
                .derive(&ids.coordinator.to_bytes())
                .unwrap()
                .address,
            ),
            Pubkey::new_from_array(
                OwnershipPda::Engine {
                    engine_pool: &engine_pool,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap()
                .address,
            ),
        ]);
        let mut owners: Vec<_> = original.iter().map(|account| *account.owner).collect();
        owners.extend([solana_system_interface::program::ID; 2]);
        let mut balances: Vec<_> = original.iter().map(AccountInfo::lamports).collect();
        let minimums = [
            rent.minimum_balance(SovereignOwnershipV1::LEN),
            rent.minimum_balance(EngineOwnershipV1::LEN),
        ];
        balances.extend(match mode {
            "prefunded" => [minimums[0] + 99, u64::MAX],
            "partial" => [minimums[0] / 2, minimums[1]],
            _ => [0, 0],
        });
        let top_ups = [
            minimums[0].saturating_sub(balances[19]),
            minimums[1].saturating_sub(balances[20]),
        ];
        let required = plan.required_creator_balance().max(
            plan.creator_balance_before() - plan.creator_balance_after()
                + top_ups.iter().sum::<u64>(),
        );
        if mode == "insufficient" || mode == "exact_funds" {
            balances[0] = required - u64::from(mode == "insufficient");
        }
        let mut storage: Vec<_> = original
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        storage.extend([Vec::new(), Vec::new()]);
        if mode == "occupied19" {
            storage[19].push(1);
        }
        if mode == "occupied20" {
            storage[20].push(1);
        }
        let mut allocated_bytes: Vec<_> = plan
            .accounts()
            .iter()
            .map(|target| alloc::vec![0; target.data_len])
            .collect();
        allocated_bytes.extend([
            alloc::vec![0; SovereignOwnershipV1::LEN],
            alloc::vec![0; EngineOwnershipV1::LEN],
        ]);
        let mut allocated_balances = [0; 8];
        let allocated: Vec<_> = keys[6..12]
            .iter()
            .chain(keys[19..].iter())
            .zip(&mut allocated_bytes)
            .zip(&mut allocated_balances)
            .enumerate()
            .map(|(index, ((key, bytes), balance))| {
                AccountInfo::new(
                    key,
                    false,
                    true,
                    balance,
                    bytes,
                    if [0, 1, 6].contains(&index) {
                        &ids.coordinator
                    } else {
                        &ids.engine
                    },
                    false,
                    0,
                )
            })
            .collect();
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut storage)
            .enumerate()
            .map(|(role, (((key, owner), balance), bytes))| {
                AccountInfo::new(
                    key,
                    role < 19 && original[role].is_signer,
                    role >= 19 || original[role].is_writable,
                    balance,
                    bytes,
                    owner,
                    role < 19 && original[role].executable,
                    0,
                )
            })
            .collect();
        if keys[0] == keys[2] {
            accounts[2] = accounts[0].clone();
        }
        if mode == "alias" {
            accounts[20] = accounts[19].clone();
        }
        let role = mode
            .strip_prefix("pre_")
            .map(|change| change_creation_role(&mut accounts, change))
            .unwrap_or(0);
        let before = snapshot(&accounts);
        let borrowed = accounts[role].clone();
        let held_data = if mode.starts_with("pre_hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if mode.starts_with("pre_hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let protected = accounts.clone();
        let CoordinatorInstruction::CreateSovereign { args } =
            CoordinatorInstruction::decode(frozen_data).unwrap()
        else {
            unreachable!()
        };
        let mut data = CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
            args: args.clone(),
        }
        .encode()
        .unwrap();
        if mode == "frozen" {
            data = frozen_data.to_vec();
        }
        if mode == "trailing" {
            data.push(0);
        }
        if mode == "policy_gate" {
            assert_eq!(
                crate::dispatch::process_coordinator(
                    &ids.coordinator,
                    ids,
                    &accounts[..19],
                    frozen_data,
                ),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
            );
            let expected = if cfg!(feature = "admin-eligibility") {
                ProgramError::InvalidInstructionData
            } else {
                ProgramError::UnsupportedSysvar
            };
            assert_eq!(
                execute_coordinator_fee_policy_creation(&ids.coordinator, ids, &accounts, &data)
                    .err(),
                Some(RuntimeError::Program(expected.clone()))
            );
            let dispatched = if cfg!(feature = "creation-sbf-fixture") {
                RuntimeError::Program(expected.clone())
            } else {
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
            };
            assert_eq!(
                crate::dispatch::process_coordinator(&ids.coordinator, ids, &accounts, &data),
                Err(dispatched)
            );
            let boundary = if cfg!(feature = "creation-sbf-fixture") {
                expected
            } else {
                ProgramError::Custom(CoordinatorError::InvalidInstructionData.code())
            };
            assert_eq!(
                crate::program_boundary::process_coordinator(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data
                ),
                Err(boundary.clone())
            );
            assert_eq!(
                crate::program_boundary::process_coordinator_with_genesis(
                    &ids.coordinator,
                    ids,
                    accounts[0].key,
                    &accounts,
                    &data,
                ),
                Err(boundary)
            );
            if cfg!(feature = "admin-eligibility") {
                for account in &accounts {
                    let _data = account.try_borrow_mut_data().unwrap();
                    let _lamports = account.try_borrow_mut_lamports().unwrap();
                    assert_eq!(
                        execute_coordinator_fee_policy_creation(
                            &ids.coordinator,
                            ids,
                            &accounts,
                            &data
                        )
                        .err(),
                        Some(RuntimeError::Program(ProgramError::InvalidInstructionData))
                    );
                }
            }
            assert_eq!(snapshot(&accounts), before);
            return;
        }
        let system_calls = Cell::new(0);
        let engine_calls = Cell::new(0);
        let ownership_calls = Cell::new(0);
        let event_calls = Cell::new(0);
        let rent_reads = Cell::new(0);
        let clock_reads = Cell::new(0);
        let market_system_count = plan.transfer_instructions().len() + 4;
        let failed_step = mode
            .rsplit('_')
            .next()
            .and_then(|part| part.parse::<usize>().ok());
        let mut emitted = None;
        let result = execute_coordinator_fee_policy_creation_with(
            if mode == "context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if mode == "count" {
                &mut accounts[..19]
            } else {
                &mut accounts
            },
            &data,
            (
                || {
                    rent_reads.set(rent_reads.get() + 1);
                    if mode.starts_with("sysvar_rent_balance_") {
                        **protected[failed_step.unwrap()]
                            .try_borrow_mut_lamports()
                            .unwrap() ^= 1;
                    } else if mode.starts_with("sysvar_rent_data_") {
                        protected[failed_step.unwrap()]
                            .try_borrow_mut_data()
                            .unwrap()[0] ^= 1;
                    }
                    if mode == "rent_error" {
                        Err(RuntimeError::Program(ProgramError::Custom(9501)))
                    } else {
                        Ok(rent.clone())
                    }
                },
                || {
                    clock_reads.set(clock_reads.get() + 1);
                    if mode.starts_with("sysvar_clock_balance_") {
                        **protected[failed_step.unwrap()]
                            .try_borrow_mut_lamports()
                            .unwrap() ^= 1;
                    } else if mode.starts_with("sysvar_clock_data_") {
                        protected[failed_step.unwrap()]
                            .try_borrow_mut_data()
                            .unwrap()[0] ^= 1;
                    }
                    if mode == "clock_error" {
                        return Err(RuntimeError::Program(ProgramError::Custom(9502)));
                    }
                    Ok(solana_sysvar::clock::Clock {
                        slot: 123456,
                        epoch: 41,
                        unix_timestamp: 1_800_000_001,
                        ..Default::default()
                    })
                },
            ),
            (
                |instruction, infos, seeds| {
                    let step = system_calls.get();
                    system_calls.set(step + 1);
                    assert_eq!(event_calls.get(), 0);
                    assert_eq!(ownership_calls.get(), 0);
                    if mode.starts_with("system_error_")
                        && !mode.starts_with("system_error_after_")
                        && failed_step == Some(step)
                    {
                        return Err(ProgramError::Custom(9503));
                    }
                    if mode.starts_with("system_noop_") && failed_step == Some(step) {
                        return Ok(());
                    }
                    if seeds.is_empty() {
                        simulate_transfer(instruction, infos)?;
                    } else {
                        let target = if infos[0].key == &keys[6] {
                            0
                        } else if infos[0].key == &keys[7] {
                            1
                        } else {
                            assert_eq!(infos[0].key, &keys[19]);
                            6
                        };
                        assert_eq!(
                            Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                            *infos[0].key
                        );
                        let allocate = solana_system_interface::instruction::allocate(
                            infos[0].key,
                            allocated[target].data_len() as u64,
                        );
                        if instruction == &allocate {
                            infos[0].data = allocated[target].data.clone();
                        } else {
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::assign(
                                    infos[0].key,
                                    &ids.coordinator
                                )
                            );
                            infos[0].owner = &ids.coordinator;
                        }
                    }
                    if mode.starts_with("system_error_after_") && failed_step == Some(step) {
                        return Err(ProgramError::Custom(9503));
                    }
                    Ok(())
                },
                |instruction, infos, seeds, engine_program| {
                    engine_calls.set(engine_calls.get() + 1);
                    assert_eq!(
                        (system_calls.get(), ownership_calls.get(), event_calls.get()),
                        (market_system_count, 0, 0)
                    );
                    assert_eq!(*engine_program, ids.engine);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[6]
                    );
                    if mode == "engine_error" {
                        return Err(RuntimeError::Program(ProgramError::Custom(9504)));
                    }
                    let mut engine = infos[..10].to_vec();
                    for (account, meta) in engine.iter_mut().zip(&instruction.accounts) {
                        account.is_signer = meta.is_signer;
                        account.is_writable = meta.is_writable;
                    }
                    let published =
                        crate::engine_initialization::tests::execute_draft_for_coordinator_test(
                            ids,
                            &mut engine,
                            &instruction.data,
                            &allocated[2..6],
                            41,
                        )
                        .unwrap();
                    for (info, updated) in infos.iter_mut().zip(engine) {
                        info.data = updated.data;
                        info.owner = updated.owner;
                    }
                    if mode == "engine_error_after" {
                        return Err(RuntimeError::Program(ProgramError::Custom(9504)));
                    }
                    if mode == "engine_no_return" {
                        return Ok(None);
                    }
                    if mode == "engine_target19" {
                        **protected[19].try_borrow_mut_lamports().unwrap() += 1;
                    }
                    if mode == "engine_target20" {
                        **protected[20].try_borrow_mut_lamports().unwrap() += 1;
                    }
                    let mut returned = published.encoded_return().to_vec();
                    if mode == "engine_bad_return" {
                        returned[202] ^= 1;
                    }
                    Ok(Some((ids.engine, returned)))
                },
                |instruction, infos, seeds| {
                    ownership_calls.set(ownership_calls.get() + 1);
                    assert_eq!((engine_calls.get(), event_calls.get()), (1, 0));
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[6]
                    );
                    if mode == "ownership_error" {
                        return Err(ProgramError::Custom(9505));
                    }
                    if mode == "ownership_noop" {
                        return Ok(());
                    }
                    let privileges: Vec<_> = infos
                        .iter()
                        .map(|account| (account.is_signer, account.is_writable))
                        .collect();
                    for (account, meta) in infos.iter_mut().zip(&instruction.accounts) {
                        account.is_signer = meta.is_signer;
                        account.is_writable = meta.is_writable;
                    }
                    let mut calls = 0;
                    crate::engine_initialization::initialize_engine_ownership_with(
                        &ids.engine,
                        ids,
                        &mut infos[..5],
                        &instruction.data,
                        || Ok(rent.clone()),
                        |instruction, system_infos, engine_seeds| {
                            assert_eq!(
                                Pubkey::create_program_address(engine_seeds[0], &ids.engine)
                                    .unwrap(),
                                keys[20]
                            );
                            if calls == 0 {
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::allocate(
                                        &keys[20],
                                        EngineOwnershipV1::LEN as u64
                                    )
                                );
                                system_infos[0].data = allocated[7].data.clone();
                            } else {
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::assign(
                                        &keys[20],
                                        &ids.engine
                                    )
                                );
                                system_infos[0].owner = &ids.engine;
                            }
                            calls += 1;
                            Ok(())
                        },
                    )
                    .unwrap();
                    assert_eq!(calls, 2);
                    for (account, (signer, writable)) in infos.iter_mut().zip(privileges) {
                        account.is_signer = signer;
                        account.is_writable = writable;
                    }
                    if mode == "ownership_error_after" {
                        return Err(ProgramError::Custom(9505));
                    }
                    if mode == "ownership_dirty" {
                        infos[3].try_borrow_mut_data()?[0] ^= 1;
                    }
                    Ok(())
                },
                |instruction, infos, seeds| {
                    event_calls.set(event_calls.get() + 1);
                    assert_eq!((engine_calls.get(), ownership_calls.get()), (1, 1));
                    let coordinator = crate::decode_runtime_account::<SovereignOwnershipV1>(
                        &allocated[6],
                        &keys[19],
                        &ids.coordinator,
                    )
                    .unwrap();
                    let engine = crate::decode_runtime_account::<EngineOwnershipV1>(
                        &allocated[7],
                        &keys[20],
                        &ids.engine,
                    )
                    .unwrap();
                    assert_eq!(coordinator.authority, engine.authority);
                    assert_eq!(coordinator.authority.current_owner, keys[0].to_bytes());
                    assert!(!coordinator.authority.permanently_locked);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[17]
                    );
                    let mut authority = infos[0].clone();
                    authority.is_signer = true;
                    process_fee_policy_creation_event_cpi(
                        &ids.coordinator,
                        &ids.coordinator,
                        &[authority],
                        &instruction.data,
                    )?;
                    emitted = Some(sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1::decode_cpi(&instruction.data).unwrap());
                    if mode == "event_error" {
                        return Err(RuntimeError::Program(ProgramError::Custom(9506)));
                    }
                    if mode == "event_dirty" {
                        allocated[6].try_borrow_mut_data().unwrap()[0] ^= 1;
                    }
                    if mode.starts_with("event_balance_") {
                        **protected[failed_step.unwrap()]
                            .try_borrow_mut_lamports()
                            .unwrap() ^= 1;
                    }
                    Ok(())
                },
            ),
        );
        drop(held_data);
        drop(held_lamports);
        let success = [
            "success",
            "prefunded",
            "partial",
            "self_treasury",
            "exact_funds",
            "zero_fee",
            "native",
        ]
        .contains(&mode);
        if !success {
            assert!(result.is_err(), "{mode}");
            if mode.starts_with("system_") {
                assert_eq!(system_calls.get(), failed_step.unwrap() + 1);
                assert_eq!((ownership_calls.get(), event_calls.get()), (0, 0));
                if mode.starts_with("system_error_") {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(9503)))
                    );
                }
            } else if mode.starts_with("engine_") {
                assert_eq!(
                    (engine_calls.get(), ownership_calls.get(), event_calls.get()),
                    (1, 0, 0)
                );
                assert_eq!(system_calls.get(), market_system_count);
            } else if mode.starts_with("ownership_") {
                assert_eq!(
                    (engine_calls.get(), ownership_calls.get(), event_calls.get()),
                    (1, 1, 0)
                );
            } else if mode.starts_with("event_") {
                assert_eq!(
                    (engine_calls.get(), ownership_calls.get(), event_calls.get()),
                    (1, 1, 1)
                );
            } else {
                assert_eq!(
                    (
                        system_calls.get(),
                        engine_calls.get(),
                        ownership_calls.get(),
                        event_calls.get()
                    ),
                    (0, 0, 0, 0)
                );
                if mode.starts_with("sysvar_") {
                    assert_eq!(result, Err(RuntimeError::AccountRelationship));
                    assert_eq!((rent_reads.get(), clock_reads.get()), (1, 1));
                    if mode.contains("_data_") {
                        accounts[failed_step.unwrap()]
                            .try_borrow_mut_data()
                            .unwrap()[0] ^= 1;
                    } else {
                        **accounts[failed_step.unwrap()]
                            .try_borrow_mut_lamports()
                            .unwrap() ^= 1;
                    }
                }
                assert_eq!(snapshot(&accounts), before);
                if mode == "insufficient" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                    );
                }
            }
            return;
        }
        let completed = result.unwrap();
        assert_eq!(
            (
                rent_reads.get(),
                clock_reads.get(),
                engine_calls.get(),
                ownership_calls.get(),
                event_calls.get()
            ),
            (1, 1, 1, 1, 1)
        );
        assert_eq!(
            system_calls.get(),
            market_system_count + top_ups.iter().filter(|amount| **amount != 0).count() + 2
        );
        completed
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        assert_eq!(completed.event(), &emitted.unwrap());
        let binding = crate::ownership::load_ownership_accounts(
            &ids.coordinator,
            ids,
            &[
                accounts[6].clone(),
                accounts[8].clone(),
                accounts[19].clone(),
                accounts[20].clone(),
            ],
        )
        .unwrap();
        assert_eq!(binding.coordinator(), completed.ownership().coordinator());
        assert_eq!(binding.engine(), completed.ownership().engine());
        assert_eq!(
            binding.coordinator().authority.current_owner,
            keys[0].to_bytes()
        );
        assert!(!binding.coordinator().authority.permanently_locked);
        assert_eq!(binding.coordinator().authority.ownership_revision, 0);
        assert_eq!(binding.coordinator().sale_nonce, 0);
        assert!(!binding.coordinator().offer.active);
        assert_eq!(
            accounts[0].lamports(),
            before[0].0
                - (plan.creator_balance_before() - plan.creator_balance_after())
                - top_ups.iter().sum::<u64>()
        );
        for role in [19, 20] {
            assert_eq!(
                accounts[role].lamports(),
                before[role].0 + top_ups[role - 19]
            );
        }
        assert_eq!(completed.event().source_debit, args.requested_inventory);
        assert_eq!(completed.event().header.sequence, 0);
        #[cfg(feature = "business-cleanup-fixture")]
        if mode == "success" {
            crate::business_cleanup::assert_created_boundary(ids, &accounts);
        }
        for role in 0..21 {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(completed
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .is_err());
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
        }
        completed
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
    }

    #[test]
    fn fee_policy_creation_entry_composes_real_draft_engine_through_one_event() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "success",
                "new_epoch",
                "zero_fee",
                "delegate",
                "self_treasury",
                "donations",
            ] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_{mode}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(program, withheld, None, "entry_native", true);
            }
        }
    }

    #[test]
    fn fee_policy_creation_entry_rejects_bad_wire_and_preflight_without_cpis() {
        for length in 0..274 {
            allocation_case(
                LEGACY_TOKEN_PROGRAM,
                None,
                None,
                &alloc::format!("entry_short_{length}"),
                true,
            );
        }
        for mode in [
            "frozen",
            "trailing",
            "discriminator",
            "context",
            "count",
            "id",
            "inventory",
            "minimum",
            "price",
            "counter_overflow",
            "paused",
            "rent_error",
            "clock_error",
            "insufficient",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_{mode}"),
                true,
            );
        }
        for role in 0..19 {
            for change in ["key", "owner", "writable", "executable", "hold_lamports"] {
                if change == "key" && [0, 13].contains(&role) {
                    continue;
                }
                if change == "owner" && [2, 14, 15, 16, 17, 18].contains(&role) {
                    continue;
                }
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_pre_{change}_{role}"),
                    true,
                );
            }
        }
        for role in (0..14).chain(core::iter::once(17)) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_pre_hold_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_creation_entry_stops_at_each_failed_or_noop_system_cpi() {
        for step in 0..11 {
            for kind in ["system_error", "system_noop"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_{kind}_{step}"),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_creation_entry_rejects_engine_commit_and_event_failures() {
        for mode in [
            "engine_error",
            "engine_error_after",
            "engine_missing",
            "engine_stale",
            "engine_producer",
            "engine_return",
            "engine_epoch",
            "engine_drift",
            "commit_borrow",
            "event_error",
            "event_drift",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_{mode}"),
                true,
            );
        }
    }

    fn coordinator_creation_entry_case(
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        frozen_data: &[u8],
        mode: &str,
    ) {
        use core::cell::Cell;
        use sovereign_protocol_abi::instructions::{
            CoordinatorFeePolicyCreateInstruction, CoordinatorInstruction,
        };
        let plan = prepare_fee_policy_creation_funding_with(
            &ids.coordinator,
            ids,
            original,
            frozen_data,
            || Ok(Rent::default()),
        )
        .unwrap();
        let transfers = plan.transfer_instructions();
        let keys: Vec<_> = original.iter().map(|account| *account.key).collect();
        let owners: Vec<_> = original.iter().map(|account| *account.owner).collect();
        let mut balances: Vec<_> = original.iter().map(AccountInfo::lamports).collect();
        let mut storage: Vec<_> = original
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        let mut target_bytes: Vec<_> = plan
            .accounts()
            .iter()
            .map(|target| alloc::vec![0; target.data_len])
            .collect();
        let mut target_balances = [0; 6];
        let targets: Vec<_> = keys[6..12]
            .iter()
            .zip(&mut target_bytes)
            .zip(&mut target_balances)
            .enumerate()
            .map(|(index, ((key, bytes), balance))| {
                AccountInfo::new(
                    key,
                    false,
                    true,
                    balance,
                    bytes,
                    if index < 2 {
                        &ids.coordinator
                    } else {
                        &ids.engine
                    },
                    false,
                    0,
                )
            })
            .collect();
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut storage)
            .enumerate()
            .map(|(index, (((key, owner), balance), bytes))| {
                AccountInfo::new(
                    key,
                    original[index].is_signer,
                    original[index].is_writable,
                    balance,
                    bytes,
                    owner,
                    original[index].executable,
                    0,
                )
            })
            .collect();
        if keys[0] == keys[2] {
            accounts[2] = accounts[0].clone();
        }
        let CoordinatorInstruction::CreateSovereign { mut args } =
            CoordinatorInstruction::decode(frozen_data).unwrap()
        else {
            unreachable!()
        };
        let original_counter = args.expected_sovereign_id;
        match mode {
            "id" => args.expected_sovereign_id += 1,
            "inventory" => args.requested_inventory = 0,
            "minimum" => args.min_initial_inventory_received = 0,
            "price" => args.base_price = 0,
            "counter_overflow" => {
                args.expected_sovereign_id = u64::MAX;
                update_protocol(&accounts, ids, |state| state.sovereign_counter = u64::MAX);
            }
            "paused" => update_protocol(&accounts, ids, |state| state.globally_paused = true),
            "insufficient" => **accounts[0].try_borrow_mut_lamports().unwrap() = 0,
            _ => {}
        }
        if mode == "ownership_insufficient" {
            **accounts[0].try_borrow_mut_lamports().unwrap() = plan.required_creator_balance()
                + Rent::default().minimum_balance(205)
                + Rent::default().minimum_balance(147)
                - 1;
        }
        let mut data = CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
            args: args.clone(),
        }
        .encode()
        .unwrap();
        if let Some(length) = mode.strip_prefix("short_") {
            data.truncate(length.parse().unwrap());
        }
        if mode == "frozen" {
            data = frozen_data.to_vec();
        }
        if mode == "trailing" {
            data.push(0);
        }
        if mode == "discriminator" {
            data[0] ^= 1;
        }
        let role = mode
            .strip_prefix("pre_")
            .map(|suffix| change_creation_role(&mut accounts, suffix))
            .unwrap_or(0);
        let protocol_info = accounts[1].clone();
        let before = snapshot(&accounts);
        let borrowed = accounts[role].clone();
        let held_data = if mode.starts_with("pre_hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if mode.starts_with("pre_hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let mut held_commit = None;
        let rent_reads = Cell::new(0);
        let clock_reads = Cell::new(0);
        let system_calls = Cell::new(0);
        let allocation_calls = Cell::new(0);
        let engine_calls = Cell::new(0);
        let event_calls = Cell::new(0);
        let epoch = if mode == "new_epoch" { 42 } else { 41 };
        let failed_step = mode
            .rsplit('_')
            .next()
            .and_then(|value| value.parse::<usize>().ok());
        let mut emitted = None;
        let result = execute_coordinator_fee_policy_market_creation_with(
            if mode == "context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if mode == "count" {
                &mut accounts[..18]
            } else {
                &mut accounts
            },
            &data,
            (
                || {
                    rent_reads.set(rent_reads.get() + 1);
                    if mode == "rent_error" {
                        Err(RuntimeError::Program(ProgramError::Custom(8001)))
                    } else {
                        Ok(Rent::default())
                    }
                },
                || {
                    clock_reads.set(clock_reads.get() + 1);
                    if mode == "clock_error" {
                        Err(RuntimeError::Program(ProgramError::Custom(8002)))
                    } else {
                        Ok(solana_sysvar::clock::Clock {
                            slot: 123456,
                            epoch,
                            unix_timestamp: 1_800_000_001,
                            ..Default::default()
                        })
                    }
                },
            ),
            (
                |instruction, infos, seeds| {
                    let step = system_calls.get();
                    system_calls.set(step + 1);
                    assert_eq!((engine_calls.get(), event_calls.get()), (0, 0));
                    if mode.starts_with("system_error_") && failed_step == Some(step) {
                        return Err(ProgramError::Custom(8003));
                    }
                    if mode.starts_with("system_noop_") && failed_step == Some(step) {
                        return Ok(());
                    }
                    if seeds.is_empty() {
                        assert_eq!(instruction, &transfers[step]);
                        simulate_transfer(instruction, infos)?;
                    } else {
                        let allocation = allocation_calls.get();
                        allocation_calls.set(allocation + 1);
                        let target = allocation / 2;
                        assert_eq!(infos.len(), 2);
                        assert_eq!(seeds.len(), 1);
                        assert_eq!(
                            Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                            keys[6 + target]
                        );
                        if allocation.is_multiple_of(2) {
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::allocate(
                                    &keys[6 + target],
                                    plan.accounts()[target].data_len as u64
                                )
                            );
                            infos[0].data = targets[target].data.clone();
                        } else {
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::assign(
                                    &keys[6 + target],
                                    &ids.coordinator
                                )
                            );
                            infos[0].owner = &ids.coordinator;
                        }
                    }
                    Ok(())
                },
                |instruction, infos, seeds, engine_program| {
                    engine_calls.set(engine_calls.get() + 1);
                    assert_eq!(system_calls.get(), transfers.len() + 4);
                    assert_eq!(allocation_calls.get(), 4);
                    assert_eq!(event_calls.get(), 0);
                    assert_eq!(*engine_program, ids.engine);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[6]
                    );
                    let mut engine = infos[..10].to_vec();
                    for (account, meta) in engine.iter_mut().zip(&instruction.accounts) {
                        account.is_signer = meta.is_signer;
                        account.is_writable = meta.is_writable;
                    }
                    let mut backend = CreationCpi {
                        execute: || {
                            if mode == "engine_error" {
                                return Err(ProgramError::Custom(8004));
                            }
                            let published = crate::engine_initialization::tests::execute_draft_for_coordinator_test(ids, &mut engine, &instruction.data, &targets[2..], if mode == "engine_epoch" { 42 } else { epoch });
                            if mode == "engine_epoch" {
                                assert_eq!(published, Err(RuntimeError::TransferFeeQuoteStale));
                                return Err(ProgramError::Custom(8004));
                            }
                            let published = published.unwrap();
                            if mode == "engine_error_after" {
                                return Err(ProgramError::Custom(8004));
                            }
                            if mode == "engine_missing" {
                                return Ok(None);
                            }
                            if mode == "engine_drift" {
                                protocol_info.try_borrow_mut_data()?[8] ^= 1;
                            }
                            let mut bytes = published.encoded_return().to_vec();
                            if mode == "engine_return" {
                                bytes[202] ^= 1;
                            }
                            Ok(Some((
                                if mode == "engine_producer" {
                                    ids.coordinator
                                } else {
                                    ids.engine
                                },
                                bytes,
                            )))
                        },
                        coordinator: ids.coordinator,
                        returned: None,
                        calls: Vec::new(),
                        retain: mode == "engine_stale",
                    };
                    let captured = crate::cpi::invoke_fee_policy_initialization_with(
                        &mut backend,
                        instruction,
                        infos,
                        seeds,
                        engine_program,
                    );
                    assert_eq!(
                        backend.calls,
                        if captured.is_err() {
                            alloc::vec!["sentinel", "invoke"]
                        } else {
                            alloc::vec!["sentinel", "invoke", "read"]
                        }
                    );
                    for (info, updated) in infos.iter_mut().zip(engine) {
                        info.data = updated.data;
                        info.owner = updated.owner;
                    }
                    if mode == "commit_borrow" {
                        held_commit = Some(targets[1].try_borrow_data().unwrap());
                    }
                    captured
                },
                |instruction, infos, seeds| {
                    event_calls.set(event_calls.get() + 1);
                    assert_eq!(engine_calls.get(), 1);
                    assert_eq!(instruction.program_id, ids.coordinator);
                    assert_eq!(infos.len(), 2);
                    assert_eq!(
                        instruction.accounts,
                        alloc::vec![solana_instruction::AccountMeta::new_readonly(
                            keys[17], true
                        )]
                    );
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[17]
                    );
                    let mut authority = infos[0].clone();
                    authority.is_signer = true;
                    process_fee_policy_creation_event_cpi(
                        &ids.coordinator,
                        &ids.coordinator,
                        &[authority],
                        &instruction.data,
                    )?;
                    emitted = Some(sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1::decode_cpi(&instruction.data).unwrap());
                    if mode == "event_error" {
                        return Err(RuntimeError::Program(ProgramError::Custom(8005)));
                    }
                    if mode == "event_drift" {
                        protocol_info.try_borrow_mut_data().unwrap()[8] ^= 1;
                    }
                    Ok(())
                },
            ),
        );
        drop(held_commit);
        drop(held_data);
        drop(held_lamports);
        let success = [
            "success",
            "new_epoch",
            "zero_fee",
            "delegate",
            "self_treasury",
            "donations",
            "native",
        ]
        .contains(&mode)
            || mode.starts_with("ownership_");
        if !success {
            assert!(result.is_err(), "{mode}");
            if mode.starts_with("system_") {
                assert_eq!(system_calls.get(), failed_step.unwrap() + 1);
                assert_eq!((engine_calls.get(), event_calls.get()), (0, 0));
                if mode.starts_with("system_error_") {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(8003)))
                    );
                }
            } else if mode.starts_with("engine_") || mode == "commit_borrow" {
                assert_eq!((engine_calls.get(), event_calls.get()), (1, 0));
                if mode.starts_with("engine_error") || mode == "engine_epoch" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(8004)))
                    );
                }
                if mode == "commit_borrow" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    assert_eq!(
                        &**accounts[1].try_borrow_data().unwrap(),
                        before[1].1.as_slice()
                    );
                    assert!(accounts[6]
                        .try_borrow_data()
                        .unwrap()
                        .iter()
                        .all(|byte| *byte == 0));
                    assert!(accounts[7]
                        .try_borrow_data()
                        .unwrap()
                        .iter()
                        .all(|byte| *byte == 0));
                }
            } else if mode.starts_with("event_") {
                assert_eq!((engine_calls.get(), event_calls.get()), (1, 1));
                assert!(emitted.is_some());
                if mode == "event_error" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(8005)))
                    );
                }
                assert_eq!(
                    crate::decode_runtime_account::<SovereignV2>(
                        &accounts[6],
                        accounts[6].key,
                        &ids.coordinator
                    )
                    .unwrap()
                    .sovereign_id,
                    original_counter
                );
            } else {
                assert_eq!(
                    (system_calls.get(), engine_calls.get(), event_calls.get()),
                    (0, 0, 0)
                );
                assert_eq!(snapshot(&accounts), before);
                if mode.starts_with("short_")
                    || [
                        "frozen",
                        "trailing",
                        "discriminator",
                        "context",
                        "count",
                        "id",
                        "inventory",
                        "minimum",
                        "price",
                        "counter_overflow",
                        "paused",
                    ]
                    .contains(&mode)
                {
                    assert_eq!((rent_reads.get(), clock_reads.get()), (0, 0));
                }
                if mode == "rent_error" {
                    assert_eq!((rent_reads.get(), clock_reads.get()), (1, 0));
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(8001)))
                    );
                }
                if mode == "clock_error" {
                    assert_eq!((rent_reads.get(), clock_reads.get()), (1, 1));
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(8002)))
                    );
                }
            }
            return;
        }
        let completed = result.unwrap();
        assert_eq!(
            (
                rent_reads.get(),
                clock_reads.get(),
                system_calls.get(),
                allocation_calls.get(),
                engine_calls.get(),
                event_calls.get()
            ),
            (1, 1, transfers.len() + 4, 4, 1, 1)
        );
        assert_eq!(completed.event(), &emitted.unwrap());
        completed
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        if let Some(ownership_mode) = mode.strip_prefix("ownership_") {
            ownership_initialization_case(completed, &accounts, ids, ownership_mode);
            return;
        }
        let sovereign: SovereignV2 =
            crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.coordinator).unwrap();
        let pool: EnginePoolV2 =
            crate::decode_runtime_account(&accounts[8], accounts[8].key, &ids.engine).unwrap();
        let protocol: ProtocolState =
            crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator).unwrap();
        assert_eq!(completed.committed().sovereign(), &sovereign);
        assert_eq!(protocol.sovereign_counter, original_counter + 1);
        assert_eq!(
            protocol.protocol_event_sequence,
            plan.creation().token().protocol().protocol_event_sequence
        );
        assert_eq!(
            (
                sovereign.sovereign_id,
                sovereign.event_sequence,
                sovereign.created_at
            ),
            (original_counter, 0, 1_800_000_001)
        );
        assert_eq!(
            (
                completed.event().header.slot,
                completed.event().header.unix_timestamp,
                completed.event().header.sequence
            ),
            (123456, sovereign.created_at, 0)
        );
        assert_eq!(sovereign.fee_policy, pool.fee_policy);
        assert_eq!(
            sovereign.initial_spendable_inventory,
            completed.event().source_debit - completed.event().creation_transfer_fee
        );
        assert_eq!(completed.event().source_debit, args.requested_inventory);
        assert_eq!(
            completed.event().min_initial_inventory_received,
            args.min_initial_inventory_received
        );
        assert_eq!(completed.event().base_price, args.base_price);
        assert_eq!(accounts[0].lamports(), plan.creator_balance_after());
        assert_eq!(accounts[2].lamports(), plan.treasury_balance_after());
        if mode == "native" {
            assert_eq!(
                completed.event().actual_spendable_token_vault_balance,
                sovereign.initial_spendable_inventory + 333
            );
        }
        if mode == "donations" {
            assert_eq!(accounts[7].lamports(), u64::MAX);
        }
        for role in [3, 4, 5, 12, 14, 15, 16, 17, 18] {
            assert_eq!(
                &**accounts[role].try_borrow_data().unwrap(),
                before[role].1.as_slice()
            );
            assert_eq!(accounts[role].lamports(), before[role].0);
        }
    }

    #[test]
    fn ownership_initialization_plans_fresh_records_and_funds_only_shortfalls() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "success",
                "prefunded",
                "partial",
                "zero_rent",
                "zero_fee",
                "self_treasury",
            ] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_ownership_{mode}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(program, withheld, None, "entry_ownership_native", true);
            }
        }
    }

    #[test]
    fn ownership_initialization_rejects_stale_receipts_and_occupied_targets() {
        for mode in [
            "pre_context",
            "pre_count",
            "pre_ids",
            "occupied19",
            "occupied20",
            "alias",
            "rent_error",
            "overflow",
            "insufficient",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_{mode}"),
                true,
            );
        }
        for role in 0..21 {
            for change in [
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "balance",
                "hold_lamports",
            ] {
                if role >= 19 && change == "balance" {
                    continue;
                }
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_pre_{change}_{role}"),
                    true,
                );
            }
        }
        for role in (0..14).chain([17, 19, 20]) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_pre_hold_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn ownership_initialization_funding_rechecks_inputs_before_any_cpi() {
        for mode in [
            "fund_pre_context",
            "fund_pre_count",
            "fund_pre_ids",
            "fund_rent_error",
            "fund_rent_higher",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_{mode}"),
                true,
            );
        }
        for role in 0..21 {
            for change in [
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "balance",
                "hold_lamports",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_fund_pre_{change}_{role}"),
                    true,
                );
            }
        }
        for role in (0..14).chain([17, 19, 20]) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_fund_pre_hold_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn ownership_initialization_funding_stops_on_each_failure_or_drift() {
        for step in 0..2 {
            for kind in ["error", "error_after", "noop"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_fund_{kind}_{step}"),
                    true,
                );
            }
        }
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_fund_post_balance_{role}"),
                true,
            );
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            for stage in ["pre", "fund_pre", "fund_post"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_{stage}_data_{role}"),
                    true,
                );
            }
        }
        allocation_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            None,
            "entry_ownership_fund_post_borrow",
            true,
        );
    }

    fn ownership_initialization_case(
        completed: CompletedFeePolicyCreation,
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        mode: &str,
    ) {
        use sovereign_protocol_abi::{
            accounts::{EngineOwnershipV1, SovereignOwnershipV1},
            pda::OwnershipPda,
        };
        let creator = completed.committed().sovereign().creator;
        let sovereign = original[6].key.to_bytes();
        let engine_pool = original[8].key.to_bytes();
        let coordinator_pda = OwnershipPda::Coordinator {
            sovereign: &sovereign,
        }
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
        let engine_pda = OwnershipPda::Engine {
            engine_pool: &engine_pool,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let mut keys: Vec<_> = original.iter().map(|account| *account.key).collect();
        keys.extend([
            Pubkey::new_from_array(coordinator_pda.address),
            Pubkey::new_from_array(engine_pda.address),
        ]);
        let mut owners: Vec<_> = original.iter().map(|account| *account.owner).collect();
        owners.extend([solana_system_interface::program::ID; 2]);
        let mut balances: Vec<_> = original.iter().map(AccountInfo::lamports).collect();
        let minimums = [
            Rent::default().minimum_balance(SovereignOwnershipV1::LEN),
            Rent::default().minimum_balance(EngineOwnershipV1::LEN),
        ];
        balances.extend(match mode {
            "prefunded" | "allocate_prefunded" | "compose_prefunded" => {
                [minimums[0] + 99, u64::MAX]
            }
            "partial" | "allocate_partial" | "compose_partial" => [minimums[0] / 2, minimums[1]],
            _ => [0, 0],
        });
        let mut bytes: Vec<_> = original
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        bytes.extend([Vec::new(), Vec::new()]);
        if mode == "occupied19" {
            bytes[19].push(1);
        }
        if mode == "occupied20" {
            bytes[20].push(1);
        }
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut bytes)
            .enumerate()
            .map(|(role, (((key, owner), balance), data))| {
                AccountInfo::new(
                    key,
                    role < 19 && original[role].is_signer,
                    role >= 19 || original[role].is_writable,
                    balance,
                    data,
                    owner,
                    role < 19 && original[role].executable,
                    0,
                )
            })
            .collect();
        if keys[0] == keys[2] {
            accounts[2] = accounts[0].clone();
        }
        if mode == "alias" {
            accounts[20] = accounts[19].clone();
        }
        if let Some(composition_mode) = mode.strip_prefix("compose_") {
            ownership_completion_case(completed, &accounts, ids, composition_mode);
            return;
        }
        let role = mode
            .strip_prefix("pre_")
            .map(|suffix| change_creation_role(&mut accounts, suffix))
            .unwrap_or(0);
        let before = snapshot(&accounts);
        let borrowed = accounts[role].clone();
        let held_data = if mode.starts_with("pre_hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if mode.starts_with("pre_hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let mut rent = Rent::default();
        if mode == "zero_rent" || mode == "allocate_zero_rent" {
            rent.lamports_per_byte_year = 0;
            rent.exemption_threshold = 0.0;
        }
        if mode == "overflow" {
            rent.lamports_per_byte_year = 1;
            rent.exemption_threshold = f64::MAX;
        }
        let mut used_ids = *ids;
        if mode == "pre_ids" {
            used_ids.engine = ids.coordinator;
        }
        let original = &completed.committed.invoked.verified.prepared;
        let snapshot_storage = (
            original.allocated.expected.as_ptr(),
            original.allocated.expected.capacity(),
        );
        let state_storage = original.state.as_ref() as *const _;
        let funding_storage = (
            original.allocated.funded.plan.inner.accounts.as_ptr(),
            original.allocated.funded.plan.inner.accounts.capacity(),
        );
        let account_storage: Vec<_> = original
            .allocated
            .expected
            .iter()
            .enumerate()
            .map(|(role, snapshot)| {
                original
                    .expected
                    .accounts
                    .iter()
                    .find(|(index, _)| *index == role)
                    .map(|(_, account)| account)
                    .unwrap_or(&snapshot.account)
                    .data
                    .as_ref()
                    .map(|bytes| (bytes.as_ptr(), bytes.capacity()))
            })
            .collect();
        let mut rent_reads = 0;
        let prepared = completed.prepare_ownership_initialization_with(
            if mode == "pre_context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            &used_ids,
            if mode == "pre_count" {
                &accounts[..20]
            } else {
                &accounts
            },
            || {
                rent_reads += 1;
                if mode == "rent_error" {
                    Err(RuntimeError::Program(ProgramError::Custom(9001)))
                } else {
                    Ok(rent.clone())
                }
            },
        );
        drop(held_data);
        drop(held_lamports);
        assert_eq!(snapshot(&accounts), before);
        if mode.starts_with("pre_")
            || [
                "occupied19",
                "occupied20",
                "alias",
                "rent_error",
                "overflow",
                "insufficient",
            ]
            .contains(&mode)
        {
            assert!(prepared.is_err(), "{mode}");
            assert_eq!(
                rent_reads,
                usize::from(["rent_error", "overflow", "insufficient"].contains(&mode))
            );
            if mode == "insufficient" {
                assert_eq!(
                    prepared,
                    Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                );
            }
            if mode == "overflow" {
                assert_eq!(
                    prepared,
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::ArithmeticOverflow
                    ))
                );
            }
            if mode == "rent_error" {
                assert_eq!(
                    prepared,
                    Err(RuntimeError::Program(ProgramError::Custom(9001)))
                );
            }
            return;
        }
        let prepared = prepared.unwrap();
        assert_eq!(prepared.expected.len(), 19);
        assert_eq!(prepared.expected_ownership.len(), 2);
        assert_eq!(
            (prepared.expected.as_ptr(), prepared.expected.capacity()),
            snapshot_storage
        );
        assert_eq!(prepared.state.as_ref() as *const _, state_storage);
        assert_eq!(prepared.funding.len(), 2);
        assert_eq!(
            (prepared.funding.as_ptr(), prepared.funding.capacity()),
            funding_storage
        );
        for (snapshot, storage) in prepared.expected.iter().zip(account_storage) {
            assert_eq!(
                snapshot
                    .account
                    .data
                    .as_ref()
                    .map(|bytes| (bytes.as_ptr(), bytes.capacity())),
                storage
            );
        }
        assert!(prepared.expected[9].account.data.is_none());
        if mode == "success" {
            for offset in 0..accounts[9].data_len() {
                accounts[9].try_borrow_mut_data().unwrap()[offset] ^= 1;
                assert!(prepared
                    .verify_current_accounts(&ids.coordinator, ids, &accounts)
                    .is_err());
                accounts[9].try_borrow_mut_data().unwrap()[offset] ^= 1;
            }
            prepared
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .unwrap();
        }
        assert_eq!(rent_reads, 1);
        assert_eq!(
            prepared.coordinator().authority,
            prepared.engine().authority
        );
        let authority = &prepared.coordinator().authority;
        assert_eq!(
            (
                authority.sovereign,
                authority.engine_pool,
                authority.original_creator,
                authority.current_owner,
                authority.permanently_locked,
                authority.ownership_revision
            ),
            (sovereign, engine_pool, creator, creator, false, 0)
        );
        assert_eq!(
            (
                prepared.coordinator().account_version,
                prepared.coordinator().bump,
                prepared.engine().account_version,
                prepared.engine().bump
            ),
            (1, coordinator_pda.bump, 1, engine_pda.bump)
        );
        assert_eq!(prepared.coordinator().sale_nonce, 0);
        let offer = &prepared.coordinator().offer;
        assert_eq!(
            (
                offer.active,
                offer.price_lamports,
                offer.expires_at_slot,
                offer.designated_buyer.present,
                offer.designated_buyer.key
            ),
            (false, 0, 0, false, [0; 32])
        );
        assert_eq!(
            prepared.funding()[0].data_len,
            encode_account(prepared.coordinator()).unwrap().len()
        );
        assert_eq!(
            prepared.funding()[1].data_len,
            encode_account(prepared.engine()).unwrap().len()
        );
        let expected_after: Vec<_> = prepared
            .funding()
            .iter()
            .map(|target| target.balance_after)
            .collect();
        let top_ups: Vec<_> = prepared
            .funding()
            .iter()
            .map(|target| target.top_up)
            .collect();
        let creator_after = prepared.creator_balance_after();
        assert_eq!(prepared.total_top_up(), top_ups.iter().sum::<u64>());
        assert_eq!(creator_after, before[0].0 - prepared.total_top_up());
        for (index, target) in prepared.funding().iter().enumerate() {
            assert_eq!(
                (target.address, target.owner, target.data_len),
                (
                    keys[index + 19],
                    [ids.coordinator, ids.engine][index],
                    [205, 147][index]
                )
            );
            assert_eq!(
                target.balance_after,
                target
                    .balance_before
                    .max(rent.minimum_balance(target.data_len).max(1))
            );
        }
        if mode == "prefunded" {
            assert_eq!(prepared.total_top_up(), 0);
        }
        if mode == "zero_rent" {
            assert_eq!(prepared.total_top_up(), 2);
        }
        let role = mode
            .strip_prefix("fund_pre_")
            .map(|suffix| change_creation_role(&mut accounts, suffix))
            .unwrap_or(0);
        let before_fund = snapshot(&accounts);
        let borrowed = accounts[role].clone();
        let held_data = if mode.starts_with("fund_pre_hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if mode.starts_with("fund_pre_hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let protected = accounts[1].clone();
        let mut held_after = None;
        let mut calls = 0;
        let mut fund_rent_reads = 0;
        if mode == "fund_pre_ids" {
            used_ids.engine = ids.coordinator;
        }
        let failure = mode
            .rsplit('_')
            .next()
            .and_then(|number| number.parse::<usize>().ok());
        let transfer_targets: Vec<_> = (0..2).filter(|index| top_ups[*index] != 0).collect();
        let result = prepared.fund_with(
            if mode == "fund_pre_context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            &used_ids,
            if mode == "fund_pre_count" {
                &accounts[..20]
            } else {
                &accounts
            },
            || {
                fund_rent_reads += 1;
                if mode == "fund_rent_error" {
                    return Err(RuntimeError::Program(ProgramError::Custom(9002)));
                }
                let mut current = rent.clone();
                if mode == "fund_rent_higher" {
                    current.exemption_threshold *= 2.0;
                }
                Ok(current)
            },
            |instruction, infos| {
                let step = calls;
                calls += 1;
                let index = transfer_targets[step];
                assert_eq!(
                    instruction,
                    &solana_system_interface::instruction::transfer(
                        &keys[0],
                        &keys[index + 19],
                        top_ups[index]
                    )
                );
                assert_eq!(infos.len(), 3);
                assert_eq!(
                    (infos[0].key, infos[1].key, infos[2].key),
                    (&keys[0], &keys[index + 19], &keys[16])
                );
                if mode.starts_with("fund_error_")
                    && !mode.starts_with("fund_error_after_")
                    && failure == Some(step)
                {
                    return Err(ProgramError::Custom(9003));
                }
                if mode.starts_with("fund_noop_") && failure == Some(step) {
                    return Ok(());
                }
                simulate_transfer(instruction, infos)?;
                if mode.starts_with("fund_error_after_") && failure == Some(step) {
                    return Err(ProgramError::Custom(9003));
                }
                if step == 0 {
                    if mode.starts_with("fund_post_balance_") {
                        **accounts[failure.unwrap()].try_borrow_mut_lamports()? ^= 1;
                    }
                    if mode.starts_with("fund_post_data_") {
                        accounts[failure.unwrap()].try_borrow_mut_data()?[0] ^= 1;
                    }
                    if mode == "fund_post_borrow" {
                        held_after = Some(protected.try_borrow_mut_data()?);
                    }
                }
                Ok(())
            },
        );
        drop(held_after);
        drop(held_data);
        drop(held_lamports);
        if mode.starts_with("fund_pre_") || mode.starts_with("fund_rent_") {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 0);
            assert_eq!(fund_rent_reads, usize::from(mode.starts_with("fund_rent_")));
            assert_eq!(snapshot(&accounts), before_fund);
            return;
        }
        if mode.starts_with("fund_error_")
            || mode.starts_with("fund_noop_")
            || mode.starts_with("fund_post_")
        {
            assert!(result.is_err(), "{mode}");
            assert_eq!(
                calls,
                if mode.starts_with("fund_post_") {
                    1
                } else {
                    failure.unwrap() + 1
                }
            );
            if mode.starts_with("fund_error_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(9003)))
                );
            }
            if mode == "fund_post_borrow" {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            return;
        }
        let funded = result.unwrap();
        assert_eq!((fund_rent_reads, calls), (1, transfer_targets.len()));
        funded
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        if let Some(allocation_mode) = mode.strip_prefix("allocate_") {
            coordinator_ownership_allocation_case(funded, &accounts, ids, &rent, allocation_mode);
            return;
        }
        assert_eq!(accounts[0].lamports(), creator_after);
        for (role, account) in accounts.iter().enumerate() {
            assert_eq!(
                &**account.try_borrow_data().unwrap(),
                before[role].1.as_slice()
            );
            let expected_balance = if *account.key == keys[0] {
                creator_after
            } else if role >= 19 {
                expected_after[role - 19]
            } else {
                before[role].0
            };
            assert_eq!(account.lamports(), expected_balance);
        }
        for role in [19, 20] {
            assert_eq!(accounts[role].owner, &solana_system_interface::program::ID);
            assert!(accounts[role].data_is_empty());
        }
        for role in 0..21 {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(funded
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .is_err());
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
        }
        funded
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
    }

    #[test]
    fn ownership_completion_composes_unlocked_records_for_supported_tokens() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "success",
                "prefunded",
                "partial",
                "self_treasury",
                "zero_fee",
            ] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_ownership_compose_{mode}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(
                    program,
                    withheld,
                    None,
                    "entry_ownership_compose_native",
                    true,
                );
            }
        }
    }

    #[test]
    fn ownership_completion_stops_on_failed_or_noop_system_cpis() {
        for step in 0..4 {
            for failure in ["system_error", "system_error_after", "system_noop"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_compose_{failure}_{step}"),
                    true,
                );
            }
        }
    }

    #[test]
    fn ownership_completion_rejects_engine_failures_and_protected_drift() {
        for mode in [
            "rent_error",
            "engine_error",
            "engine_noop",
            "engine_error_after",
            "engine_dirty_coordinator",
            "engine_dirty_engine",
            "engine_commit_borrow",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_compose_{mode}"),
                true,
            );
        }
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_compose_engine_balance_{role}"),
                true,
            );
        }
    }

    fn ownership_completion_case(
        completed: CompletedFeePolicyCreation,
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        mode: &str,
    ) {
        let keys: Vec<_> = original.iter().map(|account| *account.key).collect();
        let owners: Vec<_> = original.iter().map(|account| *account.owner).collect();
        let mut balances: Vec<_> = original.iter().map(AccountInfo::lamports).collect();
        let mut storage: Vec<_> = original
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        let mut allocated_bytes = [alloc::vec![0; 205], alloc::vec![0; 147]];
        let mut allocated_balances = [0; 2];
        let allocated: Vec<_> = keys[19..]
            .iter()
            .zip(&mut allocated_bytes)
            .zip(&mut allocated_balances)
            .enumerate()
            .map(|(index, ((key, bytes), balance))| {
                AccountInfo::new(
                    key,
                    false,
                    true,
                    balance,
                    bytes,
                    if index == 0 {
                        &ids.coordinator
                    } else {
                        &ids.engine
                    },
                    false,
                    0,
                )
            })
            .collect();
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut storage)
            .enumerate()
            .map(|(role, (((key, owner), balance), bytes))| {
                AccountInfo::new(
                    key,
                    original[role].is_signer,
                    original[role].is_writable,
                    balance,
                    bytes,
                    owner,
                    original[role].executable,
                    0,
                )
            })
            .collect();
        if keys[0] == keys[2] {
            accounts[2] = accounts[0].clone();
        }
        let rent = Rent::default();
        let before = snapshot(&accounts);
        let top_ups = [205, 147].map(|length| rent.minimum_balance(length).max(1));
        let top_ups: Vec<_> = top_ups
            .iter()
            .enumerate()
            .map(|(index, minimum)| minimum.saturating_sub(before[index + 19].0))
            .collect();
        let transfer_count = top_ups.iter().filter(|amount| **amount != 0).count();
        let protected = accounts.clone();
        let mut held_commit = None;
        let mut rent_reads = 0;
        let mut system_calls = 0;
        let mut allocation_calls = 0;
        let mut engine_calls = 0;
        let failed_step = mode
            .rsplit('_')
            .next()
            .and_then(|part| part.parse::<usize>().ok());
        let result = completed.initialize_ownership_with(
            &ids.coordinator,
            ids,
            &mut accounts,
            || {
                rent_reads += 1;
                if mode == "rent_error" {
                    return Err(RuntimeError::Program(ProgramError::Custom(9403)));
                }
                Ok(rent.clone())
            },
            |instruction, infos, seeds| {
                let step = system_calls;
                system_calls += 1;
                if mode.starts_with("system_error_")
                    && !mode.starts_with("system_error_after_")
                    && failed_step == Some(step)
                {
                    return Err(ProgramError::Custom(9401));
                }
                if mode.starts_with("system_noop_") && failed_step == Some(step) {
                    return Ok(());
                }
                if seeds.is_empty() {
                    simulate_transfer(instruction, infos)?;
                } else {
                    assert_eq!(infos.len(), 2);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                        keys[19]
                    );
                    if allocation_calls == 0 {
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::allocate(&keys[19], 205)
                        );
                        infos[0].data = allocated[0].data.clone();
                    } else {
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::assign(
                                &keys[19],
                                &ids.coordinator
                            )
                        );
                        infos[0].owner = &ids.coordinator;
                    }
                    allocation_calls += 1;
                }
                if mode.starts_with("system_error_after_") && failed_step == Some(step) {
                    return Err(ProgramError::Custom(9401));
                }
                Ok(())
            },
            |instruction, infos, seeds| {
                engine_calls += 1;
                assert_eq!(instruction.program_id, ids.engine);
                assert_eq!(infos.len(), 6);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    keys[6]
                );
                if mode == "engine_error" {
                    return Err(ProgramError::Custom(9402));
                }
                if mode == "engine_noop" {
                    return Ok(());
                }
                let privileges: Vec<_> = infos
                    .iter()
                    .map(|account| (account.is_signer, account.is_writable))
                    .collect();
                for (account, meta) in infos.iter_mut().zip(&instruction.accounts) {
                    account.is_signer = meta.is_signer;
                    account.is_writable = meta.is_writable;
                }
                let mut engine_system_calls = 0;
                crate::engine_initialization::initialize_engine_ownership_with(
                    &ids.engine,
                    ids,
                    &mut infos[..5],
                    &instruction.data,
                    || Ok(rent.clone()),
                    |instruction, system_infos, engine_seeds| {
                        assert_eq!(
                            Pubkey::create_program_address(engine_seeds[0], &ids.engine).unwrap(),
                            keys[20]
                        );
                        if engine_system_calls == 0 {
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::allocate(&keys[20], 147)
                            );
                            system_infos[0].data = allocated[1].data.clone();
                        } else {
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::assign(
                                    &keys[20],
                                    &ids.engine
                                )
                            );
                            system_infos[0].owner = &ids.engine;
                        }
                        engine_system_calls += 1;
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(engine_system_calls, 2);
                for (account, (signer, writable)) in infos.iter_mut().zip(privileges) {
                    account.is_signer = signer;
                    account.is_writable = writable;
                }
                match mode {
                    "engine_error_after" => return Err(ProgramError::Custom(9402)),
                    "engine_dirty_coordinator" => infos[2].try_borrow_mut_data()?[0] ^= 1,
                    "engine_dirty_engine" => infos[3].try_borrow_mut_data()?[0] ^= 1,
                    "engine_commit_borrow" => {
                        held_commit = Some(allocated[0].try_borrow_mut_data()?)
                    }
                    _ => {}
                }
                if mode.starts_with("engine_balance_") {
                    **protected[failed_step.unwrap()].try_borrow_mut_lamports()? ^= 1;
                }
                Ok(())
            },
        );
        drop(held_commit);
        assert_eq!(rent_reads, 1);
        if mode == "rent_error" {
            assert_eq!(
                result,
                Err(RuntimeError::Program(ProgramError::Custom(9403)))
            );
            assert_eq!((system_calls, engine_calls), (0, 0));
            assert_eq!(snapshot(&accounts), before);
            return;
        }
        if mode.starts_with("system_") {
            assert!(result.is_err(), "{mode}");
            assert_eq!((system_calls, engine_calls), (failed_step.unwrap() + 1, 0));
            if mode.starts_with("system_error_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(9401)))
                );
            }
            return;
        }
        assert_eq!(
            (system_calls, allocation_calls, engine_calls),
            (transfer_count + 2, 2, 1)
        );
        if mode.starts_with("engine_") {
            assert!(result.is_err(), "{mode}");
            if mode.starts_with("engine_error") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(9402)))
                );
            }
            return;
        }
        let completed = result.unwrap();
        completed
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        let binding = crate::ownership::load_ownership_accounts(
            &ids.coordinator,
            ids,
            &[
                accounts[6].clone(),
                accounts[8].clone(),
                accounts[19].clone(),
                accounts[20].clone(),
            ],
        )
        .unwrap();
        assert_eq!(binding.coordinator(), completed.coordinator());
        assert_eq!(binding.engine(), completed.engine());
        let authority = &completed.coordinator().authority;
        assert_eq!(authority, &completed.engine().authority);
        assert_eq!(authority.original_creator, keys[0].to_bytes());
        assert_eq!(authority.current_owner, keys[0].to_bytes());
        assert!(!authority.permanently_locked);
        assert_eq!(authority.ownership_revision, 0);
        assert_eq!(completed.coordinator().sale_nonce, 0);
        assert!(!completed.coordinator().offer.active);
        let after = snapshot(&accounts);
        for role in 0..21 {
            let expected_balance = if keys[role] == keys[0] {
                before[role].0 - top_ups.iter().sum::<u64>()
            } else if role >= 19 {
                before[role].0 + top_ups[role - 19]
            } else {
                before[role].0
            };
            assert_eq!(after[role].0, expected_balance);
            if role < 19 {
                assert_eq!(after[role].1, before[role].1);
            }
        }
    }

    #[test]
    fn coordinator_ownership_allocation_signs_only_its_record_and_preserves_funding() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "success",
                "prefunded",
                "partial",
                "zero_rent",
                "zero_fee",
                "self_treasury",
            ] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("entry_ownership_allocate_{mode}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(
                    program,
                    withheld,
                    None,
                    "entry_ownership_allocate_native",
                    true,
                );
            }
        }
    }

    #[test]
    fn coordinator_ownership_allocation_rejects_stale_context_accounts_and_rent() {
        for mode in ["pre_context", "pre_ids", "rent_error", "rent_higher"] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_{mode}"),
                true,
            );
        }
        for count in (0..21).chain(core::iter::once(22)) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_count_{count}"),
                true,
            );
        }
        for role in 0..21 {
            for change in [
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
                "balance",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_allocate_pre_{change}_{role}"),
                    true,
                );
            }
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_pre_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn coordinator_ownership_allocation_propagates_borrows_before_or_after_cpi() {
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_pre_hold_lamports_{role}"),
                true,
            );
        }
        for role in (0..14).chain([17, 19, 20]) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_pre_hold_data_{role}"),
                true,
            );
        }
        for step in 0..2 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_borrow_{step}"),
                true,
            );
        }
    }

    #[test]
    fn coordinator_ownership_allocation_rejects_each_bad_cpi_result_and_protected_drift() {
        for step in 0..2 {
            for mode in [
                "error",
                "error_after",
                "noop",
                "size",
                "dirty",
                "identity",
                "owner",
                "signer",
                "writable",
                "executable",
                "system_identity",
                "system_owner",
                "system_signer",
                "system_writable",
                "system_executable",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("entry_ownership_allocate_{mode}_{step}"),
                    true,
                );
            }
        }
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_post_balance_{role}"),
                true,
            );
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_post_data_{role}"),
                true,
            );
        }
    }

    fn coordinator_ownership_allocation_case(
        funded: FundedOwnershipInitialization,
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        rent: &Rent,
        mode: &str,
    ) {
        const WRONG: Pubkey = Pubkey::new_from_array([88; 32]);
        let keys: Vec<_> = original.iter().map(|account| *account.key).collect();
        let owners: Vec<_> = original.iter().map(|account| *account.owner).collect();
        let mut balances: Vec<_> = original.iter().map(AccountInfo::lamports).collect();
        let mut storage: Vec<_> = original
            .iter()
            .map(|account| account.try_borrow_data().unwrap().to_vec())
            .collect();
        let mut allocated_bytes = alloc::vec![0; 205];
        let mut short_bytes = alloc::vec![0; 204];
        let mut allocated_balance = 0;
        let mut short_balance = 0;
        let allocated = AccountInfo::new(
            &keys[19],
            false,
            true,
            &mut allocated_balance,
            &mut allocated_bytes,
            &ids.coordinator,
            false,
            0,
        );
        let short = AccountInfo::new(
            &keys[19],
            false,
            true,
            &mut short_balance,
            &mut short_bytes,
            &ids.coordinator,
            false,
            0,
        );
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut storage)
            .enumerate()
            .map(|(role, (((key, owner), balance), bytes))| {
                AccountInfo::new(
                    key,
                    original[role].is_signer,
                    original[role].is_writable,
                    balance,
                    bytes,
                    owner,
                    original[role].executable,
                    0,
                )
            })
            .collect();
        if keys[0] == keys[2] {
            accounts[2] = accounts[0].clone();
        }
        let before_allocation = snapshot(&accounts);
        let expected_record = funded.prepared().coordinator().clone();
        let role = mode
            .strip_prefix("pre_")
            .map(|suffix| change_creation_role(&mut accounts, suffix))
            .unwrap_or(0);
        if let Some(count) = mode
            .strip_prefix("count_")
            .map(|value| value.parse::<usize>().unwrap())
        {
            if count < accounts.len() {
                accounts.truncate(count);
            } else {
                accounts.push(accounts[0].clone());
            }
        }
        let before = snapshot(&accounts);
        let local_borrowed = accounts.get(role).cloned();
        let held_data = if mode.starts_with("pre_hold_data_") {
            Some(
                local_borrowed
                    .as_ref()
                    .unwrap()
                    .try_borrow_mut_data()
                    .unwrap(),
            )
        } else {
            None
        };
        let held_lamports = if mode.starts_with("pre_hold_lamports_") {
            Some(
                local_borrowed
                    .as_ref()
                    .unwrap()
                    .try_borrow_mut_lamports()
                    .unwrap(),
            )
        } else {
            None
        };
        let protected: Vec<_> = accounts.to_vec();
        let mut held_after = None;
        let mut used_ids = *ids;
        if mode == "pre_ids" {
            used_ids.engine = ids.coordinator;
        }
        let mut calls = 0;
        let mut rent_reads = 0;
        let mut instruction_storage = None;
        let selected = mode
            .rsplit('_')
            .next()
            .and_then(|value| value.parse::<usize>().ok());
        let result = funded.allocate_coordinator_with(
            if mode == "pre_context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            &used_ids,
            &mut accounts,
            || {
                rent_reads += 1;
                if mode == "rent_error" {
                    return Err(RuntimeError::Program(ProgramError::Custom(9101)));
                }
                let mut current = rent.clone();
                if mode == "rent_higher" {
                    current.exemption_threshold *= 2.0;
                }
                Ok(current)
            },
            |instruction, infos, seeds| {
                let step = calls;
                calls += 1;
                let storage = (
                    instruction.accounts.as_ptr(),
                    instruction.accounts.capacity(),
                    instruction.data.as_ptr(),
                    instruction.data.capacity(),
                );
                assert_eq!(*instruction_storage.get_or_insert(storage), storage);
                assert_eq!(infos.len(), 2);
                assert_eq!((infos[0].key, infos[1].key), (&keys[19], &keys[16]));
                assert!(!infos[0].is_signer);
                assert_eq!(
                    seeds,
                    &[&[
                        b"sovereign_ownership_v1".as_slice(),
                        &expected_record.authority.sovereign,
                        &[expected_record.bump]
                    ][..]]
                );
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    keys[19]
                );
                assert_eq!(
                    instruction,
                    &if step == 0 {
                        solana_system_interface::instruction::allocate(&keys[19], 205)
                    } else {
                        solana_system_interface::instruction::assign(&keys[19], &ids.coordinator)
                    }
                );
                let injected = selected == Some(step) && !mode.starts_with("post_");
                if injected && mode.starts_with("error_") && !mode.starts_with("error_after_") {
                    return Err(ProgramError::Custom(9102));
                }
                if injected && mode.starts_with("noop_") {
                    return Ok(());
                }
                if step == 0 {
                    infos[0].data = allocated.data.clone();
                } else {
                    infos[0].owner = &ids.coordinator;
                }
                if injected {
                    if mode.starts_with("error_after_") {
                        return Err(ProgramError::Custom(9102));
                    }
                    if mode.starts_with("size_") {
                        infos[0].data = short.data.clone();
                    }
                    if mode.starts_with("dirty_") {
                        infos[0].try_borrow_mut_data()?[0] = 1;
                    }
                    if mode.starts_with("identity_") {
                        infos[0].key = &WRONG;
                    }
                    if mode.starts_with("owner_") {
                        infos[0].owner = &WRONG;
                    }
                    if mode.starts_with("signer_") {
                        infos[0].is_signer = true;
                    }
                    if mode.starts_with("writable_") {
                        infos[0].is_writable = false;
                    }
                    if mode.starts_with("executable_") {
                        infos[0].executable = true;
                    }
                    if mode.starts_with("system_identity_") {
                        infos[1].key = &WRONG;
                    }
                    if mode.starts_with("system_owner_") {
                        infos[1].owner = if infos[1].owner == &ids.coordinator {
                            &ids.engine
                        } else {
                            &ids.coordinator
                        };
                    }
                    if mode.starts_with("system_signer_") {
                        infos[1].is_signer = true;
                    }
                    if mode.starts_with("system_writable_") {
                        infos[1].is_writable = true;
                    }
                    if mode.starts_with("system_executable_") {
                        infos[1].executable = false;
                    }
                    if mode.starts_with("borrow_") {
                        held_after = Some(allocated.try_borrow_mut_data()?);
                    }
                }
                if step == 0 && mode.starts_with("post_balance_") {
                    **protected[selected.unwrap()].try_borrow_mut_lamports()? ^= 1;
                }
                if step == 0 && mode.starts_with("post_data_") {
                    protected[selected.unwrap()].try_borrow_mut_data()?[0] ^= 1;
                }
                Ok(())
            },
        );
        drop(held_after);
        drop(held_data);
        drop(held_lamports);
        if mode.starts_with("pre_") || mode.starts_with("count_") || mode.starts_with("rent_") {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 0);
            assert_eq!(rent_reads, usize::from(mode.starts_with("rent_")));
            assert_eq!(snapshot(&accounts), before);
            return;
        }
        let success = [
            "success",
            "prefunded",
            "partial",
            "zero_rent",
            "zero_fee",
            "self_treasury",
            "native",
        ]
        .contains(&mode)
            || mode.starts_with("engine_");
        if !success {
            assert!(result.is_err(), "{mode}");
            assert_eq!(
                calls,
                if mode.starts_with("post_") {
                    1
                } else {
                    selected.unwrap() + 1
                }
            );
            if mode.starts_with("error_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(9102)))
                );
            }
            if mode.starts_with("borrow_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            return;
        }
        let receipt = result.unwrap();
        assert_eq!((calls, rent_reads), (2, 1));
        assert_eq!(receipt.funded().prepared().coordinator(), &expected_record);
        for (role, account) in accounts.iter().enumerate() {
            assert_eq!(account.lamports(), before_allocation[role].0);
            assert_eq!(*account.key, keys[role]);
            if role == 19 {
                assert_eq!(account.owner, &ids.coordinator);
                assert_eq!(&**account.try_borrow_data().unwrap(), &[0; 205]);
                assert!(crate::decode_runtime_account::<
                    sovereign_protocol_abi::accounts::SovereignOwnershipV1,
                >(account, account.key, &ids.coordinator)
                .is_err());
            } else {
                assert_eq!(account.owner, &owners[role]);
                assert_eq!(
                    &**account.try_borrow_data().unwrap(),
                    before_allocation[role].1.as_slice()
                );
            }
        }
        assert_eq!(accounts[20].owner, &solana_system_interface::program::ID);
        assert!(accounts[20].try_borrow_data().unwrap().is_empty());
        let engine_instruction = receipt
            .engine_initialization_instruction_checked(&ids.coordinator, ids, &accounts)
            .unwrap();
        assert_eq!(engine_instruction.program_id, ids.engine);
        for engine_mode in [
            "success",
            "pre_context",
            "pre_signature",
            "pre_rent",
            "pre_dirty",
            "pre_count",
            "pre_instruction",
            "pre_owner",
            "pre_initialized",
            "error_0",
            "error_1",
            "noop_0",
            "noop_1",
            "dirty_0",
            "dirty_1",
            "owner_0",
            "owner_1",
            "key_0",
            "key_1",
            "signer_0",
            "signer_1",
            "readonly_0",
            "readonly_1",
            "executable_0",
            "executable_1",
            "system_0",
            "system_1",
            "balance_0",
            "balance_1",
            "balance_2",
            "balance_3",
            "balance_4",
            "data_0",
            "data_1",
            "data_2",
        ] {
            engine_ownership_initialization_case(
                &accounts,
                ids,
                rent,
                &engine_instruction,
                receipt.funded().prepared().engine(),
                engine_mode,
            );
        }
        assert_eq!(
            engine_instruction.accounts,
            alloc::vec![
                solana_instruction::AccountMeta::new_readonly(keys[6], true),
                solana_instruction::AccountMeta::new_readonly(keys[8], false),
                solana_instruction::AccountMeta::new_readonly(keys[19], false),
                solana_instruction::AccountMeta::new(keys[20], false),
                solana_instruction::AccountMeta::new_readonly(keys[16], false),
            ],
        );
        assert_eq!(
            sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction::decode(
                &engine_instruction.data,
            ).unwrap(),
            sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {},
        );
        assert!(receipt
            .engine_initialization_instruction_checked(&ids.engine, ids, &accounts)
            .is_err());
        assert!(receipt
            .engine_initialization_instruction_checked(&ids.coordinator, ids, &accounts[..20])
            .is_err());
        receipt
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        for role in 0..21 {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(receipt
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .is_err());
            assert!(receipt
                .engine_initialization_instruction_checked(&ids.coordinator, ids, &accounts)
                .is_err());
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
        }
        accounts[19].try_borrow_mut_data().unwrap()[0] = 1;
        assert!(receipt
            .engine_initialization_instruction_checked(&ids.coordinator, ids, &accounts)
            .is_err());
        assert!(receipt
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .is_err());
        accounts[19].try_borrow_mut_data().unwrap()[0] = 0;
        receipt
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        let before_engine = snapshot(&accounts);
        let engine_mode = mode.strip_prefix("engine_").unwrap_or("success");
        let mut engine_bytes = alloc::vec![0; 147];
        let mut engine_balance = 0;
        let engine_allocated = AccountInfo::new(
            &keys[20],
            false,
            true,
            &mut engine_balance,
            &mut engine_bytes,
            &ids.engine,
            false,
            0,
        );
        let protected = accounts.clone();
        let mut engine_calls = 0;
        let initialized = receipt.initialize_engine_with(
            &ids.coordinator,
            ids,
            &mut accounts,
            |instruction, infos, seeds| {
                engine_calls += 1;
                assert_eq!(instruction, &engine_instruction);
                assert_eq!(infos.len(), 6);
                assert_eq!(infos[5].key, &ids.engine);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    keys[6]
                );
                if engine_mode == "noop" {
                    return Ok(());
                }
                if engine_mode == "error" {
                    return Err(ProgramError::Custom(9202));
                }
                let privileges: Vec<_> = infos
                    .iter()
                    .map(|account| (account.is_signer, account.is_writable))
                    .collect();
                for (account, meta) in infos.iter_mut().zip(&instruction.accounts) {
                    account.is_signer = meta.is_signer;
                    account.is_writable = meta.is_writable;
                }
                let mut system_calls = 0;
                crate::engine_initialization::initialize_engine_ownership_with(
                    &ids.engine,
                    ids,
                    &mut infos[..5],
                    &instruction.data,
                    || Ok(rent.clone()),
                    |_, system_infos, engine_seeds| {
                        assert_eq!(
                            Pubkey::create_program_address(engine_seeds[0], &ids.engine).unwrap(),
                            keys[20]
                        );
                        if system_calls == 0 {
                            system_infos[0].data = engine_allocated.data.clone();
                        } else {
                            system_infos[0].owner = &ids.engine;
                        }
                        system_calls += 1;
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(system_calls, 2);
                for (account, (signer, writable)) in infos.iter_mut().zip(privileges) {
                    account.is_signer = signer;
                    account.is_writable = writable;
                }
                match engine_mode {
                    "error_after" => return Err(ProgramError::Custom(9202)),
                    "dirty_engine" => infos[3].try_borrow_mut_data()?[0] ^= 1,
                    "dirty_coordinator" => infos[2].try_borrow_mut_data()?[0] = 1,
                    "program_owner" => infos[5].owner = &WRONG,
                    "program_identity" => infos[5].key = &WRONG,
                    "program_signer" => infos[5].is_signer = !infos[5].is_signer,
                    "program_writable" => infos[5].is_writable = !infos[5].is_writable,
                    "program_executable" => infos[5].executable = false,
                    _ => {}
                }
                if let Some(role) = engine_mode.strip_prefix("balance_") {
                    **protected[role.parse::<usize>().unwrap()].try_borrow_mut_lamports()? ^= 1;
                }
                Ok(())
            },
        );
        assert_eq!(engine_calls, 1);
        if !["success", "stale_commit", "commit_borrow"].contains(&engine_mode) {
            assert!(initialized.is_err(), "{engine_mode}");
            if engine_mode.starts_with("error") {
                assert_eq!(
                    initialized,
                    Err(RuntimeError::Program(ProgramError::Custom(9202)))
                );
            }
            return;
        }
        let initialized = initialized.unwrap();
        if engine_mode == "stale_commit" {
            accounts[20].try_borrow_mut_data().unwrap()[0] ^= 1;
            let before_commit = snapshot(&accounts);
            assert!(initialized
                .install_coordinator_checked(&ids.coordinator, ids, &accounts)
                .is_err());
            assert_eq!(snapshot(&accounts), before_commit);
            return;
        }
        if engine_mode == "commit_borrow" {
            let before_commit = snapshot(&accounts);
            let held = accounts[19].try_borrow_mut_data().unwrap();
            assert!(initialized
                .install_coordinator_checked(&ids.coordinator, ids, &accounts)
                .is_err());
            drop(held);
            assert_eq!(snapshot(&accounts), before_commit);
            return;
        }
        let completed = initialized
            .install_coordinator_checked(&ids.coordinator, ids, &accounts)
            .unwrap();
        assert!(completed
            .initialized
            .allocated
            .funded
            .prepared
            .expected_ownership[1]
            .account
            .data
            .is_none());
        for index in 0..sovereign_protocol_abi::accounts::EngineOwnershipV1::LEN {
            accounts[20].try_borrow_mut_data().unwrap()[index] ^= 1;
            assert_eq!(
                completed.verify_current_accounts(&ids.coordinator, ids, &accounts),
                Err(RuntimeError::AccountRelationship),
                "engine ownership byte {index}"
            );
            accounts[20].try_borrow_mut_data().unwrap()[index] ^= 1;
        }
        {
            let _held = accounts[20].try_borrow_mut_data().unwrap();
            assert_eq!(
                completed.verify_current_accounts(&ids.coordinator, ids, &accounts),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            );
        }
        completed
            .verify_current_accounts(&ids.coordinator, ids, &accounts)
            .unwrap();
        let ownership = crate::ownership::load_ownership_accounts(
            &ids.coordinator,
            ids,
            &[
                accounts[6].clone(),
                accounts[8].clone(),
                accounts[19].clone(),
                accounts[20].clone(),
            ],
        )
        .unwrap();
        assert_eq!(completed.coordinator(), &expected_record);
        assert_eq!(ownership.coordinator(), completed.coordinator());
        assert_eq!(ownership.engine(), completed.engine());
        let after = snapshot(&accounts);
        for role in 0..21 {
            assert_eq!(after[role].0, before_engine[role].0);
            if role != 19 && role != 20 {
                assert_eq!(after[role], before_engine[role]);
            }
        }
    }

    #[test]
    fn coordinator_ownership_engine_cpi_and_paired_installation() {
        for mode in [
            "success",
            "noop",
            "error",
            "error_after",
            "dirty_engine",
            "dirty_coordinator",
            "program_owner",
            "program_identity",
            "program_signer",
            "program_writable",
            "program_executable",
            "stale_commit",
            "commit_borrow",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_engine_{mode}"),
                true,
            );
        }
        for role in 0..21 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("entry_ownership_allocate_engine_balance_{role}"),
                true,
            );
        }
    }

    fn engine_ownership_initialization_case(
        original: &[AccountInfo<'_>],
        ids: &ProgramIds,
        rent: &Rent,
        instruction: &Instruction,
        expected_record: &sovereign_protocol_abi::accounts::EngineOwnershipV1,
        mode: &str,
    ) {
        const WRONG: Pubkey = Pubkey::new_from_array([88; 32]);
        let roles = [6, 8, 19, 20, 16];
        let keys: Vec<_> = roles.iter().map(|role| *original[*role].key).collect();
        let owners: Vec<_> = roles.iter().map(|role| *original[*role].owner).collect();
        let mut balances: Vec<_> = roles
            .iter()
            .map(|role| original[*role].lamports())
            .collect();
        let mut storage: Vec<_> = roles
            .iter()
            .map(|role| original[*role].try_borrow_data().unwrap().to_vec())
            .collect();
        let mut allocated_bytes = alloc::vec![0; 147];
        let mut allocated_balance = 0;
        let allocated = AccountInfo::new(
            &keys[3],
            false,
            true,
            &mut allocated_balance,
            &mut allocated_bytes,
            &ids.engine,
            false,
            0,
        );
        let mut accounts: Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut balances)
            .zip(&mut storage)
            .enumerate()
            .map(|(role, (((key, owner), balance), bytes))| {
                AccountInfo::new(
                    key,
                    role == 0,
                    role == 3,
                    balance,
                    bytes,
                    owner,
                    role == 4,
                    0,
                )
            })
            .collect();
        match mode {
            "pre_signature" => accounts[0].is_signer = false,
            "pre_rent" => **accounts[3].try_borrow_mut_lamports().unwrap() = 0,
            "pre_dirty" => accounts[2].try_borrow_mut_data().unwrap()[0] = 1,
            "pre_count" => {
                accounts.pop();
            }
            "pre_owner" => accounts[3].owner = &ids.engine,
            "pre_initialized" => accounts[3].data = allocated.data.clone(),
            _ => {}
        }
        let before = snapshot(&accounts);
        let protected = accounts.clone();
        let mut calls = 0;
        let mut rent_reads = 0;
        let selected = mode
            .rsplit('_')
            .next()
            .and_then(|value| value.parse::<usize>().ok());
        let result = crate::engine_initialization::initialize_engine_ownership_with(
            if mode == "pre_context" {
                &ids.coordinator
            } else {
                &ids.engine
            },
            ids,
            &mut accounts,
            if mode == "pre_instruction" {
                &[]
            } else {
                &instruction.data
            },
            || {
                rent_reads += 1;
                Ok(rent.clone())
            },
            |system_instruction, infos, seeds| {
                let step = calls;
                calls += 1;
                assert_eq!(infos.len(), 2);
                assert_eq!((infos[0].key, infos[1].key), (&keys[3], &keys[4]));
                assert_eq!(
                    seeds,
                    &[&[
                        b"engine_ownership_v1".as_slice(),
                        &expected_record.authority.engine_pool,
                        &[expected_record.bump],
                    ][..]]
                );
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                    keys[3]
                );
                assert_eq!(
                    *system_instruction,
                    if step == 0 {
                        solana_system_interface::instruction::allocate(&keys[3], 147)
                    } else {
                        solana_system_interface::instruction::assign(&keys[3], &ids.engine)
                    }
                );
                let injected = selected == Some(step);
                if injected && mode.starts_with("error_") {
                    return Err(ProgramError::Custom(9201));
                }
                if injected && mode.starts_with("noop_") {
                    return Ok(());
                }
                if step == 0 {
                    infos[0].data = allocated.data.clone();
                } else {
                    infos[0].owner = &ids.engine;
                }
                if injected {
                    if mode.starts_with("dirty_") {
                        infos[0].try_borrow_mut_data()?[0] = 1;
                    }
                    if mode.starts_with("owner_") {
                        infos[0].owner = &WRONG;
                    }
                    if mode.starts_with("key_") {
                        infos[0].key = &WRONG;
                    }
                    if mode.starts_with("signer_") {
                        infos[0].is_signer = true;
                    }
                    if mode.starts_with("readonly_") {
                        infos[0].is_writable = false;
                    }
                    if mode.starts_with("executable_") {
                        infos[0].executable = true;
                    }
                    if mode.starts_with("system_") {
                        infos[1].key = &WRONG;
                    }
                }
                if step == 0 && mode.starts_with("balance_") {
                    **protected[selected.unwrap()].try_borrow_mut_lamports()? ^= 1;
                }
                if step == 0 && mode.starts_with("data_") {
                    protected[selected.unwrap()].try_borrow_mut_data()?[0] ^= 1;
                }
                Ok(())
            },
        );
        if mode.starts_with("pre_") {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 0, "{mode}");
            assert_eq!(rent_reads, usize::from(mode == "pre_rent"), "{mode}");
            assert_eq!(snapshot(&accounts), before, "{mode}");
        } else if mode == "success" {
            assert_eq!(result.unwrap(), *expected_record);
            assert_eq!((calls, rent_reads), (2, 1));
            assert_eq!(accounts[3].owner, &ids.engine);
            assert_eq!(
                &**accounts[3].try_borrow_data().unwrap(),
                sovereign_protocol_abi::encode_account(expected_record)
                    .unwrap()
                    .as_slice()
            );
            for role in [0, 1, 2, 4] {
                assert_eq!(snapshot(&accounts)[role], before[role]);
            }
            assert_eq!(accounts[3].lamports(), before[3].0);
            assert!(
                crate::engine_initialization::initialize_engine_ownership_with(
                    &ids.engine,
                    ids,
                    &mut accounts,
                    &instruction.data,
                    || panic!("reinitialization must fail before rent"),
                    |_, _, _| panic!("reinitialization must fail before CPI"),
                )
                .is_err()
            );
        } else {
            assert!(result.is_err(), "{mode}");
            assert_eq!(
                calls,
                if mode.starts_with("balance_") || mode.starts_with("data_") {
                    1
                } else {
                    selected.unwrap() + 1
                },
                "{mode}"
            );
            if mode.starts_with("error_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(9201)))
                );
            }
        }
    }

    struct CreationCpi<Execute> {
        execute: Execute,
        coordinator: Pubkey,
        returned: Option<(Pubkey, Vec<u8>)>,
        calls: Vec<&'static str>,
        retain: bool,
    }

    impl<Execute: FnMut() -> Result<Option<(Pubkey, Vec<u8>)>, ProgramError>> crate::cpi::CpiBackend
        for CreationCpi<Execute>
    {
        fn current_slot(&mut self) -> Result<u64, RuntimeError> {
            panic!("unexpected CPI clock read")
        }
        fn set_return_data(&mut self, data: &[u8]) {
            assert_eq!(data, b"SOVCPI\0\x01");
            self.calls.push("sentinel");
            self.returned = Some((self.coordinator, data.to_vec()));
        }
        fn invoke_signed(
            &mut self,
            _: &Instruction,
            _: &[AccountInfo<'_>],
            _: &[&[&[u8]]],
        ) -> Result<(), ProgramError> {
            self.calls.push("invoke");
            if !self.retain {
                self.returned = (self.execute)()?;
            }
            Ok(())
        }
        fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
            self.calls.push("read");
            self.returned.clone()
        }
    }

    #[test]
    fn fee_policy_creation_invocation_forwards_draft_wire_signers_and_reconciles() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for mode in [
                "engine_invoke_success",
                "engine_invoke_new_epoch",
                "engine_invoke_zero_fee",
            ] {
                allocation_case(program, withheld, None, mode, true);
            }
            if withheld.is_none() {
                allocation_case(program, withheld, None, "engine_invoke_native", true);
            }
        }
    }

    #[test]
    fn fee_policy_creation_invocation_rejects_stale_returns_errors_and_noop_engine() {
        for suffix in [
            "retain",
            "clear",
            "producer",
            "bad_return",
            "noop",
            "error",
            "error_after",
            "unforwarded_drift",
            "post_flags",
            "epoch_changed",
        ] {
            let mode = alloc::format!("engine_invoke_{suffix}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
    }

    #[test]
    fn fee_policy_creation_invocation_rechecks_accounts_before_any_cpi() {
        for suffix in ["context", "count", "hold_data_6", "hold_lamports_1"] {
            let mode = alloc::format!("engine_invoke_pre_{suffix}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
        for role in 0..19 {
            let mode = alloc::format!("engine_invoke_pre_balance_{role}");
            allocation_case(TOKEN_2022_PROGRAM, Some(0), None, &mode, true);
        }
    }

    fn invoke_creation_case<'info>(
        prepared: PreparedFeePolicyEngineCreation,
        accounts: &mut [AccountInfo<'info>],
        ids: &'info ProgramIds,
        targets: &[AccountInfo<'info>],
        epoch: u64,
        mode: &str,
    ) {
        use sovereign_protocol_abi::instructions::{
            EngineFeePolicyInitializeInstruction, EngineInstruction,
        };
        let expected = prepared.expected_return().clone();
        let instruction = prepared.engine_instruction().unwrap();
        let creation = prepared.allocated().funded().plan().creation();
        let mut previous = creation.initialize_pool_instruction().unwrap();
        previous.data = EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
            sovereign_id: creation.terms().sovereign_id(),
            base_price: creation.terms().base_price(),
            requested_inventory: creation.terms().requested_inventory(),
            min_initial_inventory_received: creation.terms().min_initial_inventory_received(),
            transfer_fee_quote: expected.transfer_fee,
        }
        .encode()
        .unwrap();
        assert_eq!(instruction, previous);
        let expected_id = creation.terms().sovereign_id();
        let bump = creation.addresses().sovereign.bump;
        let expected_price = creation.terms().base_price();
        let keys: Vec<_> = accounts.iter().map(|account| *account.key).collect();
        let role_map = [6, 8, 0, 12, 13, 11, 10, 9, 14, 16, 15];
        let mut engine: Vec<_> = role_map[..10]
            .iter()
            .map(|role| accounts[*role].clone())
            .collect();
        for (account, meta) in engine.iter_mut().zip(&instruction.accounts) {
            account.is_signer = meta.is_signer;
            account.is_writable = meta.is_writable;
        }
        let protocol = accounts[1].clone();
        if let Some(suffix) = mode.strip_prefix("engine_invoke_pre_") {
            change_creation_role(accounts, suffix);
        }
        let before = snapshot(accounts);
        let borrowed = accounts[if mode == "engine_invoke_pre_hold_lamports_1" {
            1
        } else {
            6
        }]
        .clone();
        let held_data = if mode == "engine_invoke_pre_hold_data_6" {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if mode == "engine_invoke_pre_hold_lamports_1" {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let mut invoked = 0;
        let count = accounts.len();
        let result = prepared.invoke_engine_with(
            if mode == "engine_invoke_pre_context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if mode == "engine_invoke_pre_count" {
                &mut accounts[..count - 1]
            } else {
                accounts
            },
            |actual, infos, seeds, expected_engine| {
                invoked += 1;
                assert_eq!(actual, &instruction);
                assert_eq!(*expected_engine, ids.engine);
                assert_eq!(infos.len(), 11);
                assert_eq!(actual.accounts.len(), 10);
                for (info, role) in infos.iter().zip(role_map) {
                    assert_eq!(*info.key, keys[role]);
                }
                assert_eq!(
                    seeds,
                    &[&[b"sovereign".as_slice(), &expected_id.to_le_bytes(), &[bump]][..]]
                );
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    keys[6]
                );
                let decoded = EngineFeePolicyInitializeInstruction::decode(&actual.data).unwrap();
                let schema = decoded.account_schema();
                for (meta, spec) in actual.accounts.iter().zip(schema.declared) {
                    assert_eq!(
                        (meta.is_signer, meta.is_writable),
                        (spec.privileges.signer, spec.privileges.writable)
                    );
                }
                let EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
                    sovereign_id,
                    base_price,
                    requested_inventory,
                    min_initial_inventory_received,
                    transfer_fee_quote,
                } = decoded;
                assert_eq!(
                    (
                        sovereign_id,
                        base_price,
                        requested_inventory,
                        min_initial_inventory_received,
                        transfer_fee_quote
                    ),
                    (
                        expected_id,
                        expected_price,
                        expected.initialization.requested_inventory,
                        expected.minimum_inventory,
                        expected.transfer_fee
                    )
                );
                assert!(EngineInstruction::decode(&actual.data).is_err());
                let mut backend = CreationCpi {
                    execute: || {
                        if mode == "engine_invoke_error" {
                            return Err(ProgramError::Custom(987));
                        }
                        if mode == "engine_invoke_clear" {
                            return Ok(None);
                        }
                        if mode == "engine_invoke_noop" {
                            return Ok(Some((
                                ids.engine,
                                sovereign_protocol_abi::return_data::encode_engine_return(
                                    &keys[6].to_bytes(),
                                    &keys[8].to_bytes(),
                                    &expected,
                                )
                                .unwrap(),
                            )));
                        }
                        let result =
                            crate::engine_initialization::tests::execute_draft_for_coordinator_test(
                                ids,
                                &mut engine,
                                &actual.data,
                                targets,
                                if mode == "engine_invoke_epoch_changed" {
                                    42
                                } else {
                                    epoch
                                },
                            );
                        if mode == "engine_invoke_epoch_changed" {
                            assert_eq!(result, Err(RuntimeError::TransferFeeQuoteStale));
                            return Err(ProgramError::Custom(989));
                        }
                        let published = result.unwrap();
                        assert_eq!(published.returned(), &expected);
                        if mode == "engine_invoke_error_after" {
                            return Err(ProgramError::Custom(988));
                        }
                        if mode == "engine_invoke_unforwarded_drift" {
                            protocol.try_borrow_mut_data()?[8] ^= 1;
                        }
                        let mut bytes = published.encoded_return().to_vec();
                        if mode == "engine_invoke_bad_return" {
                            bytes[226] ^= 1;
                        }
                        Ok(Some((
                            if mode == "engine_invoke_producer" {
                                ids.coordinator
                            } else {
                                ids.engine
                            },
                            bytes,
                        )))
                    },
                    coordinator: ids.coordinator,
                    returned: Some((ids.engine, alloc::vec![42])),
                    calls: Vec::new(),
                    retain: mode == "engine_invoke_retain",
                };
                let captured = crate::cpi::invoke_fee_policy_initialization_with(
                    &mut backend,
                    actual,
                    infos,
                    seeds,
                    expected_engine,
                );
                assert_eq!(
                    backend.calls,
                    if captured.is_err() {
                        &["sentinel", "invoke"][..]
                    } else {
                        &["sentinel", "invoke", "read"][..]
                    }
                );
                drop(backend);
                for (info, updated) in infos[..10].iter_mut().zip(&engine) {
                    info.data = updated.data.clone();
                    info.owner = updated.owner;
                }
                if mode == "engine_invoke_post_flags" {
                    infos[0].is_signer = true;
                }
                captured
            },
        );
        drop(held_data);
        drop(held_lamports);
        if mode.starts_with("engine_invoke_pre_") {
            assert!(result.is_err());
            assert_eq!(invoked, 0);
            assert_eq!(snapshot(accounts), before);
            return;
        }
        assert_eq!(invoked, 1);
        if let Some(suffix) = mode.strip_prefix("engine_invoke_commit_") {
            commit_creation_case(result.unwrap(), accounts, ids, suffix);
            return;
        }
        match mode {
            "engine_invoke_success"
            | "engine_invoke_new_epoch"
            | "engine_invoke_zero_fee"
            | "engine_invoke_native" => {
                let receipt = result.unwrap();
                assert_eq!(receipt.verified().returned(), &expected);
                receipt
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .unwrap();
                for role in 0..accounts.len() {
                    **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                    assert!(receipt
                        .verify_current_accounts(&ids.coordinator, ids, accounts)
                        .is_err());
                    **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                }
                receipt
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .unwrap();
            }
            "engine_invoke_error" => assert_eq!(
                result,
                Err(RuntimeError::Program(ProgramError::Custom(987)))
            ),
            "engine_invoke_error_after" => {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(988)))
                );
                assert_ne!(snapshot(accounts), before);
            }
            _ => assert!(result.is_err(), "{mode}"),
        }
    }

    #[test]
    fn fee_policy_creation_commit_installs_matching_state_and_advances_id_once() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for suffix in ["success", "new_epoch", "zero_fee", "negative_time"] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("engine_invoke_commit_{suffix}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(program, withheld, None, "engine_invoke_commit_native", true);
            }
        }
    }

    #[test]
    fn fee_policy_creation_commit_rejects_all_role_drift_without_writes() {
        for suffix in ["context", "count", "clock_error"] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_{suffix}"),
                true,
            );
        }
        for role in 0..19 {
            for change in [
                "balance",
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("engine_invoke_commit_{change}_{role}"),
                    true,
                );
            }
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_creation_commit_acquires_all_borrows_before_any_write() {
        for role in 0..19 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_hold_lamports_{role}"),
                true,
            );
        }
        for role in (0..14).chain(core::iter::once(17)) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_hold_data_{role}"),
                true,
            );
        }
        for role in [1, 6, 7] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_read_data_{role}"),
                true,
            );
        }
    }

    fn commit_creation_case(
        receipt: InvokedFeePolicyEngineCreation,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        suffix: &str,
    ) {
        use sovereign_protocol_abi::accounts::{Lifecycle, TradingMode};
        let success = [
            "success",
            "new_epoch",
            "zero_fee",
            "negative_time",
            "native",
        ]
        .contains(&suffix)
            || suffix.starts_with("event_");
        let creation = receipt
            .verified()
            .prepared()
            .allocated()
            .funded()
            .plan()
            .creation()
            .clone();
        let returned = receipt.verified().returned().clone();
        let buffers = [1, 6, 7].map(|role| {
            let bytes = receipt.verified.prepared.allocated.expected[role]
                .account
                .data
                .as_ref()
                .unwrap();
            (role, bytes.as_ptr(), bytes.capacity())
        });
        let role = if success {
            0
        } else {
            change_creation_role(accounts, suffix)
        };
        let before = snapshot(accounts);
        let borrowed = accounts[role].clone();
        let held_read = if suffix.starts_with("read_data_") {
            Some(borrowed.try_borrow_data().unwrap())
        } else {
            None
        };
        let held_data = if suffix.starts_with("hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if suffix.starts_with("hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let mut clock_reads = 0;
        let timestamp = if suffix == "negative_time" || suffix == "event_negative_time" {
            -1
        } else {
            1_800_000_000
        };
        let result = receipt.commit_coordinator_with(
            if suffix == "context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            ids,
            if suffix == "count" {
                &accounts[..18]
            } else {
                accounts
            },
            || {
                clock_reads += 1;
                if suffix == "clock_error" {
                    Err(RuntimeError::Program(ProgramError::Custom(990)))
                } else {
                    Ok(solana_sysvar::clock::Clock {
                        slot: 54321,
                        unix_timestamp: timestamp,
                        ..Default::default()
                    })
                }
            },
        );
        drop(held_read);
        drop(held_data);
        drop(held_lamports);
        if !success {
            assert!(result.is_err(), "{suffix}");
            if suffix.starts_with("hold_") || suffix.starts_with("read_data_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            if suffix == "clock_error" {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(990)))
                );
            }
            assert_eq!(
                clock_reads,
                usize::from(suffix == "clock_error" || suffix.starts_with("read_data_"))
            );
            assert_eq!(snapshot(accounts), before);
            return;
        }
        let committed = result.unwrap();
        for (role, pointer, capacity) in buffers {
            let prepared = &committed.invoked.verified.prepared;
            assert!(prepared.allocated.expected[role].account.data.is_none());
            let bytes = prepared
                .expected
                .account(role)
                .unwrap()
                .data
                .as_ref()
                .unwrap();
            assert_eq!(bytes.as_ptr(), pointer);
            assert_eq!(bytes.capacity(), capacity);
        }
        assert_eq!(clock_reads, 1);
        if let Some(event_case) = suffix.strip_prefix("event_") {
            complete_creation_event_case(committed, accounts, ids, event_case);
            return;
        }
        let sovereign: SovereignV2 =
            crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.coordinator).unwrap();
        let name: SovereignName =
            crate::decode_runtime_account(&accounts[7], accounts[7].key, &ids.coordinator).unwrap();
        let protocol: ProtocolState =
            crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator).unwrap();
        let pool: EnginePoolV2 =
            crate::decode_runtime_account(&accounts[8], accounts[8].key, &ids.engine).unwrap();
        assert_eq!(committed.sovereign(), &sovereign);
        assert_eq!(committed.name(), &name);
        assert_eq!(committed.protocol(), &protocol);
        let mut expected_protocol = creation.token().protocol().clone();
        expected_protocol.sovereign_counter += 1;
        assert_eq!(protocol, expected_protocol);
        assert_eq!(sovereign.account_version, 2);
        assert_eq!(sovereign.bump, creation.addresses().sovereign.bump);
        assert_eq!(sovereign.sovereign_id, creation.terms().sovereign_id());
        assert_eq!(sovereign.display_name, creation.terms().name().display_name);
        assert_eq!(
            sovereign.normalized_name_hash,
            creation.terms().name().normalized_name_hash
        );
        assert_eq!(&sovereign.image_uri, creation.terms().image_uri());
        assert_eq!(sovereign.base_price, creation.terms().base_price());
        assert_eq!(sovereign.token_decimals, pool.token_decimals);
        assert_eq!(
            (
                sovereign.lifecycle,
                sovereign.trading_mode,
                sovereign.creator_control_renounced
            ),
            (Lifecycle::Open, TradingMode::Restricted, false)
        );
        assert_eq!(sovereign.fee_policy, returned.policy);
        assert_eq!(sovereign.fee_policy, pool.fee_policy);
        assert_eq!(
            sovereign.initial_spendable_inventory,
            pool.initial_spendable_inventory
        );
        assert_eq!(
            sovereign.initial_spendable_inventory,
            returned.initialization.actual_inventory
        );
        for (actual, role) in [
            (sovereign.creator, 0),
            (sovereign.token_mint, 12),
            (sovereign.token_program, 14),
            (sovereign.approved_token, 3),
            (sovereign.vetted_launcher, 4),
            (sovereign.launcher_verifier, 5),
            (sovereign.engine_pool, 8),
            (sovereign.sovereign_name, 7),
            (sovereign.engine_token_vault, 11),
            (sovereign.engine_gor_vault, 10),
            (sovereign.rent_refund_recipient, 0),
        ] {
            assert_eq!(actual, accounts[role].key.to_bytes());
        }
        assert_eq!(sovereign.created_at, timestamp);
        assert_eq!(sovereign.creator_token_recipient, [0; 32]);
        assert!(!sovereign.engine_pool_closed);
        assert_eq!(
            (
                sovereign.closed_at,
                sovereign.highest_allocated_page_at_close,
                sovereign.remaining_bin_arrays,
                sovereign.remaining_vaults
            ),
            (0, 0, 0, 0)
        );
        for amount in [
            sovereign.event_sequence,
            sovereign.cumulative_cleanup_rent,
            sovereign.gross_tokens_returned,
            sovereign.closure_token_transfer_fee,
            sovereign.net_tokens_returned,
            sovereign.vault_withheld_harvested_to_mint,
            sovereign.total_principal_gor_returned,
            sovereign.total_creator_fees_returned,
            sovereign.total_surplus_gor_returned,
            sovereign.pre_close_outstanding_settled_tokens,
            sovereign.final_creator_fees_accrued,
            sovereign.final_creator_fees_claimed,
        ] {
            assert_eq!(amount, 0);
        }
        assert_eq!(
            name,
            SovereignName {
                account_version: 1,
                bump: creation.addresses().name.bump,
                creator: accounts[0].key.to_bytes(),
                normalized_name_hash: sovereign.normalized_name_hash,
                sovereign: accounts[6].key.to_bytes(),
                rent_refund_recipient: accounts[0].key.to_bytes()
            }
        );
        assert!(crate::decode_runtime_account::<Sovereign>(
            &accounts[6],
            accounts[6].key,
            &ids.coordinator
        )
        .is_err());
        for (role, account) in accounts.iter().enumerate() {
            assert_eq!(account.lamports(), before[role].0);
            if ![1, 6, 7].contains(&role) {
                assert_eq!(
                    &**account.try_borrow_data().unwrap(),
                    before[role].1.as_slice()
                );
            }
        }
        committed
            .verify_current_accounts(&ids.coordinator, ids, accounts)
            .unwrap();
        let final_state = snapshot(accounts);
        for role in 0..accounts.len() {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(committed
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .is_err());
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            if !accounts[role].executable && !accounts[role].data_is_empty() {
                accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                assert!(committed
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .is_err());
                accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
            }
        }
        committed
            .verify_current_accounts(&ids.coordinator, ids, accounts)
            .unwrap();
        assert_eq!(snapshot(accounts), final_state);
    }

    #[test]
    fn fee_policy_creation_event_completion_emits_exact_receipted_state_once() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            for suffix in ["success", "new_epoch", "zero_fee", "negative_time"] {
                allocation_case(
                    program,
                    withheld,
                    None,
                    &alloc::format!("engine_invoke_commit_event_{suffix}"),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_case(
                    program,
                    withheld,
                    None,
                    "engine_invoke_commit_event_native",
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_creation_event_completion_rejects_drift_and_propagates_cpi_errors() {
        for suffix in [
            "pre_context",
            "pre_count",
            "pre_ids",
            "error",
            "error_after",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_event_{suffix}"),
                true,
            );
        }
        for role in 0..19 {
            for change in [
                "balance",
                "key",
                "owner",
                "signer",
                "writable",
                "executable",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("engine_invoke_commit_event_pre_{change}_{role}"),
                    true,
                );
            }
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_event_post_balance_{role}"),
                true,
            );
        }
        for role in [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] {
            for stage in ["pre", "post"] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    None,
                    &alloc::format!("engine_invoke_commit_event_{stage}_data_{role}"),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_creation_event_completion_respects_borrows_without_writes() {
        for role in 0..19 {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_event_pre_hold_lamports_{role}"),
                true,
            );
        }
        for role in (0..14).chain(core::iter::once(17)) {
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_event_pre_hold_data_{role}"),
                true,
            );
            allocation_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                None,
                &alloc::format!("engine_invoke_commit_event_read_data_{role}"),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_creation_event_receiver_requires_signed_authority_and_exact_draft_frame() {
        allocation_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            None,
            "engine_invoke_commit_event_receiver",
            true,
        );
    }

    fn complete_creation_event_case(
        committed: CommittedFeePolicyCreation,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        suffix: &str,
    ) {
        use sovereign_protocol_abi::events::SovereignInventoryFeePolicyCreatedV1;
        let sovereign: SovereignV2 =
            crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.coordinator).unwrap();
        let pool: EnginePoolV2 =
            crate::decode_runtime_account(&accounts[8], accounts[8].key, &ids.engine).unwrap();
        let approval: sovereign_protocol_abi::accounts::ApprovedToken =
            crate::decode_runtime_account(&accounts[3], accounts[3].key, &ids.coordinator).unwrap();
        let protocol: ProtocolState =
            crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator).unwrap();
        let returned = committed.invoked().verified().returned().clone();
        let role = change_creation_role(accounts, suffix.strip_prefix("pre_").unwrap_or(suffix));
        let before = snapshot(accounts);
        let borrowed = accounts[role].clone();
        let held_data = if suffix.starts_with("pre_hold_data_") {
            Some(borrowed.try_borrow_mut_data().unwrap())
        } else {
            None
        };
        let held_lamports = if suffix.starts_with("pre_hold_lamports_") {
            Some(borrowed.try_borrow_mut_lamports().unwrap())
        } else {
            None
        };
        let held_read = if suffix.starts_with("read_data_") {
            Some(borrowed.try_borrow_data().unwrap())
        } else {
            None
        };
        let mut used_ids = *ids;
        if suffix == "pre_ids" {
            used_ids.engine = ids.coordinator;
        }
        let mut calls = 0;
        let mut emitted = None;
        let result = committed.complete_event_with(
            if suffix == "pre_context" {
                &ids.engine
            } else {
                &ids.coordinator
            },
            &used_ids,
            if suffix == "pre_count" {
                &accounts[..18]
            } else {
                accounts
            },
            |instruction, infos, seeds| {
                calls += 1;
                assert_eq!(instruction.program_id, ids.coordinator);
                assert_eq!(
                    instruction.accounts,
                    alloc::vec![solana_instruction::AccountMeta::new_readonly(
                        *accounts[17].key,
                        true
                    )]
                );
                assert_eq!(infos.len(), 2);
                assert_eq!(infos[0].key, accounts[17].key);
                assert_eq!(infos[1].key, &ids.coordinator);
                assert!(infos[1].executable);
                assert_eq!(seeds.len(), 1);
                assert_eq!(seeds[0].len(), 2);
                assert_eq!(seeds[0][0], b"__event_authority");
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *infos[0].key
                );
                let current: SovereignV2 =
                    crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.coordinator)
                        .unwrap();
                assert_eq!(current, sovereign);
                let event =
                    SovereignInventoryFeePolicyCreatedV1::decode_cpi(&instruction.data).unwrap();
                if suffix == "error" {
                    return Err(RuntimeError::Program(ProgramError::Custom(991)));
                }
                let mut authority = infos[0].clone();
                authority.is_signer = true;
                process_fee_policy_creation_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &instruction.data,
                )
                .unwrap();
                if suffix == "receiver" {
                    check_creation_event_receiver(&authority, ids, &instruction.data);
                }
                emitted = Some(event);
                if suffix == "error_after" {
                    return Err(RuntimeError::Program(ProgramError::Custom(992)));
                }
                if suffix.starts_with("post_balance_") {
                    **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                }
                if suffix.starts_with("post_data_") {
                    accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                Ok(())
            },
        );
        drop(held_data);
        drop(held_lamports);
        drop(held_read);
        if suffix.starts_with("pre_") {
            assert!(result.is_err(), "{suffix}");
            assert_eq!(calls, 0);
            assert!(emitted.is_none());
            assert_eq!(snapshot(accounts), before);
            return;
        }
        assert_eq!(calls, 1);
        if suffix == "error" || suffix == "error_after" {
            assert_eq!(
                result,
                Err(RuntimeError::Program(ProgramError::Custom(
                    if suffix == "error" { 991 } else { 992 }
                )))
            );
            assert_eq!(emitted.is_some(), suffix == "error_after");
            assert_eq!(snapshot(accounts), before);
            assert_eq!(
                crate::decode_runtime_account::<SovereignV2>(
                    &accounts[6],
                    accounts[6].key,
                    &ids.coordinator
                )
                .unwrap(),
                sovereign
            );
            return;
        }
        if suffix.starts_with("post_") {
            assert_eq!(result, Err(RuntimeError::AccountRelationship));
            assert!(emitted.is_some());
            assert_ne!(snapshot(accounts), before);
            return;
        }
        let completed = result.unwrap();
        let event = emitted.unwrap();
        assert_eq!(completed.event(), &event);
        assert_eq!(completed.committed().sovereign(), &sovereign);
        assert_eq!(snapshot(accounts), before);
        assert_eq!(
            (
                event.header.event_version,
                event.header.sovereign_id,
                event.header.sovereign,
                event.header.engine_pool,
                event.header.sequence,
                event.header.slot,
                event.header.unix_timestamp
            ),
            (
                2,
                sovereign.sovereign_id,
                accounts[6].key.to_bytes(),
                accounts[8].key.to_bytes(),
                0,
                54321,
                sovereign.created_at
            )
        );
        assert_eq!(
            (
                &event.display_name,
                event.normalized_name_hash,
                &event.image_uri
            ),
            (
                &sovereign.display_name,
                sovereign.normalized_name_hash,
                &sovereign.image_uri
            )
        );
        for (actual, role) in [
            (event.creator, 0),
            (event.rent_refund_recipient, 0),
            (event.token_mint, 12),
            (event.token_program, 14),
            (event.vetted_launcher, 4),
            (event.approved_token, 3),
            (event.launcher_verifier, 5),
            (event.token_vault, 11),
            (event.gor_vault, 10),
            (event.sovereign_name, 7),
        ] {
            assert_eq!(actual, accounts[role].key.to_bytes());
        }
        assert_eq!(event.token_decimals, pool.token_decimals);
        assert_eq!(
            (
                event.launcher_program,
                event.verifier_program,
                event.verifier_version,
                event.approval_generation,
                event.proof_type,
                event.canonical_origin_account,
                event.proof_hash,
                event.verification_slot,
                event.extension_snapshot_hash,
                event.token_policy_version
            ),
            (
                approval.launcher_program,
                approval.verifier_program,
                approval.verifier_version,
                approval.approval_generation,
                approval.proof_type,
                approval.canonical_origin_account,
                approval.proof_hash,
                approval.verification_slot,
                approval.extension_snapshot_hash,
                approval.token_policy_version
            )
        );
        let initial = &returned.initialization;
        assert_eq!(
            (
                event.requested_inventory,
                event.source_debit,
                event.creation_transfer_fee,
                event.actual_inventory_received
            ),
            (
                initial.requested_inventory,
                initial.source_debit,
                initial.creation_transfer_fee,
                pool.initial_spendable_inventory
            )
        );
        assert_eq!(
            event.source_debit - event.creation_transfer_fee,
            event.actual_inventory_received
        );
        assert_eq!(
            (
                event.base_price,
                event.virtual_gor_offset,
                event.principal_gor_reserve,
                event.spendable_token_reserve,
                event.outstanding_settled_tokens
            ),
            (
                sovereign.base_price,
                pool.virtual_gor_offset,
                0,
                pool.initial_spendable_inventory,
                0
            )
        );
        assert_eq!(
            (
                event.core_bins,
                event.extension_bins,
                event.total_bins,
                event.bin_zero_capacity,
                event.p_end_bps,
                event.active_bin,
                event.highest_allocated_page,
                event.open_bin_array_count
            ),
            (5000, 1250, 6250, pool.bin_zero_capacity, 2000, 0, 0, 1)
        );
        assert_eq!(event.policy, sovereign.fee_policy);
        assert_eq!(event.policy, pool.fee_policy);
        assert_eq!(event.policy.revision, 0);
        assert_eq!(
            (
                event.protocol_max_swap_fee_bps,
                event.effective_buy_fee_bps,
                event.effective_sell_fee_bps
            ),
            (
                protocol.max_swap_fee_bps,
                10_u16.min(protocol.max_swap_fee_bps),
                10_u16.min(protocol.max_swap_fee_bps)
            )
        );
        assert_eq!(
            (
                event.lifecycle,
                event.trading_mode,
                event.creator_control_renounced
            ),
            (
                sovereign_protocol_abi::accounts::Lifecycle::Open,
                sovereign_protocol_abi::accounts::TradingMode::Restricted,
                false
            )
        );
        assert_eq!(event.creation_fee_paid, protocol.creation_fee_lamports);
        assert_eq!(
            (
                event.min_initial_inventory_received,
                event.fee_epoch,
                event.fee_bps,
                event.maximum_fee
            ),
            (
                returned.minimum_inventory,
                returned.transfer_fee.epoch,
                returned.transfer_fee.basis_points,
                returned.transfer_fee.maximum_fee
            )
        );
        assert_eq!(event.actual_gor_vault_balance, accounts[10].lamports());
        assert_eq!(
            (
                event.actual_spendable_token_vault_balance,
                event.token_vault_withheld_amount
            ),
            (
                initial.snapshot.actual_spendable_token_vault_balance,
                initial.snapshot.token_vault_withheld_amount
            )
        );
        completed
            .verify_current_accounts(&ids.coordinator, ids, accounts)
            .unwrap();
        for role in 0..accounts.len() {
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            assert!(completed
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .is_err());
            **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
        }
        completed
            .verify_current_accounts(&ids.coordinator, ids, accounts)
            .unwrap();
        assert_eq!(snapshot(accounts), before);
    }

    fn check_creation_event_receiver(authority: &AccountInfo<'_>, ids: &ProgramIds, data: &[u8]) {
        assert!(process_fee_policy_creation_event_cpi(
            &ids.engine,
            &ids.coordinator,
            core::slice::from_ref(authority),
            data
        )
        .is_err());
        assert!(process_fee_policy_creation_event_cpi(
            &ids.coordinator,
            &Pubkey::default(),
            core::slice::from_ref(authority),
            data
        )
        .is_err());
        assert!(process_fee_policy_creation_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[],
            data
        )
        .is_err());
        assert!(process_fee_policy_creation_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[authority.clone(), authority.clone()],
            data
        )
        .is_err());
        for variant in 0..4 {
            let mut changed = authority.clone();
            match variant {
                0 => changed.is_signer = false,
                1 => changed.is_writable = true,
                2 => changed.executable = true,
                _ => changed.key = &LEGACY_TOKEN_PROGRAM,
            }
            assert!(process_fee_policy_creation_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                &[changed],
                data
            )
            .is_err());
        }
        for length in 0..data.len() {
            assert!(process_fee_policy_creation_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                core::slice::from_ref(authority),
                &data[..length]
            )
            .is_err());
        }
        for (offset, value) in [
            (0, data[0] ^ 1),
            (8, data[8] ^ 1),
            (16, 1),
            (896, 0),
            (1002, 3),
            (1003, 2),
            (1004, 2),
        ] {
            let mut changed = data.to_vec();
            changed[offset] = value;
            assert!(process_fee_policy_creation_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                core::slice::from_ref(authority),
                &changed
            )
            .is_err());
        }
        let mut changed = data.to_vec();
        changed.push(0);
        assert!(process_fee_policy_creation_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            core::slice::from_ref(authority),
            &changed
        )
        .is_err());
        changed = data.to_vec();
        changed[8..16].copy_from_slice(&sovereign_protocol_abi::discriminator(
            "event",
            "SovereignCreated",
        ));
        assert!(process_fee_policy_creation_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            core::slice::from_ref(authority),
            &changed
        )
        .is_err());
    }

    #[test]
    fn fee_policy_creation_allocation_revalidates_live_funded_accounts() {
        for case in [
            "creator",
            "treasury",
            "target0",
            "target1",
            "target2",
            "target3",
            "target4",
            "target5",
            "protocol",
            "source",
            "program",
            "wire",
            "signature",
            "occupied",
            "borrow",
            "frozen_rent",
            "name_occupied",
            "target_readonly",
            "target_owner",
            "source_alias",
            "system",
            "source_borrow",
            "lamport_borrow",
            "count",
        ] {
            allocation_preflight_case(case, true);
        }
    }

    #[test]
    fn creation_funding_allocation_revalidates_live_accounts_before_cpi() {
        for case in [
            "creator",
            "treasury",
            "target0",
            "target1",
            "target2",
            "target3",
            "target4",
            "target5",
            "protocol",
            "source",
            "program",
            "wire",
            "signature",
            "occupied",
            "borrow",
        ] {
            allocation_preflight_case(case, false);
        }
    }

    fn allocation_preflight_case(case: &str, fee_policy: bool) {
        with_accounts(LEGACY_TOKEN_PROGRAM, None, |accounts, ids, data| {
            let before = snapshot(accounts);
            let original = accounts.to_vec();
            let funded = if fee_policy {
                AllocationFundingCase::FeePolicy(
                    fund_fee_policy_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        simulate_transfer,
                    )
                    .unwrap(),
                )
            } else {
                AllocationFundingCase::Frozen(
                    fund_creation_with(
                        &ids.coordinator,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        simulate_transfer,
                    )
                    .map(alloc::boxed::Box::new)
                    .unwrap(),
                )
            };
            let borrowed = accounts[6].clone();
            let source = accounts[13].clone();
            let mut held = None;
            let mut held_lamports = None;
            match case {
                "creator" => **accounts[0].try_borrow_mut_lamports().unwrap() += 1,
                "treasury" => **accounts[2].try_borrow_mut_lamports().unwrap() += 1,
                "target0" | "target1" | "target2" | "target3" | "target4" | "target5" => {
                    let index = usize::from(case.as_bytes()[6] - b'0') + 6;
                    **accounts[index].try_borrow_mut_lamports().unwrap() += 1;
                }
                "protocol" => {
                    update_protocol(accounts, ids, |protocol| protocol.token_policy_version += 1)
                }
                "source" => {
                    let mut bytes = accounts[13].try_borrow_mut_data().unwrap();
                    let mut source = Account::unpack(&bytes).unwrap();
                    source.amount += 1;
                    Account::pack(source, &mut bytes).unwrap();
                }
                "signature" => accounts[0].is_signer = false,
                "occupied" => accounts[6].data = accounts[1].data.clone(),
                "name_occupied" => accounts[7].data = accounts[1].data.clone(),
                "frozen_rent" => {
                    **accounts[6].try_borrow_mut_lamports().unwrap() =
                        Rent::default().minimum_balance(Sovereign::LEN)
                }
                "target_readonly" => accounts[6].is_writable = false,
                "target_owner" => accounts[6].owner = &LEGACY_TOKEN_PROGRAM,
                "source_alias" => accounts[13] = accounts[11].clone(),
                "system" => accounts[16].executable = false,
                "borrow" => held = Some(borrowed.try_borrow_mut_data().unwrap()),
                "source_borrow" => held = Some(source.try_borrow_mut_data().unwrap()),
                "lamport_borrow" => held_lamports = Some(source.try_borrow_mut_lamports().unwrap()),
                "program" | "wire" | "count" => (),
                _ => unreachable!(),
            }
            let result = funded.allocate(
                if case == "program" {
                    &ids.engine
                } else {
                    &ids.coordinator
                },
                ids,
                if case == "count" {
                    &mut accounts[..16]
                } else {
                    accounts
                },
                if case == "wire" { &[] } else { data },
                |_, _, _| panic!("stale or invalid allocation preflight must not invoke"),
            );
            assert!(result.is_err(), "case {case}");
            drop(held);
            drop(held_lamports);
            accounts.clone_from_slice(&original);
            restore_snapshot(accounts, &before);
        });
    }

    fn restore_snapshot(accounts: &[AccountInfo<'_>], before: &[(u64, Vec<u8>)]) {
        for (account, (lamports, bytes)) in accounts.iter().zip(before) {
            **account.try_borrow_mut_lamports().unwrap() = *lamports;
            account
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(bytes);
        }
    }

    fn simulate_transfer(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
    ) -> Result<(), ProgramError> {
        use solana_system_interface::instruction::SystemInstruction;
        assert_eq!(infos.len(), 3);
        assert_eq!(infos[2].key, &solana_sdk_ids::system_program::ID);
        let SystemInstruction::Transfer { lamports } =
            bincode::deserialize(&instruction.data).unwrap()
        else {
            panic!("only System transfers are permitted");
        };
        assert_eq!(
            instruction,
            &solana_system_interface::instruction::transfer(infos[0].key, infos[1].key, lamports)
        );
        let debited = infos[0]
            .try_lamports()?
            .checked_sub(lamports)
            .ok_or(ProgramError::InsufficientFunds)?;
        **infos[0].try_borrow_mut_lamports()? = debited;
        let credited = infos[1]
            .try_lamports()?
            .checked_add(lamports)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        **infos[1].try_borrow_mut_lamports()? = credited;
        Ok(())
    }

    fn update_protocol(
        accounts: &[AccountInfo<'_>],
        ids: &ProgramIds,
        update: impl FnOnce(&mut ProtocolState),
    ) {
        let mut protocol: ProtocolState =
            crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator).unwrap();
        update(&mut protocol);
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&protocol).unwrap());
    }
}
