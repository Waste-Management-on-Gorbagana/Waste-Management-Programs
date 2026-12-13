use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{
    account_metas::MetaError,
    accounts::{BinArray, EnginePool, EnginePoolV2, GorVault, Sovereign, SovereignV2},
    instructions::EngineInstruction,
    pda::{CanonicalPda, CoordinatorPda, EnginePda, LEGACY_TOKEN_PROGRAM},
    AbiError, AccountLayout,
};
use spl_token_2022::{
    extension::{
        immutable_owner::ImmutableOwner, transfer_fee::TransferFeeAmount,
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    },
    state::{Account, AccountState},
};

macro_rules! trace_engine_phase {
    ($phase:expr) => {
        #[cfg(feature = "creation-heap-trace")]
        solana_program::log::sol_log_64(0x454e4750, $phase, 0, 0, 0);
    };
}

use crate::{
    account_snapshot::DataReadLock,
    creation_funding::CreationDataDigest,
    dispatch::ProgramIds,
    mint::ValidatedMint,
    token_vault::{load_wallet_token_snapshot, ExpectedWalletTokenAccount, WalletTokenAccountKind},
    transfer_fee::TokenAccountSnapshot,
    RuntimeError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInitializationAddresses {
    pub sovereign: CanonicalPda,
    pub engine_pool: CanonicalPda,
    pub token_vault: CanonicalPda,
    pub gor_vault: CanonicalPda,
    pub page_zero: CanonicalPda,
}

pub fn initialize_engine_ownership_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<sovereign_protocol_abi::accounts::EngineOwnershipV1, RuntimeError> {
    initialize_engine_ownership_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        crate::sysvars::read_rent,
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

pub(crate) fn initialize_engine_ownership_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    mut invoke: impl FnMut(
        &Instruction,
        &mut [AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<sovereign_protocol_abi::accounts::EngineOwnershipV1, RuntimeError> {
    use sovereign_protocol_abi::{
        accounts::{
            EngineOwnershipV1, EngineState, Lifecycle, OwnershipAuthorityV1, SovereignOwnershipV1,
        },
        instructions::EngineOwnershipInitializeInstruction,
        pda::OwnershipPda,
    };
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || executing_program != &ids.engine
    {
        return Err(RuntimeError::WrongProgram);
    }
    EngineOwnershipInitializeInstruction::decode(data).map_err(RuntimeError::Abi)?;
    if accounts.len() != 5 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    if accounts.iter().enumerate().any(|(role, account)| {
        accounts[..role]
            .iter()
            .any(|other| other.key == account.key)
    }) || accounts[..4].iter().any(|account| account.executable)
        || accounts[1..].iter().any(|account| account.is_signer)
        || !accounts[3].is_writable
        || accounts[4].key != &solana_system_interface::program::ID
        || !accounts[4].executable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let market = crate::fee_policy::load_fee_policy_authority(
        &accounts[0],
        &accounts[1],
        &ids.engine,
        &ids.coordinator,
    )?;
    if market.sovereign.event_sequence != 0
        || market.sovereign.lifecycle != Lifecycle::Open
        || market.sovereign.creator_control_renounced
        || market.pool.pool_state != EngineState::Trading
        || market.pool.spendable_token_reserve != market.pool.initial_spendable_inventory
        || market.pool.principal_gor_reserve != 0
        || market.pool.outstanding_settled_tokens != 0
        || market.pool.unclaimed_creator_fees != 0
        || market.pool.cumulative_creator_fees_accrued != 0
        || market.pool.cumulative_creator_fees_claimed != 0
        || market.pool.cumulative_gross_buy_token_debits != 0
        || market.pool.cumulative_net_sell_token_credits != 0
        || market.pool.active_bin != 0
        || market.pool.highest_allocated_page != 0
        || market.pool.open_bin_array_count != 1
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let sovereign = accounts[0].key.to_bytes();
    let engine_pool = accounts[1].key.to_bytes();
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
    if accounts[2].key.to_bytes() != coordinator_pda.address
        || accounts[2].owner != &ids.coordinator
        || accounts[3].key.to_bytes() != engine_pda.address
        || accounts[3].owner != &solana_system_interface::program::ID
    {
        return Err(RuntimeError::AccountRelationship);
    }
    {
        let coordinator_data = accounts[2]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?;
        if coordinator_data.len() != SovereignOwnershipV1::LEN
            || coordinator_data.iter().any(|byte| *byte != 0)
            || !accounts[3]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let record = EngineOwnershipV1 {
        account_version: EngineOwnershipV1::VERSION,
        bump: engine_pda.bump,
        authority: OwnershipAuthorityV1 {
            sovereign,
            engine_pool,
            original_creator: market.sovereign.creator,
            current_owner: market.sovereign.creator,
            permanently_locked: false,
            ownership_revision: 0,
        },
    };
    let encoded = sovereign_protocol_abi::encode_account(&record).map_err(RuntimeError::Abi)?;
    let mut expected = accounts
        .iter()
        .map(|account| {
            Ok(InitialInventoryAccountSnapshot {
                page: None,
                data_digest: None,
                key: *account.key,
                signer: account.is_signer,
                writable: account.is_writable,
                zeroed_page: false,
                state: crate::coordinator_sell::ExpectedAccount {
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
            })
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    let rent = read_rent()?;
    if expected[2].state.lamports < rent.minimum_balance(SovereignOwnershipV1::LEN).max(1)
        || expected[3].state.lamports < rent.minimum_balance(EngineOwnershipV1::LEN).max(1)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let bump = [engine_pda.bump];
    let seeds: &[&[u8]] = &[b"engine_ownership_v1", &engine_pool, &bump];
    for assigning in [false, true] {
        let instruction = if assigning {
            expected[3].state.owner = ids.engine;
            solana_system_interface::instruction::assign(accounts[3].key, &ids.engine)
        } else {
            expected[3].state.data = Some(alloc::vec![0; EngineOwnershipV1::LEN]);
            solana_system_interface::instruction::allocate(
                accounts[3].key,
                EngineOwnershipV1::LEN as u64,
            )
        };
        let mut infos = [accounts[3].clone(), accounts[4].clone()];
        invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
        accounts[3] = infos[0].clone();
        accounts[4] = infos[1].clone();
        for (snapshot, account) in expected.iter().zip(accounts.iter()) {
            snapshot.verify(account)?;
        }
    }
    accounts[3]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .copy_from_slice(&encoded);
    Ok(record)
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Engine initialization preflight does not allocate accounts, transfer inventory or commit state"]
pub struct PreparedEngineInitialization {
    instruction: EngineInstruction,
    addresses: EngineInitializationAddresses,
    sovereign_data_len: usize,
    creator: Pubkey,
    mint_address: Pubkey,
    token_program: Pubkey,
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    mint: ValidatedMint,
    source: TokenAccountSnapshot,
}

impl PreparedEngineInitialization {
    pub fn instruction(&self) -> &EngineInstruction {
        &self.instruction
    }
    pub fn addresses(&self) -> &EngineInitializationAddresses {
        &self.addresses
    }
    pub fn sovereign_data_len(&self) -> usize {
        self.sovereign_data_len
    }
    pub fn creator(&self) -> &Pubkey {
        &self.creator
    }
    pub fn token_program(&self) -> &Pubkey {
        &self.token_program
    }
    pub fn mint(&self) -> &ValidatedMint {
        &self.mint
    }
    pub fn source(&self) -> &TokenAccountSnapshot {
        &self.source
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Engine allocation must be followed by atomic token initialization, inventory settlement and state commit"]
pub struct AllocatedEngineCreation {
    prepared: PreparedEngineInitialization,
    account_lengths: [usize; 4],
    account_balances: [u64; 4],
    rent_minima: [u64; 4],
}

#[derive(Debug, PartialEq)]
#[must_use = "Draft V2 Engine allocation still requires revised token initialization, measured inventory and atomic state commit"]
pub struct AllocatedFeePolicyEngineCreation {
    inner: alloc::boxed::Box<AllocatedEngineCreation>,
}

impl AllocatedFeePolicyEngineCreation {
    pub fn prepared(&self) -> &PreparedEngineInitialization {
        self.inner.prepared()
    }
    pub fn account_lengths(&self) -> &[usize; 4] {
        self.inner.account_lengths()
    }
    pub fn account_balances(&self) -> &[u64; 4] {
        self.inner.account_balances()
    }
    pub fn rent_minima(&self) -> &[u64; 4] {
        self.inner.rent_minima()
    }

    pub fn initialize_token_vault_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InitializedFeePolicyEngineTokenVault, RuntimeError> {
        self.initialize_token_vault_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
        )
    }

    #[inline(never)]
    fn initialize_token_vault_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
    ) -> Result<InitializedFeePolicyEngineTokenVault, RuntimeError> {
        let (vault, expected) = initialize_engine_token_vault_from_allocation(
            &self.inner,
            executing_program,
            ids,
            accounts,
            read_rent,
            invoke,
        )?;
        Ok(InitializedFeePolicyEngineTokenVault {
            allocated: self,
            vault,
            expected,
        })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Draft V2 initialized vault still requires measured inventory settlement and atomic creation commit"]
pub struct InitializedFeePolicyEngineTokenVault {
    allocated: AllocatedFeePolicyEngineCreation,
    vault: TokenAccountSnapshot,
    expected: Vec<InitialInventoryAccountSnapshot>,
}

impl InitializedFeePolicyEngineTokenVault {
    pub fn allocated(&self) -> &AllocatedFeePolicyEngineCreation {
        &self.allocated
    }
    pub fn vault(&self) -> &TokenAccountSnapshot {
        &self.vault
    }

    pub fn transfer_inventory_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<VerifiedFeePolicyInitialInventory, RuntimeError> {
        self.transfer_inventory_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            || crate::sysvars::read_clock().map(|clock| clock.epoch),
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
        )
    }

    #[inline(never)]
    fn transfer_inventory_with(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
        invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
    ) -> Result<VerifiedFeePolicyInitialInventory, RuntimeError> {
        trace_engine_phase!(21);
        let plan = self.prepare_inventory_transfer_with(
            executing_program,
            ids,
            accounts,
            read_rent,
            read_epoch,
        )?;
        trace_engine_phase!(22);
        let prepared = self.allocated.prepared();
        let source_identity = ExpectedWalletTokenAccount {
            address: prepared.source.address,
            mint: prepared.mint_address,
            authority: prepared.creator,
            token_program: prepared.token_program,
            kind: WalletTokenAccountKind::Trader,
        };
        let request = crate::token_transfer::WalletTransferRequest {
            source: source_identity,
            destination: ExpectedWalletTokenAccount {
                address: *accounts[5].key,
                mint: prepared.mint_address,
                authority: *accounts[1].key,
                token_program: prepared.token_program,
                kind: WalletTokenAccountKind::Trader,
            },
            gross: plan.transfer.amounts().gross,
            minimum_net: plan.transfer.amounts().net,
            quote: plan.transfer_fee,
        };
        let has_fee = prepared.mint.transfer_fee_config.is_some();
        let instruction = crate::token_transfer::build_transfer(
            &request,
            prepared.mint.base.decimals,
            has_fee,
            plan.transfer.amounts().withheld,
        )?;
        trace_engine_phase!(23);
        let mint_lock = DataReadLock::new(&accounts[3])?;
        let mut expected = core::mem::take(&mut self.expected);
        if expected.len() != accounts.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        for (account, snapshot) in accounts.iter().zip(&mut expected) {
            snapshot.key = *account.key;
            snapshot.signer = account.is_signer;
            snapshot.writable = account.is_writable;
            snapshot.state.owner = *account.owner;
            snapshot.state.executable = account.executable;
            snapshot.state.lamports = account.try_lamports().map_err(RuntimeError::Program)?;
            if account.executable || snapshot.zeroed_page {
                snapshot.state.data = None;
            } else if snapshot.data_digest.is_some() {
                snapshot.data_digest = Some(CreationDataDigest::from_lock(&mint_lock));
            } else {
                let bytes = account.try_borrow_data().map_err(RuntimeError::Program)?;
                let buffer = snapshot.state.data.get_or_insert_with(Vec::new);
                buffer.clear();
                buffer.extend_from_slice(&bytes);
            }
        }
        trace_engine_phase!(24);
        let source_base = Account::unpack(
            &expected[4]
                .state
                .data
                .as_ref()
                .ok_or(RuntimeError::TokenAccountPolicy)?[..Account::LEN],
        )
        .map_err(RuntimeError::Program)?;
        if source_base.is_native.is_some() {
            expected[4].state.lamports = expected[4]
                .state
                .lamports
                .checked_sub(request.gross)
                .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
            expected[5].state.lamports = expected[5]
                .state
                .lamports
                .checked_add(request.gross)
                .ok_or(RuntimeError::TokenCreditOverflow)?;
        }
        let [source_after, vault_after] = plan.transfer.expected_accounts();
        crate::coordinator_sell::update_expected_token(
            &mut expected[4].state,
            &prepared.token_program,
            source_after.balances.spendable_tokens,
            source_after.balances.withheld_tokens,
            false,
        )?;
        crate::coordinator_sell::update_expected_token(
            &mut expected[5].state,
            &prepared.token_program,
            vault_after.balances.spendable_tokens,
            vault_after.balances.withheld_tokens,
            has_fee,
        )?;
        trace_engine_phase!(25);
        invoke(
            &instruction,
            &[
                accounts[4].clone(),
                accounts[3].clone(),
                accounts[5].clone(),
                accounts[2].clone(),
                accounts[8].clone(),
            ],
        )
        .map_err(RuntimeError::Program)?;
        trace_engine_phase!(26);
        for (role, (account, snapshot)) in accounts.iter().zip(&expected).enumerate() {
            snapshot.verify_locked(account, (role == 3).then_some(&mint_lock))?;
        }
        let measured_source =
            load_wallet_token_snapshot(&accounts[4], &accounts[3], &request.source)?;
        let measured_vault = TokenAccountSnapshot {
            address: *accounts[5].key,
            balances: crate::token_vault::decode_vault(
                &accounts[5]
                    .try_borrow_data()
                    .map_err(RuntimeError::Program)?,
                &prepared.token_program,
                &prepared.mint_address,
                accounts[1].key,
                has_fee,
            )?,
        };
        plan.transfer
            .validate_post_transfer(measured_source, measured_vault)?;
        let received = measured_vault
            .balances
            .spendable_tokens
            .checked_sub(self.vault.balances.spendable_tokens)
            .ok_or(RuntimeError::TransferFeeBalanceMismatch)?;
        let policy =
            sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1::creation_default(received)
                .map_err(RuntimeError::Abi)?;
        Ok(VerifiedFeePolicyInitialInventory {
            initialized: self,
            plan,
            vault: measured_vault,
            policy,
            expected,
        })
    }

    pub fn prepare_inventory_transfer_checked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InitialFeePolicyInventoryPlan, RuntimeError> {
        self.prepare_inventory_transfer_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            || crate::sysvars::read_clock().map(|clock| clock.epoch),
        )
    }

    fn prepare_inventory_transfer_with(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    ) -> Result<InitialFeePolicyInventoryPlan, RuntimeError> {
        let allocated = &self.allocated.inner;
        let prepared = &allocated.prepared;
        if executing_program != &prepared.engine_program
            || ids.engine != prepared.engine_program
            || ids.coordinator != prepared.coordinator_program
        {
            return Err(RuntimeError::WrongProgram);
        }
        let addresses = &prepared.addresses;
        crate::validate_runtime_metas(
            prepared.instruction.account_schema(),
            accounts,
            &[
                addresses.sovereign.address,
                addresses.engine_pool.address,
                prepared.creator.to_bytes(),
                prepared.mint_address.to_bytes(),
                prepared.source.address.to_bytes(),
                addresses.token_vault.address,
                addresses.gor_vault.address,
                addresses.page_zero.address,
                prepared.token_program.to_bytes(),
                solana_system_interface::program::ID.to_bytes(),
            ],
        )?;
        if accounts[0].owner != &ids.coordinator
            || accounts[0]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .len()
                != prepared.sovereign_data_len
            || accounts[2].owner != &solana_system_interface::program::ID
            || !accounts[2]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::AccountRelationship);
        }
        let (mint, source) = crate::token_vault::load_mint_and_wallet_token_snapshot(
            &accounts[4],
            &accounts[3],
            &ExpectedWalletTokenAccount {
                address: prepared.source.address,
                mint: prepared.mint_address,
                authority: prepared.creator,
                token_program: prepared.token_program,
                kind: WalletTokenAccountKind::Trader,
            },
        )?;
        if mint != prepared.mint || source != prepared.source {
            return Err(RuntimeError::AccountRelationship);
        }
        let rent = read_rent()?;
        for (slot, target) in [1, 5, 6, 7].into_iter().enumerate() {
            let bytes = accounts[target]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?;
            let owner = if target == 5 {
                prepared.token_program
            } else {
                ids.engine
            };
            if accounts[target].owner != &owner
                || bytes.len() != allocated.account_lengths[slot]
                || accounts[target]
                    .try_lamports()
                    .map_err(RuntimeError::Program)?
                    != allocated.account_balances[slot]
            {
                return Err(RuntimeError::AccountRelationship);
            }
            if allocated.account_balances[slot] < rent.minimum_balance(bytes.len()).max(1) {
                return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
            }
            if target == 5 {
                if **bytes != initialized_vault_bytes(allocated, &rent, true)? {
                    return Err(RuntimeError::TokenSettlementMismatch);
                }
            } else if bytes.iter().any(|byte| *byte != 0) {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        let active = crate::transfer_fee::load_transfer_fee_with_epoch(
            &accounts[3],
            &prepared.mint_address,
            &prepared.token_program,
            read_epoch,
        )?;
        let EngineInstruction::InitializePool {
            requested_inventory,
            min_initial_inventory_received,
            ..
        } = &prepared.instruction
        else {
            return Err(RuntimeError::OperationMismatch);
        };
        let transfer = active.plan_transfer(*requested_inventory, source, self.vault)?;
        if transfer.amounts().net == 0 {
            return Err(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::InvalidInventory,
            ));
        }
        if transfer.amounts().net < *min_initial_inventory_received {
            return Err(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::InitialInventoryBelowMinimum,
            ));
        }
        Ok(InitialFeePolicyInventoryPlan {
            transfer,
            transfer_fee: active.quote(),
        })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Initial inventory planning is not a measured transfer receipt or permission to install policy"]
pub struct InitialFeePolicyInventoryPlan {
    transfer: crate::transfer_fee::TokenTransferPlan,
    transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote,
}

impl InitialFeePolicyInventoryPlan {
    pub fn transfer(&self) -> &crate::transfer_fee::TokenTransferPlan {
        &self.transfer
    }
    pub fn transfer_fee(&self) -> &sovereign_protocol_abi::instructions::TransferFeeQuote {
        &self.transfer_fee
    }
}

#[derive(Debug, PartialEq)]
struct InitialInventoryAccountSnapshot {
    page: Option<alloc::sync::Arc<BinArray>>,
    data_digest: Option<CreationDataDigest>,
    key: Pubkey,
    signer: bool,
    writable: bool,
    zeroed_page: bool,
    state: crate::coordinator_sell::ExpectedAccount,
}

impl InitialInventoryAccountSnapshot {
    fn verify(&self, account: &AccountInfo<'_>) -> Result<(), RuntimeError> {
        self.verify_locked(account, None)
    }

    fn verify_locked(
        &self,
        account: &AccountInfo<'_>,
        locked: Option<&DataReadLock<'_>>,
    ) -> Result<(), RuntimeError> {
        if account.key != &self.key
            || account.is_signer != self.signer
            || account.is_writable != self.writable
            || account.owner != &self.state.owner
            || account.executable != self.state.executable
            || account.try_lamports().map_err(RuntimeError::Program)? != self.state.lamports
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if let Some(bytes) = &self.state.data {
            if &**account.try_borrow_data().map_err(RuntimeError::Program)? != bytes.as_slice() {
                return Err(RuntimeError::TokenSettlementMismatch);
            }
        } else if let Some(digest) = &self.data_digest {
            let matches = match locked {
                Some(locked) => digest.matches_locked(account, locked)?,
                None => digest.matches(&account.try_borrow_data().map_err(RuntimeError::Program)?),
            };
            if !matches {
                return Err(RuntimeError::TokenSettlementMismatch);
            }
        } else if let Some(expected) = &self.page {
            let bytes = account.try_borrow_data().map_err(RuntimeError::Program)?;
            let address = account.key.to_bytes();
            let owner = account.owner.to_bytes();
            let page = sovereign_protocol_abi::decode_bin_array_view(
                sovereign_protocol_abi::AccountView {
                    address: &address,
                    owner: &owner,
                    data: &bytes,
                },
                &address,
                &owner,
            )
            .map_err(|_| RuntimeError::TokenSettlementMismatch)?;
            if page.sovereign != expected.sovereign
                || page.engine_pool != expected.engine_pool
                || page.rent_refund_recipient != expected.rent_refund_recipient
                || page.page_index != expected.page_index
                || page.initialized_bins != expected.initialized_bins
                || page.account_version != expected.account_version
                || page.bump != expected.bump
                || !page.bins_match(&expected.bins)
            {
                return Err(RuntimeError::TokenSettlementMismatch);
            }
        } else if self.zeroed_page {
            verify_zeroed_creation_page(account, RuntimeError::TokenSettlementMismatch)?;
        }
        Ok(())
    }
}

fn verify_zeroed_creation_page(
    account: &AccountInfo<'_>,
    mismatch: RuntimeError,
) -> Result<(), RuntimeError> {
    let bytes = account.try_borrow_data().map_err(RuntimeError::Program)?;
    if bytes.len() != BinArray::LEN || bytes.iter().any(|byte| *byte != 0) {
        return Err(mismatch);
    }
    Ok(())
}

#[inline(never)]
fn plan_boxed_initial_engine_state(
    prepared: &PreparedEngineInitialization,
    initial_inventory: u64,
) -> Result<alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>, RuntimeError> {
    let EngineInstruction::InitializePool {
        base_price,
        requested_inventory,
        min_initial_inventory_received,
        ..
    } = &prepared.instruction
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    let state = crate::creation::InitialEngineStateInputs {
        addresses: prepared.addresses.clone(),
        creator: prepared.creator,
        coordinator_program: prepared.coordinator_program,
        token_mint: prepared.mint_address.to_bytes(),
        token_program: prepared.token_program.to_bytes(),
        token_decimals: prepared.mint.base.decimals,
        base_price: *base_price,
        requested_inventory: *requested_inventory,
        minimum_inventory: *min_initial_inventory_received,
    }
    .plan(initial_inventory)?
    .into_fee_policy()?;
    Ok(alloc::boxed::Box::new(state))
}

#[inline(never)]
fn write_initial_engine_accounts(
    accounts: &[AccountInfo<'_>],
    page: &BinArray,
    writes: &[(usize, Vec<u8>); 2],
) -> Result<(), RuntimeError> {
    let mut pool = accounts[1]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    let mut gor_vault = accounts[6]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    let mut page_zero = accounts[7]
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?;
    if pool.len() != writes[0].1.len()
        || gor_vault.len() != writes[1].1.len()
        || page_zero.len() != BinArray::LEN
    {
        return Err(RuntimeError::AccountRelationship);
    }
    sovereign_protocol_abi::encode_account_into(page, &mut page_zero).map_err(RuntimeError::Abi)?;
    pool.copy_from_slice(&writes[0].1);
    gor_vault.copy_from_slice(&writes[1].1);
    Ok(())
}

#[derive(Debug, PartialEq)]
#[must_use = "Verified initial inventory must be rechecked and bound into matching V2 accounts in an atomic creation commit"]
pub struct VerifiedFeePolicyInitialInventory {
    initialized: InitializedFeePolicyEngineTokenVault,
    plan: InitialFeePolicyInventoryPlan,
    vault: TokenAccountSnapshot,
    policy: sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1,
    expected: Vec<InitialInventoryAccountSnapshot>,
}

impl VerifiedFeePolicyInitialInventory {
    pub fn initialized(&self) -> &InitializedFeePolicyEngineTokenVault {
        &self.initialized
    }
    pub fn plan(&self) -> &InitialFeePolicyInventoryPlan {
        &self.plan
    }
    pub fn vault(&self) -> &TokenAccountSnapshot {
        &self.vault
    }
    pub fn policy(&self) -> &sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1 {
        &self.policy
    }

    #[inline(never)]
    pub fn install_engine_state_checked(
        mut self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InstalledFeePolicyEngineState, RuntimeError> {
        let mint = accounts.get(3).ok_or(RuntimeError::AccountRelationship)?;
        let mint_lock = DataReadLock::new(mint)?;
        self.verify_locked(executing_program, ids, accounts, Some(&mint_lock))?;
        let prepared = self.initialized.allocated.prepared();
        let state = plan_boxed_initial_engine_state(prepared, self.policy.initial_inventory)?;
        if state.pool().fee_policy != self.policy {
            return Err(RuntimeError::AccountRelationship);
        }
        let mut pool_bytes = self.expected[1]
            .state
            .data
            .take()
            .ok_or(RuntimeError::AccountRelationship)?;
        let mut gor_vault_bytes = self.expected[6]
            .state
            .data
            .take()
            .ok_or(RuntimeError::AccountRelationship)?;
        sovereign_protocol_abi::encode_account_into(state.pool(), &mut pool_bytes)
            .map_err(RuntimeError::Abi)?;
        sovereign_protocol_abi::encode_account_into(state.gor_vault(), &mut gor_vault_bytes)
            .map_err(RuntimeError::Abi)?;
        state
            .page_zero()
            .validate_encoding()
            .map_err(RuntimeError::Abi)?;
        let writes = [(1, pool_bytes), (6, gor_vault_bytes)];
        write_initial_engine_accounts(accounts, state.page_zero(), &writes)?;
        for (target, bytes) in writes {
            self.expected[target].state.data = Some(bytes);
        }
        self.expected[7].page = Some(state.shared_page_zero());
        self.verify_locked(executing_program, ids, accounts, Some(&mint_lock))?;
        Ok(InstalledFeePolicyEngineState {
            inventory: self,
            state,
        })
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.verify_locked(executing_program, ids, accounts, None)
    }

    fn verify_locked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        locked: Option<&DataReadLock<'_>>,
    ) -> Result<(), RuntimeError> {
        let prepared = self.initialized.allocated.prepared();
        if executing_program != &prepared.engine_program
            || ids.engine != prepared.engine_program
            || ids.coordinator != prepared.coordinator_program
        {
            return Err(RuntimeError::WrongProgram);
        }
        if accounts.len() != self.expected.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        for (role, (account, expected)) in accounts.iter().zip(&self.expected).enumerate() {
            expected.verify_locked(account, if role == 3 { locked } else { None })?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Installed V2 Engine state still requires matching Coordinator commit, return reconciliation and creation events atomically"]
pub struct InstalledFeePolicyEngineState {
    inventory: VerifiedFeePolicyInitialInventory,
    state: alloc::boxed::Box<crate::creation::InitialFeePolicyEngineState>,
}

impl InstalledFeePolicyEngineState {
    pub fn inventory(&self) -> &VerifiedFeePolicyInitialInventory {
        &self.inventory
    }
    pub fn state(&self) -> &crate::creation::InitialFeePolicyEngineState {
        &self.state
    }

    pub fn prepare_return_checked(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1, RuntimeError>
    {
        use sovereign_protocol_abi::return_data::{
            EngineStateSnapshot, InitializePool, InitializePoolInventoryFeePolicyV1,
        };
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let prepared = self.inventory.initialized.allocated.prepared();
        let EngineInstruction::InitializePool {
            requested_inventory,
            min_initial_inventory_received,
            ..
        } = &prepared.instruction
        else {
            return Err(RuntimeError::OperationMismatch);
        };
        let pool = self.state.pool();
        let amounts = self.inventory.plan.transfer.amounts();
        Ok(InitializePoolInventoryFeePolicyV1 {
            policy: pool.fee_policy.clone(),
            minimum_inventory: *min_initial_inventory_received,
            transfer_fee: self.inventory.plan.transfer_fee,
            initialization: InitializePool {
                requested_inventory: *requested_inventory,
                source_debit: amounts.gross,
                creation_transfer_fee: amounts.withheld,
                actual_inventory: amounts.net,
                virtual_gor_offset: pool.virtual_gor_offset,
                bin_zero_capacity: pool.bin_zero_capacity,
                total_bins: pool.total_bins,
                initialized_bins: self.state.page_zero().initialized_bins,
                snapshot: EngineStateSnapshot {
                    principal_gor_reserve: pool.principal_gor_reserve,
                    spendable_token_reserve: pool.spendable_token_reserve,
                    unclaimed_creator_fees: pool.unclaimed_creator_fees,
                    cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
                    cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
                    outstanding_settled_tokens: pool.outstanding_settled_tokens,
                    actual_gor_vault_balance: accounts[6]
                        .try_lamports()
                        .map_err(RuntimeError::Program)?,
                    actual_spendable_token_vault_balance: self
                        .inventory
                        .vault
                        .balances
                        .spendable_tokens,
                    token_vault_withheld_amount: self.inventory.vault.balances.withheld_tokens,
                    active_bin: pool.active_bin,
                    active_page: self.state.page_zero().page_index,
                    open_bin_array_count: pool.open_bin_array_count,
                    open_vault_count: pool.open_vault_count,
                    pool_state: pool.pool_state,
                },
            },
        })
    }

    pub fn publish_return_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
        self.publish_return_with(
            executing_program,
            ids,
            accounts,
            solana_cpi::set_return_data,
        )
    }

    #[inline(never)]
    fn publish_return_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        publish: impl FnOnce(&[u8]),
    ) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
        let returned = self.prepare_return_checked(executing_program, ids, accounts)?;
        let addresses = &self.inventory.initialized.allocated.prepared().addresses;
        let encoded = sovereign_protocol_abi::return_data::encode_engine_return(
            &addresses.sovereign.address,
            &addresses.engine_pool.address,
            &returned,
        )
        .map_err(RuntimeError::Return)?;
        publish(&encoded);
        Ok(PublishedFeePolicyEngineInitialization {
            installed: self,
            returned,
            encoded,
        })
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), RuntimeError> {
        self.inventory
            .verify_current_accounts(executing_program, ids, accounts)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Published Engine initialization still requires immediate Coordinator return capture, reconciliation and atomic creation commit"]
pub struct PublishedFeePolicyEngineInitialization {
    installed: InstalledFeePolicyEngineState,
    returned: sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1,
    encoded: Vec<u8>,
}

const _: () = {
    assert!(core::mem::size_of::<PublishedFeePolicyEngineInitialization>() <= 1536);
    assert!(
        core::mem::size_of::<AllocatedEngineCreation>()
            + core::mem::size_of::<crate::creation::InitialFeePolicyEngineState>()
            <= 2048
    );
};

impl PublishedFeePolicyEngineInitialization {
    pub fn installed(&self) -> &InstalledFeePolicyEngineState {
        &self.installed
    }
    pub fn returned(
        &self,
    ) -> &sovereign_protocol_abi::return_data::InitializePoolInventoryFeePolicyV1 {
        &self.returned
    }
    pub fn encoded_return(&self) -> &[u8] {
        &self.encoded
    }
}

impl AllocatedEngineCreation {
    pub fn prepared(&self) -> &PreparedEngineInitialization {
        &self.prepared
    }
    pub fn account_lengths(&self) -> &[usize; 4] {
        &self.account_lengths
    }
    pub fn account_balances(&self) -> &[u64; 4] {
        &self.account_balances
    }
    pub fn rent_minima(&self) -> &[u64; 4] {
        &self.rent_minima
    }

    pub fn initialize_token_vault_checked(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<InitializedEngineTokenVault, RuntimeError> {
        self.initialize_token_vault_with(
            executing_program,
            ids,
            accounts,
            crate::sysvars::read_rent,
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
        )
    }

    fn initialize_token_vault_with(
        self,
        executing_program: &Pubkey,
        ids: &ProgramIds,
        accounts: &[AccountInfo<'_>],
        read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
        invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
    ) -> Result<InitializedEngineTokenVault, RuntimeError> {
        let (vault, _) = initialize_engine_token_vault_from_allocation(
            &self,
            executing_program,
            ids,
            accounts,
            read_rent,
            invoke,
        )?;
        Ok(InitializedEngineTokenVault {
            allocated: self,
            vault,
        })
    }
}

fn initialize_engine_token_vault_from_allocation(
    allocated: &AllocatedEngineCreation,
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<(TokenAccountSnapshot, Vec<InitialInventoryAccountSnapshot>), RuntimeError> {
    let prepared = &allocated.prepared;
    if executing_program != &prepared.engine_program
        || ids.engine != prepared.engine_program
        || ids.coordinator != prepared.coordinator_program
    {
        return Err(RuntimeError::WrongProgram);
    }
    let addresses = &prepared.addresses;
    crate::validate_runtime_metas(
        prepared.instruction.account_schema(),
        accounts,
        &[
            addresses.sovereign.address,
            addresses.engine_pool.address,
            prepared.creator.to_bytes(),
            prepared.mint_address.to_bytes(),
            prepared.source.address.to_bytes(),
            addresses.token_vault.address,
            addresses.gor_vault.address,
            addresses.page_zero.address,
            prepared.token_program.to_bytes(),
            solana_system_interface::program::ID.to_bytes(),
        ],
    )?;
    if accounts[0].owner != &ids.coordinator
        || accounts[0]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .len()
            != prepared.sovereign_data_len
        || accounts[2].owner != &solana_system_interface::program::ID
        || !accounts[2]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let (mint, source) = crate::token_vault::load_mint_and_wallet_token_snapshot(
        &accounts[4],
        &accounts[3],
        &ExpectedWalletTokenAccount {
            address: prepared.source.address,
            mint: prepared.mint_address,
            authority: prepared.creator,
            token_program: prepared.token_program,
            kind: WalletTokenAccountKind::Trader,
        },
    )?;
    if mint != prepared.mint || source != prepared.source {
        return Err(RuntimeError::AccountRelationship);
    }
    let rent = read_rent()?;
    for (slot, target) in [1, 5, 6, 7].into_iter().enumerate() {
        let owner = if target == 5 {
            prepared.token_program
        } else {
            ids.engine
        };
        let bytes = accounts[target]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?;
        if accounts[target].owner != &owner
            || bytes.len() != allocated.account_lengths[slot]
            || bytes.iter().any(|byte| *byte != 0)
            || accounts[target]
                .try_lamports()
                .map_err(RuntimeError::Program)?
                != allocated.account_balances[slot]
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if allocated.account_balances[slot] < rent.minimum_balance(bytes.len()).max(1) {
            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
        }
    }
    let mint_lock = DataReadLock::new(&accounts[3])?;
    let mut expected = Vec::with_capacity(accounts.len());
    for (role, account) in accounts.iter().enumerate() {
        expected.push(InitialInventoryAccountSnapshot {
            page: None,
            data_digest: if role == 3 {
                Some(CreationDataDigest::from_lock(&mint_lock))
            } else {
                None
            },
            key: *account.key,
            signer: account.is_signer,
            writable: account.is_writable,
            zeroed_page: role == 7,
            state: crate::coordinator_sell::ExpectedAccount {
                data: if account.executable || matches!(role, 3 | 7) {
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
            },
        });
    }
    let token_2022 = prepared.token_program != LEGACY_TOKEN_PROGRAM;
    for initialize_base in [false, true] {
        if !initialize_base && !token_2022 {
            continue;
        }
        expected[5].state.data = Some(initialized_vault_bytes(allocated, &rent, initialize_base)?);
        let instruction = if initialize_base {
            spl_token_2022::instruction::initialize_account3(
                &prepared.token_program,
                accounts[5].key,
                accounts[3].key,
                accounts[1].key,
            )
        } else {
            spl_token_2022::instruction::initialize_immutable_owner(
                &prepared.token_program,
                accounts[5].key,
            )
        }
        .map_err(RuntimeError::Program)?;
        let mut infos = alloc::vec![accounts[5].clone()];
        if initialize_base {
            infos.push(accounts[3].clone());
        }
        infos.push(accounts[8].clone());
        invoke(&instruction, &infos).map_err(RuntimeError::Program)?;
        for (role, (account, snapshot)) in accounts.iter().zip(&expected).enumerate() {
            snapshot.verify_locked(account, (role == 3).then_some(&mint_lock))?;
        }
    }
    let base = Account::unpack(
        &accounts[5]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?[..Account::LEN],
    )
    .map_err(RuntimeError::Program)?;
    let vault = TokenAccountSnapshot {
        address: *accounts[5].key,
        balances: crate::token_vault::TokenVaultBalances {
            spendable_tokens: base.amount,
            withheld_tokens: 0,
        },
    };
    Ok((vault, expected))
}

#[derive(Debug, PartialEq)]
#[must_use = "An initialized vault still requires measured inventory settlement and atomic state commit"]
pub struct InitializedEngineTokenVault {
    allocated: AllocatedEngineCreation,
    vault: TokenAccountSnapshot,
}

impl InitializedEngineTokenVault {
    pub fn allocated(&self) -> &AllocatedEngineCreation {
        &self.allocated
    }
    pub fn vault(&self) -> &TokenAccountSnapshot {
        &self.vault
    }
}

fn initialized_vault_bytes(
    allocated: &AllocatedEngineCreation,
    rent: &Rent,
    initialize_base: bool,
) -> Result<Vec<u8>, RuntimeError> {
    let prepared = &allocated.prepared;
    InitialTokenVaultInputs {
        mint: prepared.mint_address,
        token_program: prepared.token_program,
        authority: Pubkey::new_from_array(prepared.addresses.engine_pool.address),
        data_len: allocated.account_lengths[1],
        lamports: allocated.account_balances[1],
        has_transfer_fee: prepared.mint.transfer_fee_config.is_some(),
    }
    .encode(rent, initialize_base)
}

pub(crate) struct InitialTokenVaultInputs {
    pub mint: Pubkey,
    pub token_program: Pubkey,
    pub authority: Pubkey,
    pub data_len: usize,
    pub lamports: u64,
    pub has_transfer_fee: bool,
}

impl InitialTokenVaultInputs {
    pub(crate) fn encode(
        &self,
        rent: &Rent,
        initialize_base: bool,
    ) -> Result<Vec<u8>, RuntimeError> {
        let mut bytes = alloc::vec![0; self.data_len];
        let mut base =
            Account::unpack_unchecked(&bytes[..Account::LEN]).map_err(RuntimeError::Program)?;
        base.mint = self.mint;
        base.owner = self.authority;
        base.state = AccountState::Initialized;
        let native_mint = if self.token_program == LEGACY_TOKEN_PROGRAM {
            solana_pubkey::pubkey!("So11111111111111111111111111111111111111112")
        } else {
            spl_token_2022::native_mint::id()
        };
        if self.mint == native_mint {
            let reserve = rent.minimum_balance(bytes.len());
            base.is_native = Some(reserve).into();
            base.amount = self
                .lamports
                .checked_sub(reserve)
                .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
        }
        if self.token_program == LEGACY_TOKEN_PROGRAM {
            Account::pack(base, &mut bytes).map_err(RuntimeError::Program)?;
        } else {
            let mut state = StateWithExtensionsMut::<Account>::unpack_uninitialized(&mut bytes)
                .map_err(RuntimeError::Program)?;
            state
                .init_extension::<ImmutableOwner>(true)
                .map_err(RuntimeError::Program)?;
            if initialize_base {
                if self.has_transfer_fee {
                    state
                        .init_extension::<TransferFeeAmount>(true)
                        .map_err(RuntimeError::Program)?;
                }
                state.base = base;
                state.pack_base();
                state.init_account_type().map_err(RuntimeError::Program)?;
            }
        }
        Ok(bytes)
    }
}

#[inline(never)]
pub fn execute_engine_fee_policy_initialization(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
    execute_engine_fee_policy_initialization_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        (crate::sysvars::read_rent, || {
            crate::sysvars::read_clock().map(|clock| clock.epoch)
        }),
        (
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
        ),
        solana_cpi::set_return_data,
    )
}

fn execute_engine_fee_policy_initialization_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    (read_rent, read_epoch): (
        impl FnOnce() -> Result<Rent, RuntimeError>,
        impl FnOnce() -> Result<u64, RuntimeError>,
    ),
    (invoke_system, mut invoke_token): (
        impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
        impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
    ),
    publish: impl FnOnce(&[u8]),
) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
    trace_engine_phase!(1);
    let (internal, transfer_fee_quote, sovereign_data_len) =
        prepare_fee_policy_engine_entry(executing_program, ids, accounts, data, read_epoch)?;
    let rent = read_rent()?;
    let allocated = allocate_fee_policy_engine_creation_for_length(
        executing_program,
        ids,
        accounts,
        &internal,
        sovereign_data_len,
        || Ok(rent.clone()),
        invoke_system,
    )?;
    trace_engine_phase!(2);
    let initialized = allocated.initialize_token_vault_with(
        executing_program,
        ids,
        accounts,
        || Ok(rent.clone()),
        &mut invoke_token,
    )?;
    trace_engine_phase!(3);
    let inventory = initialized.transfer_inventory_with(
        executing_program,
        ids,
        accounts,
        || Ok(rent.clone()),
        || Ok(transfer_fee_quote.epoch),
        invoke_token,
    )?;
    trace_engine_phase!(4);
    if inventory.plan().transfer_fee() != &transfer_fee_quote {
        return Err(RuntimeError::TransferFeeQuoteStale);
    }
    inventory
        .install_engine_state_checked(executing_program, ids, accounts)?
        .publish_return_with(executing_program, ids, accounts, publish)
}

#[inline(never)]
fn prepare_fee_policy_engine_entry(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<
    (
        Vec<u8>,
        sovereign_protocol_abi::instructions::TransferFeeQuote,
        usize,
    ),
    RuntimeError,
> {
    use sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction;
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    let decoded = EngineFeePolicyInitializeInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
        sovereign_id,
        base_price,
        requested_inventory,
        min_initial_inventory_received,
        transfer_fee_quote,
    } = decoded;
    let internal = EngineInstruction::InitializePool {
        sovereign_id,
        base_price,
        requested_inventory,
        min_initial_inventory_received,
        creator_swap_fee_bps: 10,
    }
    .encode()
    .map_err(RuntimeError::Abi)?;
    let prepared = prepare_engine_initialization_for_length(
        executing_program,
        ids,
        accounts,
        &internal,
        fee_policy_sovereign_data_len(accounts)?,
    )?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(decoded.account_schema(), accounts, &addresses)?;
    let fee = crate::transfer_fee::load_transfer_fee_with_epoch(
        &accounts[3],
        &prepared.mint_address,
        &prepared.token_program,
        read_epoch,
    )?;
    fee.validate_quote(&transfer_fee_quote)?;
    let amounts = fee.for_gross(requested_inventory)?;
    crate::creation::InitialEngineStateInputs {
        addresses: prepared.addresses,
        creator: prepared.creator,
        coordinator_program: prepared.coordinator_program,
        token_mint: prepared.mint_address.to_bytes(),
        token_program: prepared.token_program.to_bytes(),
        token_decimals: prepared.mint.base.decimals,
        base_price,
        requested_inventory,
        minimum_inventory: min_initial_inventory_received,
    }
    .validate(amounts.net)?;
    Ok((internal, transfer_fee_quote, prepared.sovereign_data_len))
}

fn fee_policy_sovereign_data_len(accounts: &[AccountInfo<'_>]) -> Result<usize, RuntimeError> {
    if accounts.len() != 10 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let length = accounts[0]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .len();
    if length == SovereignV2::LEN {
        return Ok(length);
    }
    #[cfg(feature = "creation-eligibility")]
    if length == sovereign_protocol_abi::accounts::SovereignV3::LEN {
        return Ok(length);
    }
    Err(RuntimeError::Program(ProgramError::InvalidAccountData))
}

pub fn allocate_engine_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<AllocatedEngineCreation, RuntimeError> {
    allocate_engine_creation_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        crate::sysvars::read_rent,
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

fn allocate_engine_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<AllocatedEngineCreation, RuntimeError> {
    allocate_engine_creation_for_lengths(
        executing_program,
        ids,
        accounts,
        data,
        [Sovereign::LEN, EnginePool::LEN],
        read_rent,
        invoke,
    )
}

pub fn allocate_fee_policy_engine_creation_checked(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<AllocatedFeePolicyEngineCreation, RuntimeError> {
    allocate_fee_policy_engine_creation_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        crate::sysvars::read_rent,
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

#[inline(never)]
fn allocate_fee_policy_engine_creation_with<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<AllocatedFeePolicyEngineCreation, RuntimeError> {
    let sovereign_data_len = fee_policy_sovereign_data_len(accounts)?;
    allocate_fee_policy_engine_creation_for_length(
        executing_program,
        ids,
        accounts,
        data,
        sovereign_data_len,
        read_rent,
        invoke,
    )
}

#[inline(never)]
fn allocate_fee_policy_engine_creation_for_length<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    sovereign_data_len: usize,
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    invoke: impl FnMut(&Instruction, &mut [AccountInfo<'info>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<AllocatedFeePolicyEngineCreation, RuntimeError> {
    let inner = allocate_engine_creation_for_lengths(
        executing_program,
        ids,
        accounts,
        data,
        [sovereign_data_len, EnginePoolV2::LEN],
        read_rent,
        invoke,
    )?;
    Ok(AllocatedFeePolicyEngineCreation {
        inner: alloc::boxed::Box::new(inner),
    })
}

fn allocate_engine_creation_for_lengths<'info>(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    [sovereign_len, pool_len]: [usize; 2],
    read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
    mut invoke: impl FnMut(
        &Instruction,
        &mut [AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<AllocatedEngineCreation, RuntimeError> {
    let prepared = prepare_engine_initialization_for_length(
        executing_program,
        ids,
        accounts,
        data,
        sovereign_len,
    )?;
    let rent = read_rent()?;
    let token_length = if prepared.token_program == LEGACY_TOKEN_PROGRAM {
        Account::LEN
    } else {
        let mut extensions = alloc::vec![ExtensionType::ImmutableOwner];
        if prepared.mint.transfer_fee_config.is_some() {
            extensions.push(ExtensionType::TransferFeeAmount);
        }
        ExtensionType::try_calculate_account_len::<Account>(&extensions)
            .map_err(RuntimeError::Program)?
    };
    let account_lengths = [pool_len, token_length, GorVault::LEN, BinArray::LEN];
    let targets = [1, 5, 6, 7];
    let owners = [ids.engine, prepared.token_program, ids.engine, ids.engine];
    let mut account_balances = [0; 4];
    let mut rent_minima = [0; 4];
    for (slot, target) in targets.iter().enumerate() {
        account_balances[slot] = accounts[*target]
            .try_lamports()
            .map_err(RuntimeError::Program)?;
        rent_minima[slot] = rent.minimum_balance(account_lengths[slot]).max(1);
        if account_balances[slot] < rent_minima[slot] {
            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
        }
    }
    let original = accounts.to_vec();
    let mint_account = accounts[3].clone();
    let mint_lock = DataReadLock::new(&mint_account)?;
    let mint_digest = CreationDataDigest::from_lock(&mint_lock);
    let mut expected = accounts
        .iter()
        .enumerate()
        .map(|(role, account)| {
            Ok(crate::coordinator_sell::ExpectedAccount {
                data: if account.executable || role == 3 {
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
            })
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    let addresses = &prepared.addresses;
    let pool_bump = [addresses.engine_pool.bump];
    let token_bump = [addresses.token_vault.bump];
    let gor_bump = [addresses.gor_vault.bump];
    let page_bump = [addresses.page_zero.bump];
    let page_index = 0_u32.to_le_bytes();
    let pool_seeds: &[&[u8]] = &[b"engine_pool", &addresses.sovereign.address, &pool_bump];
    let token_seeds: &[&[u8]] = &[b"token_vault", &addresses.engine_pool.address, &token_bump];
    let gor_seeds: &[&[u8]] = &[b"gor_vault", &addresses.engine_pool.address, &gor_bump];
    let page_seeds: &[&[u8]] = &[
        b"bin_array",
        &addresses.sovereign.address,
        &page_index,
        &page_bump,
    ];
    for (slot, seeds) in [pool_seeds, token_seeds, gor_seeds, page_seeds]
        .into_iter()
        .enumerate()
    {
        let target = targets[slot];
        for allocate in [true, false] {
            let instruction = if allocate {
                expected[target].data = if target == 7 {
                    None
                } else {
                    Some(alloc::vec![0; account_lengths[slot]])
                };
                solana_system_interface::instruction::allocate(
                    original[target].key,
                    account_lengths[slot] as u64,
                )
            } else {
                expected[target].owner = owners[slot];
                solana_system_interface::instruction::assign(original[target].key, &owners[slot])
            };
            let mut infos = [accounts[target].clone(), accounts[9].clone()];
            invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
            accounts[target] = infos[0].clone();
            accounts[9] = infos[1].clone();
            for (role, ((account, snapshot), initial)) in
                accounts.iter().zip(&expected).zip(&original).enumerate()
            {
                if account.key != initial.key
                    || account.is_signer != initial.is_signer
                    || account.is_writable != initial.is_writable
                    || account.owner != &snapshot.owner
                    || account.executable != snapshot.executable
                    || account.try_lamports().map_err(RuntimeError::Program)? != snapshot.lamports
                {
                    return Err(RuntimeError::AccountRelationship);
                }
                if let Some(bytes) = &snapshot.data {
                    if &**account.try_borrow_data().map_err(RuntimeError::Program)?
                        != bytes.as_slice()
                    {
                        return Err(RuntimeError::AccountRelationship);
                    }
                } else if role == 3 {
                    if !mint_digest.matches_locked(account, &mint_lock)? {
                        return Err(RuntimeError::AccountRelationship);
                    }
                } else if role == 7 {
                    verify_zeroed_creation_page(account, RuntimeError::AccountRelationship)?;
                }
            }
        }
    }
    Ok(AllocatedEngineCreation {
        prepared,
        account_lengths,
        account_balances,
        rent_minima,
    })
}

pub fn prepare_engine_initialization(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedEngineInitialization, RuntimeError> {
    prepare_engine_initialization_for_length(executing_program, ids, accounts, data, Sovereign::LEN)
}

fn prepare_engine_initialization_for_length(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    sovereign_len: usize,
) -> Result<PreparedEngineInitialization, RuntimeError> {
    if executing_program != &ids.engine
        || ids.engine == Pubkey::default()
        || ids.coordinator == Pubkey::default()
        || ids.engine == ids.coordinator
    {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = EngineInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let EngineInstruction::InitializePool {
        sovereign_id,
        base_price,
        requested_inventory,
        min_initial_inventory_received,
        creator_swap_fee_bps,
    } = instruction
    else {
        return Err(RuntimeError::OperationMismatch);
    };
    if accounts.len() != 10 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let sovereign = CoordinatorPda::Sovereign { sovereign_id }
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let engine_pool = EnginePda::EnginePool {
        sovereign: &sovereign.address,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let token_vault = EnginePda::TokenVault {
        engine_pool: &engine_pool.address,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let gor_vault = EnginePda::GorVault {
        engine_pool: &engine_pool.address,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    let page_zero = EnginePda::BinArray {
        sovereign: &sovereign.address,
        page_index: 0,
    }
    .derive(&ids.engine.to_bytes())
    .map_err(RuntimeError::Pda)?;
    crate::validate_runtime_metas(
        instruction.account_schema(),
        accounts,
        &[
            sovereign.address,
            engine_pool.address,
            accounts[2].key.to_bytes(),
            accounts[3].key.to_bytes(),
            accounts[4].key.to_bytes(),
            token_vault.address,
            gor_vault.address,
            page_zero.address,
            accounts[8].key.to_bytes(),
            solana_system_interface::program::ID.to_bytes(),
        ],
    )?;
    if accounts[0].owner != &ids.coordinator {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if accounts[0]
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .len()
        != sovereign_len
    {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    if accounts[2].owner != &solana_system_interface::program::ID
        || !accounts[2]
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for index in [1, 5, 6, 7] {
        if accounts[index].owner != &solana_system_interface::program::ID
            || !accounts[index]
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::Program(
                ProgramError::AccountAlreadyInitialized,
            ));
        }
    }
    if base_price == 0
        || requested_inventory == 0
        || min_initial_inventory_received == 0
        || min_initial_inventory_received > requested_inventory
        || creator_swap_fee_bps != 10
    {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let (mint, source) = crate::token_vault::load_mint_and_wallet_token_snapshot(
        &accounts[4],
        &accounts[3],
        &ExpectedWalletTokenAccount {
            address: *accounts[4].key,
            mint: *accounts[3].key,
            authority: *accounts[2].key,
            token_program: *accounts[8].key,
            kind: WalletTokenAccountKind::Trader,
        },
    )?;
    if source.balances.spendable_tokens < requested_inventory {
        return Err(RuntimeError::InsufficientTokenBalance);
    }
    Ok(PreparedEngineInitialization {
        instruction,
        sovereign_data_len: sovereign_len,
        addresses: EngineInitializationAddresses {
            sovereign,
            engine_pool,
            token_vault,
            gor_vault,
            page_zero,
        },
        creator: *accounts[2].key,
        mint_address: *accounts[3].key,
        token_program: *accounts[8].key,
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
        mint,
        source,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::vec::Vec;
    use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};

    mod eligibility;

    fn with_accounts(
        program: Pubkey,
        withheld: Option<u64>,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        with_accounts_for_length(program, withheld, Sovereign::LEN, test);
    }

    fn with_accounts_for_length(
        program: Pubkey,
        withheld: Option<u64>,
        sovereign_len: usize,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        crate::creation::tests::with_source_accounts(program, withheld, |outer, ids, data| {
            let creation =
                crate::creation::prepare_sovereign_creation(&ids.coordinator, ids, outer, data)
                    .unwrap();
            let instruction = creation.initialize_pool_instruction().unwrap();
            let indices = [6, 8, 0, 12, 13, 11, 10, 9, 14, 16];
            let keys: Vec<_> = instruction
                .accounts
                .iter()
                .map(|meta| meta.pubkey)
                .collect();
            let mut owners: Vec<_> = indices.iter().map(|index| *outer[*index].owner).collect();
            owners[0] = ids.coordinator;
            let mut balances: Vec<_> = indices
                .iter()
                .map(|index| outer[*index].lamports())
                .collect();
            let mut storage: Vec<_> = indices
                .iter()
                .map(|index| outer[*index].try_borrow_data().unwrap().to_vec())
                .collect();
            storage[0].resize(sovereign_len, 0);
            let mut accounts: Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut balances)
                .zip(&mut storage)
                .enumerate()
                .map(|(index, (((key, owner), balance), bytes))| {
                    AccountInfo::new(
                        key,
                        instruction.accounts[index].is_signer,
                        instruction.accounts[index].is_writable,
                        balance,
                        bytes,
                        owner,
                        outer[indices[index]].executable,
                        0,
                    )
                })
                .collect();
            let before = snapshot(&accounts);
            test(&mut accounts, ids, &instruction.data);
            assert_eq!(snapshot(&accounts), before);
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

    #[test]
    fn engine_initialization_allocation_preserves_funding_and_signs_all_four_pdas() {
        for (program, withheld, token_length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            for balance_case in 0..3 {
                allocation_case(
                    program,
                    withheld,
                    token_length,
                    Rent::default(),
                    balance_case,
                    None,
                    "success",
                );
            }
        }
        allocation_case(
            TOKEN_2022_PROGRAM,
            None,
            170,
            Rent::free(),
            0,
            None,
            "success",
        );
    }

    #[test]
    fn engine_initialization_allocation_rejects_each_cpi_failure_and_bad_result() {
        for failure in 0..8 {
            for mode in [
                "error",
                "noop",
                "dirty",
                "wrong_size",
                "lamports",
                "owner",
                "identity",
                "writable",
                "signer",
                "executable",
                "unrelated",
                "borrow",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(10),
                    182,
                    Rent::default(),
                    1,
                    Some(failure),
                    mode,
                );
            }
        }
    }

    fn allocation_case(
        program: Pubkey,
        withheld: Option<u64>,
        token_length: usize,
        rent: Rent,
        balance_case: u8,
        failure: Option<usize>,
        mode: &str,
    ) {
        allocation_layout_case(
            program,
            withheld,
            token_length,
            rent,
            balance_case,
            (failure, mode),
            false,
        );
    }

    #[derive(Debug, PartialEq)]
    enum TestEngineAllocation {
        Frozen(alloc::boxed::Box<AllocatedEngineCreation>),
        FeePolicy(AllocatedFeePolicyEngineCreation),
    }

    #[derive(Debug, PartialEq)]
    enum TestEngineInitialization {
        Frozen(alloc::boxed::Box<InitializedEngineTokenVault>),
        FeePolicy(InitializedFeePolicyEngineTokenVault),
    }

    impl TestEngineInitialization {
        fn vault(&self) -> &TokenAccountSnapshot {
            match self {
                Self::Frozen(receipt) => receipt.vault(),
                Self::FeePolicy(receipt) => receipt.vault(),
            }
        }
    }

    impl TestEngineAllocation {
        fn common(&self) -> &AllocatedEngineCreation {
            match self {
                Self::Frozen(receipt) => receipt,
                Self::FeePolicy(receipt) => &receipt.inner,
            }
        }

        fn common_mut(&mut self) -> &mut AllocatedEngineCreation {
            match self {
                Self::Frozen(receipt) => receipt,
                Self::FeePolicy(receipt) => &mut receipt.inner,
            }
        }

        fn initialize(
            self,
            executing_program: &Pubkey,
            ids: &ProgramIds,
            accounts: &[AccountInfo<'_>],
            read_rent: impl FnOnce() -> Result<Rent, RuntimeError>,
            invoke: impl FnMut(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
        ) -> Result<TestEngineInitialization, RuntimeError> {
            match self {
                Self::Frozen(receipt) => receipt
                    .initialize_token_vault_with(
                        executing_program,
                        ids,
                        accounts,
                        read_rent,
                        invoke,
                    )
                    .map(alloc::boxed::Box::new)
                    .map(TestEngineInitialization::Frozen),
                Self::FeePolicy(receipt) => receipt
                    .initialize_token_vault_with(
                        executing_program,
                        ids,
                        accounts,
                        read_rent,
                        invoke,
                    )
                    .map(|initialized| {
                        assert_eq!(initialized.allocated().account_lengths()[0], 490);
                        assert_eq!(
                            initialized.allocated().prepared().token_program(),
                            accounts[8].key
                        );
                        assert_eq!(
                            initialized.allocated().account_balances()[1],
                            accounts[5].lamports()
                        );
                        TestEngineInitialization::FeePolicy(initialized)
                    }),
            }
        }
    }

    fn allocate_fixture<'info>(
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        rent: &Rent,
        fee_policy: bool,
        invoke: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<TestEngineAllocation, RuntimeError> {
        if fee_policy {
            allocate_fee_policy_engine_creation_with(
                &ids.engine,
                ids,
                accounts,
                data,
                || Ok(rent.clone()),
                invoke,
            )
            .map(|receipt| {
                assert_eq!(receipt.account_lengths()[0], 490);
                assert_eq!(receipt.prepared(), receipt.inner.prepared());
                assert_eq!(receipt.account_lengths(), receipt.inner.account_lengths());
                assert_eq!(receipt.account_balances(), receipt.inner.account_balances());
                assert_eq!(receipt.rent_minima(), receipt.inner.rent_minima());
                TestEngineAllocation::FeePolicy(receipt)
            })
        } else {
            allocate_engine_creation_with(
                &ids.engine,
                ids,
                accounts,
                data,
                || Ok(rent.clone()),
                invoke,
            )
            .map(alloc::boxed::Box::new)
            .map(TestEngineAllocation::Frozen)
        }
    }

    #[test]
    fn fee_policy_engine_allocation_rejects_wrong_layouts_and_invalid_preflight() {
        for length in [0, 811, 812, 813, 909, 910, 911] {
            with_accounts_for_length(LEGACY_TOKEN_PROGRAM, None, length, |accounts, ids, data| {
                let before = snapshot(accounts);
                let mut rent_reads = 0;
                let result = allocate_fee_policy_engine_creation_with(
                    &ids.engine,
                    ids,
                    accounts,
                    data,
                    || {
                        rent_reads += 1;
                        Err(RuntimeError::Program(ProgramError::Custom(5432)))
                    },
                    |_, _, _| panic!("invalid layout or Rent error must not invoke"),
                );
                assert_eq!(rent_reads, usize::from(length == 910));
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(if length == 910 {
                        ProgramError::Custom(5432)
                    } else {
                        ProgramError::InvalidAccountData
                    }))
                );
                if length == 910 {
                    assert_eq!(
                        prepare_engine_initialization(&ids.engine, ids, accounts, data),
                        Err(RuntimeError::Program(ProgramError::InvalidAccountData))
                    );
                    assert_eq!(
                        allocate_engine_creation_with(
                            &ids.engine,
                            ids,
                            accounts,
                            data,
                            || panic!("frozen allocation must reject V2 before Rent"),
                            |_, _, _| panic!("frozen allocation must not invoke")
                        ),
                        Err(RuntimeError::Program(ProgramError::InvalidAccountData))
                    );
                    assert_eq!(
                        allocate_fee_policy_engine_creation_checked(
                            &ids.engine,
                            ids,
                            accounts,
                            data
                        ),
                        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    );
                }
                assert_eq!(snapshot(accounts), before);
            });
        }
        for case in [
            "context",
            "wire",
            "count",
            "sovereign_signer",
            "creator_signer",
            "sovereign_owner",
            "sovereign_key",
            "target_owner",
            "occupied",
            "readonly",
            "alias",
            "token_program",
            "system",
            "source",
            "fee",
            "price",
            "minimum",
        ] {
            with_accounts_for_length(
                LEGACY_TOKEN_PROGRAM,
                None,
                SovereignV2::LEN,
                |accounts, ids, data| {
                    let before = snapshot(accounts);
                    let original = accounts.to_vec();
                    let mut encoded = data.to_vec();
                    match case {
                        "sovereign_signer" => accounts[0].is_signer = false,
                        "creator_signer" => accounts[2].is_signer = false,
                        "sovereign_owner" => accounts[0].owner = &LEGACY_TOKEN_PROGRAM,
                        "sovereign_key" => accounts[0].key = &LEGACY_TOKEN_PROGRAM,
                        "target_owner" => accounts[1].owner = &LEGACY_TOKEN_PROGRAM,
                        "occupied" => accounts[1].data = accounts[0].data.clone(),
                        "readonly" => accounts[1].is_writable = false,
                        "alias" => accounts[5] = accounts[1].clone(),
                        "token_program" => accounts[8].executable = false,
                        "system" => accounts[9].executable = false,
                        "source" => {
                            let mut bytes = accounts[4].try_borrow_mut_data().unwrap();
                            let mut source = Account::unpack(&bytes).unwrap();
                            source.amount -= 1;
                            Account::pack(source, &mut bytes).unwrap();
                        }
                        "fee" | "price" | "minimum" => {
                            let mut instruction = EngineInstruction::decode(data).unwrap();
                            let EngineInstruction::InitializePool {
                                creator_swap_fee_bps,
                                base_price,
                                min_initial_inventory_received,
                                ..
                            } = &mut instruction
                            else {
                                unreachable!()
                            };
                            match case {
                                "fee" => *creator_swap_fee_bps = 20,
                                "price" => *base_price = 0,
                                _ => *min_initial_inventory_received = 0,
                            }
                            encoded = instruction.encode().unwrap();
                        }
                        "wire" => encoded.push(0),
                        "context" | "count" => (),
                        _ => unreachable!(),
                    }
                    let result = allocate_fee_policy_engine_creation_with(
                        if case == "context" {
                            &ids.coordinator
                        } else {
                            &ids.engine
                        },
                        ids,
                        if case == "count" {
                            &mut accounts[..9]
                        } else {
                            accounts
                        },
                        &encoded,
                        || panic!("invalid preflight must precede Rent"),
                        |_, _, _| panic!("invalid preflight must not invoke"),
                    );
                    assert!(result.is_err(), "case {case}");
                    accounts.clone_from_slice(&original);
                    for (account, (_, bytes)) in accounts.iter().zip(&before) {
                        account
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(bytes);
                    }
                },
            );
        }
    }

    #[test]
    fn fee_policy_engine_allocation_checks_revised_rent_and_borrows_before_cpi() {
        for (program, withheld, token_length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
        ] {
            with_accounts_for_length(
                program,
                withheld,
                SovereignV2::LEN,
                |accounts, ids, data| {
                    let before = snapshot(accounts);
                    let targets = [1, 5, 6, 7];
                    let lengths = [490, token_length, 123, 3184];
                    let rent = Rent::default();
                    for (target, length) in targets.iter().zip(lengths) {
                        **accounts[*target].try_borrow_mut_lamports().unwrap() =
                            rent.minimum_balance(length);
                    }
                    for target in targets {
                        **accounts[target].try_borrow_mut_lamports().unwrap() -= 1;
                        assert_eq!(
                            allocate_fee_policy_engine_creation_with(
                                &ids.engine,
                                ids,
                                accounts,
                                data,
                                || Ok(rent.clone()),
                                |_, _, _| panic!("all rent minima must precede CPI")
                            ),
                            Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                        );
                        **accounts[target].try_borrow_mut_lamports().unwrap() += 1;
                    }
                    **accounts[1].try_borrow_mut_lamports().unwrap() = rent.minimum_balance(392);
                    assert_eq!(
                        allocate_fee_policy_engine_creation_with(
                            &ids.engine,
                            ids,
                            accounts,
                            data,
                            || Ok(rent.clone()),
                            |_, _, _| panic!("frozen pool rent is insufficient for V2")
                        ),
                        Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                    );
                    **accounts[1].try_borrow_mut_lamports().unwrap() = rent.minimum_balance(490);
                    let funded = snapshot(accounts);
                    for index in 0..accounts.len() {
                        let borrowed = accounts[index].clone();
                        let held = borrowed.try_borrow_mut_lamports().unwrap();
                        assert_eq!(
                            allocate_fee_policy_engine_creation_with(
                                &ids.engine,
                                ids,
                                accounts,
                                data,
                                || Ok(rent.clone()),
                                |_, _, _| panic!("held balance borrow must prevent CPI")
                            ),
                            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                        );
                        drop(held);
                        if !borrowed.executable {
                            let held = borrowed.try_borrow_mut_data().unwrap();
                            assert_eq!(
                                allocate_fee_policy_engine_creation_with(
                                    &ids.engine,
                                    ids,
                                    accounts,
                                    data,
                                    || Ok(rent.clone()),
                                    |_, _, _| panic!("held data borrow must prevent CPI")
                                ),
                                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                            );
                            drop(held);
                        }
                    }
                    assert_eq!(snapshot(accounts), funded);
                    for target in targets {
                        let balance = accounts[target].lamports();
                        **accounts[target].try_borrow_mut_lamports().unwrap() = 0;
                        assert_eq!(
                            allocate_fee_policy_engine_creation_with(
                                &ids.engine,
                                ids,
                                accounts,
                                data,
                                || Ok(Rent::free()),
                                |_, _, _| panic!("free rent still needs one lamport per target")
                            ),
                            Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                        );
                        **accounts[target].try_borrow_mut_lamports().unwrap() = balance;
                    }
                    for (account, (balance, _)) in accounts.iter().zip(&before) {
                        **account.try_borrow_mut_lamports().unwrap() = *balance;
                    }
                },
            );
        }
    }

    #[test]
    fn fee_policy_engine_allocation_preserves_funding_and_signs_all_four_pdas() {
        for (program, withheld, token_length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            for balance_case in 0..3 {
                allocation_layout_case(
                    program,
                    withheld,
                    token_length,
                    Rent::default(),
                    balance_case,
                    (None, "success"),
                    true,
                );
            }
            allocation_layout_case(
                program,
                withheld,
                token_length,
                Rent::free(),
                0,
                (None, "success"),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_engine_allocation_rejects_each_cpi_failure_and_bad_result() {
        for failure in 0..8 {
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
                "writable",
                "signer",
                "executable",
                "system_identity",
                "system_writable",
                "unrelated",
                "borrow",
            ] {
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    182,
                    Rent::default(),
                    1,
                    (Some(failure), mode),
                    true,
                );
            }
        }
    }

    fn allocation_layout_case(
        program: Pubkey,
        withheld: Option<u64>,
        token_length: usize,
        rent: Rent,
        balance_case: u8,
        (failure, mode): (Option<usize>, &str),
        fee_policy: bool,
    ) {
        allocation_sovereign_layout_case(
            program,
            withheld,
            token_length,
            rent,
            balance_case,
            (failure, mode),
            if fee_policy {
                SovereignV2::LEN
            } else {
                Sovereign::LEN
            },
        );
    }

    fn allocation_sovereign_layout_case(
        program: Pubkey,
        withheld: Option<u64>,
        token_length: usize,
        rent: Rent,
        balance_case: u8,
        (failure, mode): (Option<usize>, &str),
        sovereign_data_len: usize,
    ) {
        let fee_policy = sovereign_data_len != Sovereign::LEN;
        let maximum_mint = mode.starts_with("maximum_mint:");
        let mode = mode.strip_prefix("maximum_mint:").unwrap_or(mode);
        with_accounts(program, withheld, |accounts, ids, data| {
            let mut initialization_instruction = EngineInstruction::decode(data).unwrap();
            if let Some(inventory) = mode.strip_prefix("token_inventory_install_vector_") {
                let EngineInstruction::InitializePool {
                    requested_inventory,
                    min_initial_inventory_received,
                    ..
                } = &mut initialization_instruction
                else {
                    unreachable!()
                };
                *requested_inventory = inventory.parse().unwrap();
                *min_initial_inventory_received = 1;
            }
            if matches!(
                mode,
                "token_inventory_install_zero_capacity" | "token_inventory_install_overflow"
            ) {
                let EngineInstruction::InitializePool {
                    requested_inventory,
                    min_initial_inventory_received,
                    base_price,
                    ..
                } = &mut initialization_instruction
                else {
                    unreachable!()
                };
                *requested_inventory = if mode == "token_inventory_install_zero_capacity" {
                    3124
                } else {
                    6250
                };
                *min_initial_inventory_received = 1;
                if mode == "token_inventory_install_overflow" {
                    *base_price = u64::MAX;
                }
            }
            let encoded = initialization_instruction.encode().unwrap();
            let data = encoded.as_slice();
            let targets = [1, 5, 6, 7];
            let lengths = [if fee_policy { 490 } else { 392 }, token_length, 123, 3184];
            let allocation_owners = [ids.engine, program, ids.engine, ids.engine];
            let keys: Vec<_> = accounts.iter().map(|account| *account.key).collect();
            let owners: Vec<_> = accounts.iter().map(|account| *account.owner).collect();
            let mut balances: Vec<_> = accounts.iter().map(AccountInfo::lamports).collect();
            let mut storage: Vec<_> = accounts
                .iter()
                .map(|account| account.try_borrow_data().unwrap().to_vec())
                .collect();
            #[cfg(feature = "creation-eligibility")]
            if maximum_mint {
                let f = crate::creation_funding::eligibility::tests::maximum_metadata_fixture();
                let base = storage[3][..spl_token_2022::state::Mint::LEN].to_vec();
                storage[3] = f.accounts[9].try_borrow_data().unwrap().to_vec();
                storage[3][..base.len()].copy_from_slice(&base);
                assert_eq!(storage[3].len(), 65_885);
            }
            #[cfg(not(feature = "creation-eligibility"))]
            assert!(!maximum_mint);
            storage[0].resize(sovereign_data_len, 0);
            let mut frozen_storage = alloc::vec![0; EnginePool::LEN];
            let mut frozen_balance = 0;
            let mut allocation_storage: Vec<_> = lengths
                .iter()
                .map(|length| alloc::vec![0; *length])
                .collect();
            let mut allocation_balances = [0; 4];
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
            let allocated: Vec<_> = allocation_storage
                .iter_mut()
                .zip(&mut allocation_balances)
                .enumerate()
                .map(|(slot, (bytes, balance))| {
                    AccountInfo::new(
                        &keys[targets[slot]],
                        false,
                        true,
                        balance,
                        bytes,
                        &allocation_owners[slot],
                        false,
                        0,
                    )
                })
                .collect();
            let frozen_pool = AccountInfo::new(
                &keys[1],
                false,
                true,
                &mut frozen_balance,
                &mut frozen_storage,
                &ids.engine,
                false,
                0,
            );
            **local[2].try_borrow_mut_lamports().unwrap() = 0;
            for (slot, target) in targets.iter().enumerate() {
                let minimum = rent.minimum_balance(lengths[slot]).max(1);
                **local[*target].try_borrow_mut_lamports().unwrap() = match balance_case {
                    0 => minimum,
                    1 => minimum + 333,
                    _ => u64::MAX,
                };
            }
            if mode.starts_with("token_inventory_") && withheld.is_some() {
                let mut bytes = local[3].try_borrow_mut_data().unwrap();
                let mut mint =
                    StateWithExtensionsMut::<spl_token_2022::state::Mint>::unpack(&mut bytes)
                        .unwrap();
                let config = mint.get_extension_mut::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>().unwrap();
                config.older_transfer_fee = spl_token_2022::extension::transfer_fee::TransferFee {
                    epoch: 0.into(),
                    transfer_fee_basis_points: (if mode.ends_with("_zero_fee") { 0 } else { 100 })
                        .into(),
                    maximum_fee: u64::MAX.into(),
                };
                config.newer_transfer_fee = spl_token_2022::extension::transfer_fee::TransferFee {
                    epoch: 42.into(),
                    transfer_fee_basis_points: 250.into(),
                    maximum_fee: 19.into(),
                };
            }
            let before = snapshot(&local);
            let addresses = prepare_engine_initialization_for_length(
                &ids.engine,
                ids,
                &local,
                data,
                sovereign_data_len,
            )
            .unwrap()
            .addresses;
            let source = local[4].clone();
            let empty_data = local[1].data.clone();
            let mut held = None;
            let mut calls = 0;
            let result = allocate_fixture(
                ids,
                &mut local,
                data,
                &rent,
                fee_policy,
                |instruction, infos, seeds| {
                    let slot = calls / 2;
                    let target = targets[slot];
                    let allocating = calls % 2 == 0;
                    let inject = !mode.starts_with("token_") && failure == Some(calls);
                    calls += 1;
                    assert_eq!(infos.len(), 2);
                    assert_eq!(infos[0].key, &keys[target]);
                    assert_eq!(infos[1].key, &solana_system_interface::program::ID);
                    assert_eq!(seeds.len(), 1);
                    let expected_seeds = match slot {
                        0 => alloc::vec![
                            b"engine_pool".to_vec(),
                            addresses.sovereign.address.to_vec(),
                            alloc::vec![addresses.engine_pool.bump]
                        ],
                        1 => alloc::vec![
                            b"token_vault".to_vec(),
                            addresses.engine_pool.address.to_vec(),
                            alloc::vec![addresses.token_vault.bump]
                        ],
                        2 => alloc::vec![
                            b"gor_vault".to_vec(),
                            addresses.engine_pool.address.to_vec(),
                            alloc::vec![addresses.gor_vault.bump]
                        ],
                        3 => alloc::vec![
                            b"bin_array".to_vec(),
                            addresses.sovereign.address.to_vec(),
                            0_u32.to_le_bytes().to_vec(),
                            alloc::vec![addresses.page_zero.bump]
                        ],
                        _ => unreachable!(),
                    };
                    assert_eq!(
                        seeds[0]
                            .iter()
                            .map(|seed| seed.to_vec())
                            .collect::<Vec<_>>(),
                        expected_seeds
                    );
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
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
                                lengths[slot] as u64
                            )
                        );
                        infos[0].data = allocated[slot].data.clone();
                    } else {
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::assign(
                                &keys[target],
                                &allocation_owners[slot]
                            )
                        );
                        infos[0].owner = &allocation_owners[slot];
                    }
                    if inject {
                        match mode {
                            "error_after" => return Err(ProgramError::Custom(4321)),
                            "dirty" => infos[0].try_borrow_mut_data()?[0] = 1,
                            "wrong_size" => infos[0].data = empty_data.clone(),
                            "frozen_size" => infos[0].data = frozen_pool.data.clone(),
                            "lamports" => **infos[0].try_borrow_mut_lamports()? += 1,
                            "owner" => {
                                infos[0].owner = if allocating {
                                    &allocation_owners[slot]
                                } else {
                                    &solana_system_interface::program::ID
                                }
                            }
                            "identity" => infos[0].key = &ids.coordinator,
                            "writable" => infos[0].is_writable = false,
                            "signer" => infos[0].is_signer = true,
                            "executable" => infos[0].executable = true,
                            "system_identity" => infos[1].key = &ids.coordinator,
                            "system_writable" => infos[1].is_writable = true,
                            "unrelated" => source.try_borrow_mut_data()?[0] ^= 1,
                            "borrow" => held = Some(allocated[slot].try_borrow_mut_data()?),
                            _ => unreachable!(),
                        }
                    }
                    Ok(())
                },
            );
            drop(held);
            if let Some(failure) = failure.filter(|_| !mode.starts_with("token_")) {
                let expected = match mode {
                    "error" | "error_after" => RuntimeError::Program(ProgramError::Custom(4321)),
                    "borrow" => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                    _ => RuntimeError::AccountRelationship,
                };
                assert_eq!(result, Err(expected), "CPI {failure}, mode {mode}");
                assert_eq!(calls, failure + 1);
                if failure > 0 && mode == "error" {
                    assert_eq!(local[1].data_len(), lengths[0]);
                }
                return;
            }
            let result = result.unwrap();
            assert_eq!(calls, 8);
            assert_eq!(result.common().account_lengths(), &lengths);
            assert_eq!(
                result.common().prepared().instruction().encode().unwrap(),
                data
            );
            for (slot, target) in targets.iter().enumerate() {
                assert_eq!(result.common().account_balances()[slot], before[*target].0);
                assert_eq!(
                    result.common().rent_minima()[slot],
                    rent.minimum_balance(lengths[slot]).max(1)
                );
                assert_eq!(local[*target].owner, &allocation_owners[slot]);
                assert_eq!(local[*target].data_len(), lengths[slot]);
                assert!(local[*target]
                    .try_borrow_data()
                    .unwrap()
                    .iter()
                    .all(|byte| *byte == 0));
            }
            for (index, account) in local.iter().enumerate() {
                assert_eq!(account.lamports(), before[index].0);
                if !targets.contains(&index) {
                    assert_eq!(account.owner, &owners[index]);
                    assert_eq!(
                        &**account.try_borrow_data().unwrap(),
                        before[index].1.as_slice()
                    );
                }
            }
            if mode.starts_with("token_") {
                token_initialization_case(result, &mut local, ids, &rent, failure, mode);
            }
        });
    }

    #[test]
    fn fee_policy_engine_token_vault_matches_spl_initialization_and_preserves_accounts() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            for balance_case in 0..3 {
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    balance_case,
                    (None, "token_success"),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_engine_token_vault_tracks_native_rent_and_donations() {
        for (program, length) in [(LEGACY_TOKEN_PROGRAM, 165), (TOKEN_2022_PROGRAM, 170)] {
            for balance_case in 0..3 {
                allocation_layout_case(
                    program,
                    None,
                    length,
                    Rent::default(),
                    balance_case,
                    (None, "token_native"),
                    true,
                );
            }
            allocation_layout_case(
                program,
                None,
                length,
                Rent::free(),
                0,
                (None, "token_native"),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_engine_token_vault_stops_on_cpi_faults_and_all_role_drift() {
        for (program, withheld, length, steps) in [
            (LEGACY_TOKEN_PROGRAM, None, 165, 1),
            (TOKEN_2022_PROGRAM, None, 170, 2),
            (TOKEN_2022_PROGRAM, Some(0), 182, 2),
        ] {
            for failure in 0..steps {
                for mode in [
                    "token_error",
                    "token_error_after",
                    "token_noop",
                    "token_data",
                    "token_lamports",
                    "token_unrelated",
                    "token_borrow",
                    "token_balance_borrow",
                ] {
                    allocation_layout_case(
                        program,
                        withheld,
                        length,
                        Rent::default(),
                        1,
                        (Some(failure), mode),
                        true,
                    );
                }
                for role in 0..10 {
                    let mode = alloc::format!("token_balance_{role}");
                    allocation_layout_case(
                        program,
                        withheld,
                        length,
                        Rent::default(),
                        1,
                        (Some(failure), &mode),
                        true,
                    );
                }
                for role in [0, 1, 3, 4, 5, 6, 7] {
                    let mode = alloc::format!("token_bytes_{role}");
                    allocation_layout_case(
                        program,
                        withheld,
                        length,
                        Rent::default(),
                        1,
                        (Some(failure), &mode),
                        true,
                    );
                }
            }
        }
    }

    #[test]
    fn fee_policy_engine_token_vault_rejects_stale_allocations_and_pre_cpi_borrows() {
        for mode in [
            "token_stale_balance",
            "token_stale_data",
            "token_stale_source",
            "token_stale_mint",
            "token_signature",
            "token_creator_signature",
            "token_rent",
            "token_higher_rent",
            "token_preborrow",
            "token_wrong_program",
            "token_wrong_key",
            "token_count",
            "token_sovereign_owner",
            "token_vault_owner",
            "token_vault_size",
            "token_frozen_sovereign",
            "token_frozen_pool",
            "token_pool_readonly",
            "token_source_alias",
            "token_program_executable",
            "token_system_executable",
        ] {
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                182,
                Rent::default(),
                1,
                (None, mode),
                true,
            );
        }
        for role in 0..10 {
            let mode = alloc::format!("token_preborrow_balance_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
            if role < 8 {
                let mode = alloc::format!("token_preborrow_data_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    None,
                    170,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
    }

    #[test]
    fn engine_initialization_token_vault_matches_spl_processor_and_preserves_accounts() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            allocation_case(
                program,
                withheld,
                length,
                Rent::default(),
                1,
                None,
                "token_success",
            );
        }
    }

    #[test]
    fn engine_initialization_token_vault_tracks_native_rent_and_donations() {
        for (program, length) in [(LEGACY_TOKEN_PROGRAM, 165), (TOKEN_2022_PROGRAM, 170)] {
            for balance_case in [0, 1] {
                allocation_case(
                    program,
                    None,
                    length,
                    Rent::default(),
                    balance_case,
                    None,
                    "token_native",
                );
            }
            allocation_case(program, None, length, Rent::free(), 0, None, "token_native");
        }
    }

    #[test]
    fn engine_initialization_token_vault_stops_on_each_cpi_error_or_bad_effect() {
        for failure in 0..2 {
            for mode in [
                "token_error",
                "token_noop",
                "token_data",
                "token_lamports",
                "token_unrelated",
                "token_borrow",
            ] {
                allocation_case(
                    TOKEN_2022_PROGRAM,
                    Some(10),
                    182,
                    Rent::default(),
                    1,
                    Some(failure),
                    mode,
                );
            }
        }
        allocation_case(
            LEGACY_TOKEN_PROGRAM,
            None,
            165,
            Rent::default(),
            1,
            Some(0),
            "token_error",
        );
        allocation_case(
            LEGACY_TOKEN_PROGRAM,
            None,
            165,
            Rent::default(),
            1,
            Some(0),
            "token_noop",
        );
    }

    #[test]
    fn engine_initialization_token_vault_rejects_stale_allocation_before_cpi() {
        for mode in [
            "token_stale_balance",
            "token_stale_data",
            "token_stale_source",
            "token_signature",
            "token_rent",
            "token_preborrow",
            "token_wrong_program",
            "token_wrong_key",
        ] {
            allocation_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                None,
                mode,
            );
        }
    }

    fn token_initialization_case(
        mut allocated: TestEngineAllocation,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        rent: &Rent,
        failure: Option<usize>,
        mode: &str,
    ) {
        let native = mode == "token_native" || mode.ends_with("_native");
        if native {
            const LEGACY_NATIVE: Pubkey =
                solana_pubkey::pubkey!("So11111111111111111111111111111111111111112");
            let mint = if *accounts[8].key == LEGACY_TOKEN_PROGRAM {
                &LEGACY_NATIVE
            } else {
                &spl_token_2022::native_mint::ID
            };
            accounts[3].key = mint;
            allocated.common_mut().prepared.mint_address = *mint;
            let mut source_bytes = accounts[4].try_borrow_mut_data().unwrap();
            let mut base = Account::unpack(&source_bytes[..Account::LEN]).unwrap();
            base.mint = *mint;
            let reserve = rent.minimum_balance(source_bytes.len());
            base.is_native = Some(reserve).into();
            **accounts[4].try_borrow_mut_lamports().unwrap() = base.amount + reserve;
            Account::pack(base, &mut source_bytes[..Account::LEN]).unwrap();
        }
        let before = snapshot(accounts);
        let source = accounts[4].clone();
        let vault = accounts[5].clone();
        let borrowed_role = mode
            .strip_prefix("token_preborrow_data_")
            .or_else(|| mode.strip_prefix("token_preborrow_balance_"))
            .map(|role| accounts[role.parse::<usize>().unwrap()].clone());
        let mut held = None;
        let mut held_lamports = None;
        match mode {
            "token_stale_balance" => **accounts[5].try_borrow_mut_lamports().unwrap() += 1,
            "token_stale_data" => accounts[1].try_borrow_mut_data().unwrap()[0] = 1,
            "token_stale_source" => {
                let mut bytes = accounts[4].try_borrow_mut_data().unwrap();
                let mut base = Account::unpack(&bytes[..Account::LEN]).unwrap();
                base.amount += 1;
                Account::pack(base, &mut bytes[..Account::LEN]).unwrap();
            }
            "token_signature" => accounts[0].is_signer = false,
            "token_creator_signature" => accounts[2].is_signer = false,
            "token_stale_mint" => accounts[3].try_borrow_mut_data().unwrap()[44] ^= 1,
            "token_sovereign_owner" => accounts[0].owner = &LEGACY_TOKEN_PROGRAM,
            "token_sovereign_layout_changed" => eligibility::replace_sovereign_layout(&accounts[0]),
            "token_vault_owner" => accounts[5].owner = &solana_system_interface::program::ID,
            "token_vault_size" => accounts[5].data = accounts[6].data.clone(),
            "token_pool_readonly" => accounts[1].is_writable = false,
            "token_source_alias" => accounts[4] = accounts[5].clone(),
            "token_program_executable" => accounts[8].executable = false,
            "token_system_executable" => accounts[9].executable = false,
            "token_frozen_sovereign" | "token_frozen_pool" => {
                let (index, length) = if mode == "token_frozen_sovereign" {
                    (0, Sovereign::LEN)
                } else {
                    (1, EnginePool::LEN)
                };
                let mut bytes = accounts[index].try_borrow_mut_data().unwrap();
                let storage = core::mem::take(&mut *bytes);
                *bytes = &mut storage[..length];
            }
            "token_preborrow" => held = Some(vault.try_borrow_mut_data().unwrap()),
            "token_wrong_key" => accounts[3].key = &solana_system_interface::program::ID,
            _ => (),
        }
        if mode.starts_with("token_preborrow_data_") {
            held = Some(
                borrowed_role
                    .as_ref()
                    .unwrap()
                    .try_borrow_mut_data()
                    .unwrap(),
            );
        } else if mode.starts_with("token_preborrow_balance_") {
            held_lamports = Some(
                borrowed_role
                    .as_ref()
                    .unwrap()
                    .try_borrow_mut_lamports()
                    .unwrap(),
            );
        }
        let reject_before_cpi = failure.is_none()
            && !["token_success", "token_native"].contains(&mode)
            && !mode.starts_with("token_inventory_");
        let mut calls = 0;
        let result = allocated.initialize(
            if mode == "token_wrong_program" {
                &ids.coordinator
            } else {
                &ids.engine
            },
            ids,
            if mode == "token_count" {
                &accounts[..9]
            } else {
                accounts
            },
            || {
                if mode == "token_rent" {
                    Err(RuntimeError::Program(ProgramError::Custom(5432)))
                } else if mode == "token_higher_rent" {
                    let mut higher_rent = rent.clone();
                    higher_rent.exemption_threshold *= 2.0;
                    Ok(higher_rent)
                } else {
                    Ok(rent.clone())
                }
            },
            |instruction, infos| {
                assert!(!reject_before_cpi, "{mode} must fail before invocation");
                let expected_instruction = if *accounts[8].key == LEGACY_TOKEN_PROGRAM || calls == 1
                {
                    spl_token_2022::instruction::initialize_account3(
                        accounts[8].key,
                        accounts[5].key,
                        accounts[3].key,
                        accounts[1].key,
                    )
                    .unwrap()
                } else {
                    spl_token_2022::instruction::initialize_immutable_owner(
                        accounts[8].key,
                        accounts[5].key,
                    )
                    .unwrap()
                };
                assert_eq!(instruction, &expected_instruction);
                assert_eq!(infos[0].key, accounts[5].key);
                assert!(!infos[0].is_signer && infos[0].is_writable);
                assert_eq!(infos.last().unwrap().key, accounts[8].key);
                assert!(infos.last().unwrap().executable);
                let inject = failure == Some(calls);
                calls += 1;
                if inject && mode == "token_error" {
                    return Err(ProgramError::Custom(4321));
                }
                if inject && mode == "token_noop" {
                    return Ok(());
                }
                simulate_token_initialization(instruction, infos, rent)?;
                if inject {
                    match mode {
                        "token_error_after" => return Err(ProgramError::Custom(4321)),
                        "token_data" => infos[0].try_borrow_mut_data()?[0] ^= 1,
                        "token_lamports" => **infos[0].try_borrow_mut_lamports()? += 1,
                        "token_unrelated" => source.try_borrow_mut_data()?[0] ^= 1,
                        "token_borrow" => held = Some(vault.try_borrow_mut_data()?),
                        "token_balance_borrow" => {
                            held_lamports = Some(vault.try_borrow_mut_lamports()?)
                        }
                        mode if mode.starts_with("token_balance_") => {
                            let role = mode
                                .strip_prefix("token_balance_")
                                .unwrap()
                                .parse::<usize>()
                                .unwrap();
                            **accounts[role].try_borrow_mut_lamports()? ^= 1;
                        }
                        mode if mode.starts_with("token_bytes_") => {
                            let role = mode
                                .strip_prefix("token_bytes_")
                                .unwrap()
                                .parse::<usize>()
                                .unwrap();
                            accounts[role].try_borrow_mut_data()?[0] ^= 1;
                        }
                        _ => unreachable!(),
                    }
                }
                Ok(())
            },
        );
        drop(held);
        drop(held_lamports);
        if reject_before_cpi {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 0);
        } else if let Some(failure) = failure {
            let expected = match mode {
                "token_error" | "token_error_after" => {
                    RuntimeError::Program(ProgramError::Custom(4321))
                }
                "token_lamports" => RuntimeError::AccountRelationship,
                "token_borrow" | "token_balance_borrow" | "token_bytes_3" => {
                    RuntimeError::Program(ProgramError::AccountBorrowFailed)
                }
                mode if mode.starts_with("token_balance_") => RuntimeError::AccountRelationship,
                _ => RuntimeError::TokenSettlementMismatch,
            };
            assert_eq!(result, Err(expected), "step {failure}, {mode}");
            assert_eq!(calls, failure + 1);
            if (failure == 1 && mode == "token_error") || mode == "token_error_after" {
                assert!(accounts[5]
                    .try_borrow_data()
                    .unwrap()
                    .iter()
                    .any(|byte| *byte != 0));
            }
        } else {
            let initialized = result.unwrap();
            assert_eq!(
                calls,
                if *accounts[8].key == LEGACY_TOKEN_PROGRAM {
                    1
                } else {
                    2
                }
            );
            assert_eq!(initialized.vault().address, *accounts[5].key);
            let reserve = rent.minimum_balance(accounts[5].data_len());
            let expected_amount = if native {
                accounts[5].lamports() - reserve
            } else {
                0
            };
            assert_eq!(
                initialized.vault().balances.spendable_tokens,
                expected_amount
            );
            assert_eq!(initialized.vault().balances.withheld_tokens, 0);
            let bytes = accounts[5].try_borrow_data().unwrap();
            let base = Account::unpack(&bytes[..Account::LEN]).unwrap();
            assert_eq!(base.mint, *accounts[3].key);
            assert_eq!(base.owner, *accounts[1].key);
            assert_eq!(base.state, AccountState::Initialized);
            assert!(base.delegate.is_none() && base.close_authority.is_none());
            assert_eq!(
                Option::<u64>::from(base.is_native),
                if native { Some(reserve) } else { None }
            );
            assert_eq!(base.delegated_amount, 0);
            drop(bytes);
            for (index, account) in accounts.iter().enumerate() {
                assert_eq!(account.lamports(), before[index].0);
                if index != 5 {
                    assert_eq!(
                        &**account.try_borrow_data().unwrap(),
                        before[index].1.as_slice()
                    );
                }
                drop(account.try_borrow_mut_data().unwrap());
                drop(account.try_borrow_mut_lamports().unwrap());
            }
            if mode.starts_with("token_inventory_") {
                let TestEngineInitialization::FeePolicy(receipt) = initialized else {
                    panic!("inventory requires V2 receipt")
                };
                initial_inventory_case(receipt, accounts, ids, rent, mode);
            }
        }
    }

    #[test]
    fn fee_policy_initial_inventory_rejects_transfer_faults_and_protected_drift() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
        ] {
            for mode in [
                "token_inventory_fault_error",
                "token_inventory_fault_error_after",
                "token_inventory_fault_noop",
                "token_inventory_fault_credit",
                "token_inventory_fault_fee",
                "token_inventory_fault_borrow",
            ] {
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, mode),
                    true,
                );
            }
            for role in 0..10 {
                let mode = alloc::format!("token_inventory_fault_balance_{role}");
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
            for role in [0, 1, 3, 4, 5, 6, 7] {
                let mode = alloc::format!("token_inventory_fault_data_{role}");
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_initial_inventory_rejects_stale_preflight_and_insufficient_net() {
        for mode in [
            "token_inventory_pre_context",
            "token_inventory_pre_signer",
            "token_inventory_pre_alias",
            "token_inventory_pre_mint",
            "token_inventory_pre_source",
            "token_inventory_pre_rent",
            "token_inventory_pre_epoch",
            "token_inventory_pre_minimum",
            "token_inventory_pre_delegate",
        ] {
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                182,
                Rent::default(),
                1,
                (None, mode),
                true,
            );
        }
        for role in [1, 5, 6, 7] {
            for kind in ["balance", "data"] {
                let mode = alloc::format!("token_inventory_pre_{kind}_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    None,
                    170,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
        for role in 0..10 {
            let mode = alloc::format!("token_inventory_preborrow_balance_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
            if role < 8 {
                let mode = alloc::format!("token_inventory_preborrow_data_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    None,
                    170,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
        allocation_layout_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            182,
            Rent::default(),
            1,
            (None, "token_inventory_exact_minimum"),
            true,
        );
        allocation_layout_case(
            LEGACY_TOKEN_PROGRAM,
            None,
            165,
            Rent::default(),
            2,
            (None, "token_inventory_overflow_native"),
            true,
        );
    }

    #[test]
    fn fee_policy_initial_inventory_receipt_rechecks_all_accounts() {
        allocation_layout_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            182,
            Rent::default(),
            1,
            (None, "token_inventory_recheck"),
            true,
        );
    }

    #[cfg(feature = "creation-eligibility")]
    #[test]
    fn maximum_mint_inventory_keeps_bounded_snapshots_and_full_drift_checks() {
        allocation_layout_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            182,
            Rent::default(),
            1,
            (None, "maximum_mint:token_inventory_recheck"),
            true,
        );
    }

    #[test]
    fn zeroed_creation_page_requires_exact_length_and_available_borrow() {
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        for length in [BinArray::LEN - 1, BinArray::LEN, BinArray::LEN + 1] {
            let mut lamports = 1;
            let mut bytes = alloc::vec![0; length];
            let account = AccountInfo::new(
                &key,
                false,
                true,
                &mut lamports,
                &mut bytes,
                &owner,
                false,
                0,
            );
            assert_eq!(
                verify_zeroed_creation_page(&account, RuntimeError::AccountRelationship),
                if length == BinArray::LEN {
                    Ok(())
                } else {
                    Err(RuntimeError::AccountRelationship)
                }
            );
            let _held = account.try_borrow_mut_data().unwrap();
            assert_eq!(
                verify_zeroed_creation_page(&account, RuntimeError::AccountRelationship),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            );
        }
    }

    #[test]
    fn fee_policy_initial_inventory_measures_net_credit_and_excludes_native_surplus() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            for mode in [
                "token_inventory_success",
                "token_inventory_new_epoch",
                "token_inventory_delegate",
                "token_inventory_zero_fee",
            ] {
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, mode),
                    true,
                );
            }
            if withheld.is_none() {
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, "token_inventory_native"),
                    true,
                );
            }
        }
    }

    fn initial_inventory_case(
        mut initialized: InitializedFeePolicyEngineTokenVault,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        rent: &Rent,
        mode: &str,
    ) {
        let epoch = if mode.ends_with("_new_epoch") { 42 } else { 0 };
        if mode == "token_inventory_delegate" || mode == "token_inventory_pre_delegate" {
            let mut bytes = accounts[4].try_borrow_mut_data().unwrap();
            let mut base = Account::unpack(&bytes[..Account::LEN]).unwrap();
            base.delegate = Some(base.owner).into();
            base.delegated_amount = base.amount - u64::from(mode == "token_inventory_pre_delegate");
            Account::pack(base, &mut bytes[..Account::LEN]).unwrap();
        }
        let before = snapshot(accounts);
        let prior_vault = *initialized.vault();
        let has_fee = initialized
            .allocated
            .prepared()
            .mint()
            .transfer_fee_config
            .is_some();
        if mode == "token_inventory_overflow_native" {
            assert_eq!(
                initialized.transfer_inventory_with(
                    &ids.engine,
                    ids,
                    accounts,
                    || Ok(rent.clone()),
                    || panic!("native mint needs no epoch"),
                    |_, _| panic!("overflow must precede transfer")
                ),
                Err(RuntimeError::TokenCreditOverflow)
            );
            assert_eq!(snapshot(accounts), before);
            return;
        }
        let preview = initialized
            .prepare_inventory_transfer_with(
                &ids.engine,
                ids,
                accounts,
                || Ok(rent.clone()),
                || Ok(epoch),
            )
            .unwrap();
        assert_eq!(snapshot(accounts), before);
        let EngineInstruction::InitializePool {
            requested_inventory,
            ..
        } = initialized.allocated.prepared().instruction()
        else {
            unreachable!()
        };
        let gross = *requested_inventory;
        let fee = if has_fee && !mode.ends_with("_zero_fee") {
            if epoch == 42 {
                gross.div_ceil(40).min(19)
            } else {
                gross.div_ceil(100)
            }
        } else {
            0
        };
        assert_eq!(
            preview.transfer().amounts(),
            crate::transfer_fee::TokenTransferAmounts {
                gross,
                withheld: fee,
                net: gross - fee
            }
        );
        assert_eq!(
            preview.transfer_fee().epoch,
            if has_fee { epoch } else { 0 }
        );
        match mode {
            "token_inventory_pre_layout_changed" => {
                eligibility::replace_sovereign_layout(&accounts[0])
            }
            "token_inventory_pre_signer" => accounts[0].is_signer = false,
            "token_inventory_pre_alias" => accounts[4] = accounts[5].clone(),
            "token_inventory_pre_mint" => accounts[3].try_borrow_mut_data().unwrap()[44] ^= 1,
            "token_inventory_pre_source" => accounts[4].try_borrow_mut_data().unwrap()[64] ^= 1,
            "token_inventory_pre_minimum" | "token_inventory_exact_minimum" => {
                let EngineInstruction::InitializePool {
                    min_initial_inventory_received,
                    ..
                } = &mut initialized.allocated.inner.prepared.instruction
                else {
                    unreachable!()
                };
                *min_initial_inventory_received =
                    gross - fee + u64::from(mode == "token_inventory_pre_minimum");
            }
            mode if mode.starts_with("token_inventory_pre_balance_") => {
                let role = mode
                    .strip_prefix("token_inventory_pre_balance_")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                **accounts[role].try_borrow_mut_lamports().unwrap() += 1;
            }
            mode if mode.starts_with("token_inventory_pre_data_") => {
                let role = mode
                    .strip_prefix("token_inventory_pre_data_")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
            }
            _ => (),
        }
        let borrowed = mode
            .strip_prefix("token_inventory_preborrow_data_")
            .or_else(|| mode.strip_prefix("token_inventory_preborrow_balance_"))
            .map(|role| accounts[role.parse::<usize>().unwrap()].clone());
        let vault_account = accounts[5].clone();
        let mut held_data = None;
        let mut held_balance = None;
        if mode.starts_with("token_inventory_preborrow_data_") {
            held_data = Some(borrowed.as_ref().unwrap().try_borrow_mut_data().unwrap());
        }
        if mode.starts_with("token_inventory_preborrow_balance_") {
            held_balance = Some(
                borrowed
                    .as_ref()
                    .unwrap()
                    .try_borrow_mut_lamports()
                    .unwrap(),
            );
        }
        let reject_before = mode.starts_with("token_inventory_pre");
        let mut epoch_reads = 0;
        let mut calls = 0;
        let snapshot_pointer = initialized.expected.as_ptr();
        let snapshot_capacity = initialized.expected.capacity();
        assert!(initialized.expected[3].state.data.is_none());
        assert!(initialized.expected[3].data_digest.is_some());
        let snapshot_buffers: Vec<_> = initialized
            .expected
            .iter()
            .map(|snapshot| {
                snapshot
                    .state
                    .data
                    .as_ref()
                    .map(|bytes| (bytes.as_ptr(), bytes.len(), bytes.capacity()))
            })
            .collect();
        let result = initialized.transfer_inventory_with(
            if mode == "token_inventory_pre_context" {
                &ids.coordinator
            } else {
                &ids.engine
            },
            ids,
            accounts,
            || {
                if mode == "token_inventory_pre_rent" {
                    Err(RuntimeError::Program(ProgramError::Custom(111)))
                } else {
                    Ok(rent.clone())
                }
            },
            || {
                epoch_reads += 1;
                if mode == "token_inventory_pre_epoch" {
                    Err(RuntimeError::Program(ProgramError::Custom(222)))
                } else {
                    Ok(epoch)
                }
            },
            |instruction, infos| {
                assert!(!reject_before, "preflight must reject {mode}");
                calls += 1;
                let expected = if has_fee {
                    spl_token_2022::extension::transfer_fee::instruction::transfer_checked_with_fee(
                        accounts[8].key,
                        accounts[4].key,
                        accounts[3].key,
                        accounts[5].key,
                        accounts[2].key,
                        &[],
                        gross,
                        9,
                        fee,
                    )
                    .unwrap()
                } else {
                    spl_token_2022::instruction::transfer_checked(
                        accounts[8].key,
                        accounts[4].key,
                        accounts[3].key,
                        accounts[5].key,
                        accounts[2].key,
                        &[],
                        gross,
                        9,
                    )
                    .unwrap()
                };
                assert_eq!(instruction, &expected);
                assert_eq!(infos.len(), 5);
                for (info, role) in infos.iter().zip([4, 3, 5, 2, 8]) {
                    assert_eq!(info.key, accounts[role].key);
                }
                assert!(infos[3].is_signer);
                if mode == "token_inventory_fault_error" {
                    return Err(ProgramError::Custom(333));
                }
                if mode == "token_inventory_fault_noop" {
                    return Ok(());
                }
                simulate_initial_inventory_transfer(infos, gross, fee)?;
                match mode {
                    "token_inventory_fault_error_after" => return Err(ProgramError::Custom(333)),
                    "token_inventory_fault_credit" => infos[2].try_borrow_mut_data()?[64] ^= 1,
                    "token_inventory_fault_fee" => {
                        if has_fee {
                            let mut bytes = infos[2].try_borrow_mut_data()?;
                            let mut state = StateWithExtensionsMut::<Account>::unpack(&mut bytes)?;
                            state
                                .get_extension_mut::<TransferFeeAmount>()?
                                .withheld_amount = (fee + 1).into();
                        } else {
                            infos[0].try_borrow_mut_data()?[64] ^= 1;
                        }
                    }
                    "token_inventory_fault_borrow" => {
                        held_data = Some(vault_account.try_borrow_mut_data()?)
                    }
                    mode if mode.starts_with("token_inventory_fault_balance_") => {
                        let role = mode
                            .strip_prefix("token_inventory_fault_balance_")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        **accounts[role].try_borrow_mut_lamports()? ^= 1;
                    }
                    mode if mode.starts_with("token_inventory_fault_data_") => {
                        let role = mode
                            .strip_prefix("token_inventory_fault_data_")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        accounts[role].try_borrow_mut_data()?[0] ^= 1;
                    }
                    _ => (),
                }
                Ok(())
            },
        );
        drop(held_data);
        drop(held_balance);
        if let Ok(receipt) = &result {
            assert_eq!(receipt.expected.as_ptr(), snapshot_pointer);
            assert_eq!(receipt.expected.capacity(), snapshot_capacity);
            for (snapshot, original) in receipt.expected.iter().zip(snapshot_buffers) {
                assert_eq!(
                    snapshot.state.data.as_ref().map(|bytes| (
                        bytes.as_ptr(),
                        bytes.len(),
                        bytes.capacity()
                    )),
                    original
                );
            }
            assert_eq!(receipt.expected.len(), accounts.len());
            assert_eq!(receipt.expected.capacity(), accounts.len());
            assert!(receipt.expected[7].zeroed_page);
            assert!(receipt.expected[7].state.data.is_none());
            assert!(receipt.expected[3].state.data.is_none());
            assert!(receipt.expected[3].data_digest.is_some());
            if mode == "token_inventory_success" {
                for offset in 0..BinArray::LEN {
                    accounts[7].try_borrow_mut_data().unwrap()[offset] = 1;
                    assert_eq!(
                        receipt.verify_current_accounts(&ids.engine, ids, accounts),
                        Err(RuntimeError::TokenSettlementMismatch)
                    );
                    accounts[7].try_borrow_mut_data().unwrap()[offset] = 0;
                }
                receipt
                    .verify_current_accounts(&ids.engine, ids, accounts)
                    .unwrap();
            }
        }
        if reject_before {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 0);
            if mode == "token_inventory_pre_minimum" {
                assert_eq!(result, Err(RuntimeError::Coordinator(sovereign_protocol_abi::errors::CoordinatorError::InitialInventoryBelowMinimum)));
            }
            return;
        }
        if mode.starts_with("token_inventory_fault_") {
            assert!(result.is_err(), "{mode}");
            assert_eq!(calls, 1);
            if mode == "token_inventory_fault_error" || mode == "token_inventory_fault_error_after"
            {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::Custom(333)))
                );
            }
            if mode == "token_inventory_fault_error" || mode == "token_inventory_fault_noop" {
                assert_eq!(snapshot(accounts), before);
            } else {
                assert_ne!(snapshot(accounts), before);
            }
            return;
        }
        let received = result.unwrap();
        assert_eq!(calls, 1);
        assert_eq!(epoch_reads, usize::from(has_fee));
        assert_eq!(received.plan(), &preview);
        assert_eq!(received.initialized().vault(), &prior_vault);
        assert_eq!(received.policy().initial_inventory, gross - fee);
        assert_eq!(received.policy().revision, 0);
        assert_eq!(received.policy().sell_fee_bps, 10);
        assert_eq!(received.policy().buy_tiers[0].fee_bps, 10);
        assert_eq!(
            received.vault().balances.spendable_tokens,
            prior_vault.balances.spendable_tokens + gross - fee
        );
        assert_eq!(received.vault().balances.withheld_tokens, fee);
        received
            .verify_current_accounts(&ids.engine, ids, accounts)
            .unwrap();
        if mode == "token_inventory_recheck" {
            let mint_data = accounts[3].try_borrow_data().unwrap().to_vec();
            let last = mint_data.len() - 1;
            accounts[3].try_borrow_mut_data().unwrap()[last] ^= 1;
            assert_eq!(
                received.verify_current_accounts(&ids.engine, ids, accounts),
                Err(RuntimeError::TokenSettlementMismatch)
            );
            accounts[3].try_borrow_mut_data().unwrap()[last] ^= 1;
            *accounts[3].try_borrow_mut_data().unwrap() =
                alloc::boxed::Box::leak(mint_data[..last].to_vec().into_boxed_slice());
            assert_eq!(
                received.verify_current_accounts(&ids.engine, ids, accounts),
                Err(RuntimeError::TokenSettlementMismatch)
            );
            *accounts[3].try_borrow_mut_data().unwrap() =
                alloc::boxed::Box::leak(mint_data.into_boxed_slice());
            assert!(received
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .is_err());
            assert!(received
                .verify_current_accounts(&ids.engine, ids, &accounts[..9])
                .is_err());
            for role in 0..10 {
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                assert!(received
                    .verify_current_accounts(&ids.engine, ids, accounts)
                    .is_err());
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                accounts[role].is_signer = !accounts[role].is_signer;
                assert!(received
                    .verify_current_accounts(&ids.engine, ids, accounts)
                    .is_err());
                accounts[role].is_signer = !accounts[role].is_signer;
                if !accounts[role].executable && !accounts[role].data_is_empty() {
                    accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                    assert!(received
                        .verify_current_accounts(&ids.engine, ids, accounts)
                        .is_err());
                    accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
            }
            received
                .verify_current_accounts(&ids.engine, ids, accounts)
                .unwrap();
        }
        for (index, account) in accounts.iter().enumerate() {
            if ![4, 5].contains(&index) {
                assert_eq!(snapshot(core::slice::from_ref(account))[0], before[index]);
            }
            drop(account.try_borrow_mut_data().unwrap());
            drop(account.try_borrow_mut_lamports().unwrap());
        }
        if mode.starts_with("token_inventory_install_") {
            install_initial_engine_case(received, accounts, ids, mode);
        }
    }

    #[test]
    fn fee_policy_engine_install_binds_measured_state_and_preserves_other_accounts() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            allocation_layout_case(
                program,
                withheld,
                length,
                Rent::default(),
                1,
                (None, "token_inventory_install_success"),
                true,
            );
            if withheld.is_none() {
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, "token_inventory_install_native"),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_engine_install_rejects_stale_receipts_and_borrows_without_writes() {
        for mode in [
            "token_inventory_install_context",
            "token_inventory_install_count",
        ] {
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                182,
                Rent::default(),
                1,
                (None, mode),
                true,
            );
        }
        for role in 0..10 {
            for change in [
                "balance",
                "signer",
                "writable",
                "key",
                "owner",
                "executable",
                "hold_lamports",
            ] {
                let mode = alloc::format!("token_inventory_install_{change}_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    182,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
            if role < 8 {
                let mode = alloc::format!("token_inventory_install_hold_write_data_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    None,
                    170,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
        for role in [0, 1, 3, 4, 5, 6, 7] {
            let mode = alloc::format!("token_inventory_install_data_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
        for role in [1, 6, 7] {
            let mode = alloc::format!("token_inventory_install_hold_read_data_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_engine_install_rejects_invalid_economics_before_writes() {
        for mode in [
            "token_inventory_install_zero_capacity",
            "token_inventory_install_overflow",
        ] {
            allocation_layout_case(
                LEGACY_TOKEN_PROGRAM,
                None,
                165,
                Rent::default(),
                0,
                (None, mode),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_engine_install_receipt_rechecks_committed_state() {
        allocation_layout_case(
            TOKEN_2022_PROGRAM,
            Some(0),
            182,
            Rent::default(),
            1,
            (None, "token_inventory_install_recheck"),
            true,
        );
    }

    #[test]
    fn fee_policy_engine_install_preserves_capacity_vectors() {
        for inventory in [3125, 1_000_000, 1_000_000_000] {
            let mode = alloc::format!("token_inventory_install_vector_{inventory}");
            allocation_layout_case(
                LEGACY_TOKEN_PROGRAM,
                None,
                165,
                Rent::default(),
                0,
                (None, &mode),
                true,
            );
        }
    }

    fn install_initial_engine_case(
        received: VerifiedFeePolicyInitialInventory,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        mode: &str,
    ) {
        let before = snapshot(accounts);
        let policy = received.policy().clone();
        let inventory = policy.initial_inventory;
        let physical_tokens = received.vault().balances.spendable_tokens;
        let suffix = mode.strip_prefix("token_inventory_install_").unwrap();
        let reject = !matches!(suffix, "success" | "native" | "recheck")
            && !suffix.starts_with("vector_")
            && !suffix.starts_with("return_");
        if reject {
            if suffix == "sovereign_layout_changed" {
                eligibility::replace_sovereign_layout(&accounts[0]);
            }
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
            let unchanged = snapshot(accounts);
            let borrowed = accounts[role].clone();
            let held_read = if suffix.starts_with("hold_read_data_") {
                Some(borrowed.try_borrow_data().unwrap())
            } else {
                None
            };
            let held_write = if suffix.starts_with("hold_write_data_") {
                Some(borrowed.try_borrow_mut_data().unwrap())
            } else {
                None
            };
            let held_lamports = if suffix.starts_with("hold_lamports_") {
                Some(borrowed.try_borrow_mut_lamports().unwrap())
            } else {
                None
            };
            let result = received.install_engine_state_checked(
                if suffix == "context" {
                    &ids.coordinator
                } else {
                    &ids.engine
                },
                ids,
                if suffix == "count" {
                    &accounts[..9]
                } else {
                    accounts
                },
            );
            assert!(result.is_err(), "{mode}");
            if suffix.starts_with("hold_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            if suffix == "zero_capacity" {
                assert_eq!(
                    result,
                    Err(RuntimeError::Math(
                        sovereign_engine_math::MathError::ZeroCapacity
                    ))
                );
            }
            if suffix == "overflow" {
                assert_eq!(
                    result,
                    Err(RuntimeError::Math(
                        sovereign_engine_math::MathError::ArithmeticOverflow
                    ))
                );
            }
            drop(held_read);
            drop(held_write);
            drop(held_lamports);
            assert_eq!(snapshot(accounts), unchanged);
            return;
        }
        let retained_storage = [1, 6].map(|role| {
            let bytes = received.expected[role].state.data.as_ref().unwrap();
            (role, bytes.as_ptr(), bytes.len(), bytes.capacity())
        });
        let installed = received
            .install_engine_state_checked(&ids.engine, ids, accounts)
            .unwrap();
        assert!(installed.inventory.expected[7].state.data.is_none());
        let shared_page = installed.inventory.expected[7].page.as_ref().unwrap();
        assert!(core::ptr::eq(
            shared_page.as_ref(),
            installed.state().page_zero()
        ));
        assert_eq!(alloc::sync::Arc::strong_count(shared_page), 2);
        fn assert_send_sync<Value: Send + Sync>() {}
        assert_send_sync::<crate::creation::InitialEngineState>();
        assert_send_sync::<crate::creation::InitialFeePolicyEngineState>();
        for (role, pointer, length, capacity) in retained_storage {
            let bytes = installed.inventory.expected[role]
                .state
                .data
                .as_ref()
                .unwrap();
            assert_eq!(bytes.as_ptr(), pointer, "{mode}: role {role}");
            assert_eq!(bytes.len(), length, "{mode}: role {role}");
            assert_eq!(bytes.capacity(), capacity, "{mode}: role {role}");
        }
        installed
            .verify_current_accounts(&ids.engine, ids, accounts)
            .unwrap();
        assert_eq!(installed.inventory().policy(), &policy);
        let pool: EnginePoolV2 =
            crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.engine).unwrap();
        let gor: GorVault =
            crate::decode_runtime_account(&accounts[6], accounts[6].key, &ids.engine).unwrap();
        let page: BinArray =
            crate::decode_runtime_account(&accounts[7], accounts[7].key, &ids.engine).unwrap();
        assert!(crate::decode_runtime_account::<EnginePool>(
            &accounts[1],
            accounts[1].key,
            &ids.engine
        )
        .is_err());
        assert_eq!(&pool, installed.state().pool());
        assert_eq!(&gor, installed.state().gor_vault());
        assert_eq!(&page, installed.state().page_zero());
        assert_eq!(pool.account_version, 2);
        assert_eq!(pool.fee_policy, policy);
        assert_eq!(pool.initial_spendable_inventory, inventory);
        assert_eq!(pool.spendable_token_reserve, inventory);
        assert_eq!(pool.creator, accounts[2].key.to_bytes());
        assert_eq!(pool.rent_refund_recipient, accounts[2].key.to_bytes());
        assert_eq!(pool.coordinator_program, ids.coordinator.to_bytes());
        assert_eq!(pool.sovereign, accounts[0].key.to_bytes());
        assert_eq!(pool.token_mint, accounts[3].key.to_bytes());
        assert_eq!(pool.token_program, accounts[8].key.to_bytes());
        assert_eq!(pool.gor_vault, accounts[6].key.to_bytes());
        assert_eq!(pool.token_vault, accounts[5].key.to_bytes());
        assert_eq!(
            (
                pool.principal_gor_reserve,
                pool.outstanding_settled_tokens,
                pool.unclaimed_creator_fees
            ),
            (0, 0, 0)
        );
        assert_eq!(
            (
                pool.cumulative_creator_fees_accrued,
                pool.cumulative_creator_fees_claimed,
                pool.cumulative_gross_buy_token_debits,
                pool.cumulative_net_sell_token_credits
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(
            pool.pool_state,
            sovereign_protocol_abi::accounts::EngineState::Trading
        );
        assert_eq!(
            (
                pool.active_bin,
                pool.highest_allocated_page,
                pool.open_bin_array_count,
                pool.open_vault_count
            ),
            (0, 0, 1, 2)
        );
        assert_eq!(
            (pool.core_bins, pool.extension_bins, pool.total_bins),
            (5000, 1250, 6250)
        );
        assert_eq!(gor.accounted_principal_gor, 0);
        assert_eq!(gor.accounted_creator_fees, 0);
        assert_eq!(gor.engine_pool, accounts[1].key.to_bytes());
        assert_eq!(page.engine_pool, accounts[1].key.to_bytes());
        assert_eq!((page.page_index, page.initialized_bins), (0, 128));
        let economics = sovereign_engine_math::initialize_economics(
            pool.base_price,
            inventory,
            pool.token_decimals,
        )
        .unwrap();
        assert_eq!(pool.virtual_gor_offset, economics.virtual_gor_offset);
        assert_eq!(pool.bin_zero_capacity, economics.bin_zero_capacity);
        for (index, bin) in page.bins.iter().enumerate() {
            let capacity =
                sovereign_engine_math::bin_capacity(pool.bin_zero_capacity, index as u16).unwrap();
            assert_eq!(
                (bin.original_capacity, bin.tokens_remaining, bin.gor_locked),
                (capacity, capacity, 0)
            );
        }
        if mode.starts_with("token_inventory_install_vector_") {
            let expected = match inventory {
                3125 => (1, 6249),
                1_000_000 => (320, 1_003_085),
                1_000_000_000 => (320_000, 999_963_130),
                _ => unreachable!(),
            };
            assert_eq!(
                (pool.bin_zero_capacity, installed.state().nominal_capacity()),
                expected
            );
        }
        if mode.ends_with("_native") {
            assert_eq!(physical_tokens - pool.spendable_token_reserve, 333);
        }
        for (index, account) in accounts.iter().enumerate() {
            assert_eq!(account.lamports(), before[index].0);
            if ![1, 6, 7].contains(&index) {
                assert_eq!(
                    &**account.try_borrow_data().unwrap(),
                    before[index].1.as_slice()
                );
            }
            drop(account.try_borrow_mut_data().unwrap());
            drop(account.try_borrow_mut_lamports().unwrap());
        }
        if suffix == "recheck" {
            for index in 0..BinArray::LEN {
                accounts[7].try_borrow_mut_data().unwrap()[index] ^= 1;
                assert_eq!(
                    installed
                        .inventory()
                        .verify_current_accounts(&ids.engine, ids, accounts),
                    Err(RuntimeError::TokenSettlementMismatch),
                    "page byte {index}"
                );
                accounts[7].try_borrow_mut_data().unwrap()[index] ^= 1;
            }
            assert!(installed
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .is_err());
            assert!(installed
                .verify_current_accounts(&ids.engine, ids, &accounts[..9])
                .is_err());
            for role in 0..10 {
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                assert!(installed
                    .verify_current_accounts(&ids.engine, ids, accounts)
                    .is_err());
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                if !accounts[role].executable && !accounts[role].data_is_empty() {
                    accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                    assert!(installed
                        .verify_current_accounts(&ids.engine, ids, accounts)
                        .is_err());
                    accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
            }
            installed
                .verify_current_accounts(&ids.engine, ids, accounts)
                .unwrap();
        }
        if let Some(return_suffix) = suffix.strip_prefix("return_") {
            publish_initial_engine_case(installed, accounts, ids, return_suffix);
        }
    }

    #[test]
    fn fee_policy_engine_return_publishes_reconciled_measurements_and_physical_balances() {
        for (program, withheld, length) in [
            (LEGACY_TOKEN_PROGRAM, None, 165),
            (TOKEN_2022_PROGRAM, None, 170),
            (TOKEN_2022_PROGRAM, Some(0), 182),
            (TOKEN_2022_PROGRAM, Some(10), 182),
        ] {
            for suffix in if withheld.is_some() {
                &["success", "new_epoch", "zero_fee"][..]
            } else {
                &["success", "native"][..]
            } {
                let mode = alloc::format!("token_inventory_install_return_{suffix}");
                allocation_layout_case(
                    program,
                    withheld,
                    length,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
    }

    #[test]
    fn fee_policy_engine_return_rejects_stale_accounts_without_publication_or_writes() {
        for suffix in ["context", "count"] {
            let mode = alloc::format!("token_inventory_install_return_{suffix}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                182,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
        for role in 0..10 {
            for change in [
                "balance",
                "signer",
                "writable",
                "key",
                "owner",
                "executable",
            ] {
                let mode = alloc::format!("token_inventory_install_return_{change}_{role}");
                allocation_layout_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    182,
                    Rent::default(),
                    1,
                    (None, &mode),
                    true,
                );
            }
        }
        for role in [0, 1, 3, 4, 5, 6, 7] {
            let mode = alloc::format!("token_inventory_install_return_data_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                182,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
    }

    #[test]
    fn fee_policy_engine_return_propagates_borrow_failures_without_publication() {
        for role in 0..10 {
            let mode = alloc::format!("token_inventory_install_return_hold_lamports_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
        for role in 0..8 {
            let mode = alloc::format!("token_inventory_install_return_hold_data_{role}");
            allocation_layout_case(
                TOKEN_2022_PROGRAM,
                None,
                170,
                Rent::default(),
                1,
                (None, &mode),
                true,
            );
        }
    }

    fn publish_initial_engine_case(
        installed: InstalledFeePolicyEngineState,
        accounts: &mut [AccountInfo<'_>],
        ids: &ProgramIds,
        suffix: &str,
    ) {
        use sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1;
        use sovereign_protocol_abi::return_data::{
            decode_engine_return, EngineStateSnapshot, InitializePoolInventoryFeePolicyV1,
            RuntimeReturn,
        };
        if !matches!(suffix, "success" | "native" | "new_epoch" | "zero_fee") {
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
            let before = snapshot(accounts);
            let borrowed = accounts[role].clone();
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
            let mut publications = 0;
            let result = installed.publish_return_with(
                if suffix == "context" {
                    &ids.coordinator
                } else {
                    &ids.engine
                },
                ids,
                if suffix == "count" {
                    &accounts[..9]
                } else {
                    accounts
                },
                |_| publications += 1,
            );
            assert!(result.is_err(), "{suffix}");
            if suffix.starts_with("hold_") {
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            assert_eq!(publications, 0);
            drop(held_data);
            drop(held_lamports);
            assert_eq!(snapshot(accounts), before);
            return;
        }
        let before = snapshot(accounts);
        let prepared = installed
            .prepare_return_checked(&ids.engine, ids, accounts)
            .unwrap();
        let inventory = installed.inventory.policy.initial_inventory;
        let vault = installed.inventory.vault;
        let amounts = installed.inventory.plan.transfer.amounts();
        assert_eq!(
            prepared.policy,
            InventoryFeePolicyV1::creation_default(inventory).unwrap()
        );
        assert_eq!(prepared.minimum_inventory, 900_000_000);
        assert_eq!(prepared.transfer_fee, installed.inventory.plan.transfer_fee);
        assert_eq!(prepared.initialization.requested_inventory, 1_000_000_000);
        assert_eq!(prepared.initialization.source_debit, amounts.gross);
        assert_eq!(
            prepared.initialization.creation_transfer_fee,
            amounts.withheld
        );
        assert_eq!(prepared.initialization.actual_inventory, inventory);
        assert_eq!(prepared.initialization.actual_inventory, amounts.net);
        assert_eq!(
            prepared.initialization.virtual_gor_offset,
            installed.state.pool().virtual_gor_offset
        );
        assert_eq!(
            prepared.initialization.bin_zero_capacity,
            installed.state.pool().bin_zero_capacity
        );
        assert_eq!(
            (
                prepared.initialization.total_bins,
                prepared.initialization.initialized_bins
            ),
            (6250, 128)
        );
        assert_eq!(
            prepared.initialization.snapshot,
            EngineStateSnapshot {
                principal_gor_reserve: 0,
                spendable_token_reserve: inventory,
                unclaimed_creator_fees: 0,
                cumulative_creator_fees_accrued: 0,
                cumulative_creator_fees_claimed: 0,
                outstanding_settled_tokens: 0,
                actual_gor_vault_balance: accounts[6].lamports(),
                actual_spendable_token_vault_balance: vault.balances.spendable_tokens,
                token_vault_withheld_amount: vault.balances.withheld_tokens,
                active_bin: 0,
                active_page: 0,
                open_bin_array_count: 1,
                open_vault_count: 2,
                pool_state: sovereign_protocol_abi::accounts::EngineState::Trading,
            }
        );
        if suffix == "native" {
            assert_eq!(
                prepared
                    .initialization
                    .snapshot
                    .actual_spendable_token_vault_balance
                    - inventory,
                333
            );
        }
        assert_eq!(snapshot(accounts), before);
        let mut publications = 0;
        let mut captured = Vec::new();
        let published = installed
            .publish_return_with(&ids.engine, ids, accounts, |data| {
                publications += 1;
                captured.extend_from_slice(data);
            })
            .unwrap();
        assert_eq!(publications, 1);
        assert_eq!(captured.len(), 342);
        assert_eq!(&captured[..12], b"SOVENG4\0\x02\x10\x0a\x01");
        assert_eq!(published.encoded_return(), captured);
        assert_eq!(published.returned(), &prepared);
        assert_eq!(
            decode_engine_return::<InitializePoolInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &ids.engine.to_bytes(),
                    data: &captured
                }),
                &ids.engine.to_bytes(),
                &accounts[0].key.to_bytes(),
                &accounts[1].key.to_bytes()
            ),
            Ok(prepared)
        );
        published
            .installed()
            .verify_current_accounts(&ids.engine, ids, accounts)
            .unwrap();
        assert_eq!(snapshot(accounts), before);
    }

    pub(crate) fn initialize_for_coordinator_test<'info>(
        ids: &'info ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        storage: &[AccountInfo<'info>],
        epoch: u64,
    ) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
        let EngineInstruction::InitializePool {
            sovereign_id,
            base_price,
            requested_inventory,
            min_initial_inventory_received,
            ..
        } = EngineInstruction::decode(data).unwrap()
        else {
            unreachable!()
        };
        let transfer_fee_quote = crate::transfer_fee::load_transfer_fee_with_epoch(
            &accounts[3],
            accounts[3].key,
            accounts[8].key,
            || Ok(epoch),
        )?
        .quote();
        let draft = sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
            sovereign_id, base_price, requested_inventory, min_initial_inventory_received, transfer_fee_quote,
        }.encode().unwrap();
        execute_draft_for_coordinator_test(ids, accounts, &draft, storage, epoch)
    }

    pub(crate) fn execute_draft_for_coordinator_test<'info>(
        ids: &'info ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        storage: &[AccountInfo<'info>],
        epoch: u64,
    ) -> Result<PublishedFeePolicyEngineInitialization, RuntimeError> {
        let rent = Rent::default();
        let token_program = accounts[8].key;
        let mut calls = 0;
        let mut token_calls = 0;
        let mut publications = 0;
        let result = execute_engine_fee_policy_initialization_with(
            &ids.engine,
            ids,
            accounts,
            data,
            (|| Ok(rent.clone()), || Ok(epoch)),
            (
                |_, infos, seeds| {
                    let target = [0, 3, 2, 1][calls / 2];
                    assert_eq!(infos[0].key, storage[target].key);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                        *infos[0].key
                    );
                    if calls % 2 == 0 {
                        infos[0].data = storage[target].data.clone();
                    } else {
                        infos[0].owner = if target == 3 {
                            token_program
                        } else {
                            &ids.engine
                        };
                    }
                    calls += 1;
                    Ok(())
                },
                |instruction, infos| {
                    token_calls += 1;
                    simulate_creation_token_instruction(instruction, infos, &rent)
                },
            ),
            |_| publications += 1,
        );
        if result.is_ok() {
            assert_eq!(calls, 8);
            assert_eq!(
                token_calls,
                if *token_program == LEGACY_TOKEN_PROGRAM {
                    2
                } else {
                    3
                }
            );
            assert_eq!(publications, 1);
        } else {
            assert_eq!(publications, 0);
        }
        result
    }

    #[cfg(feature = "creation-eligibility")]
    pub(crate) fn execute_fee_policy_creation_fixture<'info>(
        ids: &ProgramIds,
        accounts: &mut [AccountInfo<'info>],
        data: &[u8],
        rent: &Rent,
        epoch: u64,
        invoke_system: impl FnMut(
            &Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> PublishedFeePolicyEngineInitialization {
        let mut published = Vec::new();
        let result = execute_engine_fee_policy_initialization_with(
            &ids.engine,
            ids,
            accounts,
            data,
            (|| Ok(rent.clone()), || Ok(epoch)),
            (invoke_system, |instruction, infos| {
                simulate_creation_token_instruction(instruction, infos, rent)
            }),
            |data| published = data.to_vec(),
        )
        .unwrap();
        assert_eq!(published, result.encoded_return());
        result
    }

    fn simulate_creation_token_instruction(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        rent: &Rent,
    ) -> Result<(), ProgramError> {
        use spl_token_2022::instruction::TokenInstruction;
        match TokenInstruction::unpack(&instruction.data)? {
            TokenInstruction::TransferChecked { amount, .. } => {
                simulate_initial_inventory_transfer(infos, amount, 0)
            }
            TokenInstruction::TransferFeeExtension => {
                let spl_token_2022::extension::transfer_fee::instruction::TransferFeeInstruction::TransferCheckedWithFee { amount, fee, .. } = spl_token_2022::extension::transfer_fee::instruction::TransferFeeInstruction::unpack(&instruction.data[1..])? else { panic!("unexpected transfer-fee instruction") };
                simulate_initial_inventory_transfer(infos, amount, fee)
            }
            _ => simulate_token_initialization(instruction, infos, rent),
        }
    }

    #[test]
    fn fee_policy_engine_entry_executes_draft_pipeline_and_publishes_once() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(0)),
            (TOKEN_2022_PROGRAM, Some(999)),
        ] {
            draft_entry_case(program, withheld, "success");
        }
    }

    #[test]
    fn fee_policy_engine_entry_rejects_wire_quote_and_sysvars_before_cpi() {
        for mode in [
            "frozen_wire",
            "other_wire",
            "trailing",
            "quote_epoch",
            "quote_rate",
            "quote_max",
            "epoch_error",
            "rent_error",
            "minimum",
            "zero_capacity",
            "overflow",
            "rent_short",
        ] {
            draft_entry_case(TOKEN_2022_PROGRAM, Some(0), mode);
        }
        for mode in ["quote_epoch", "quote_rate", "quote_max"] {
            draft_entry_case(LEGACY_TOKEN_PROGRAM, None, mode);
        }
        for length in 0..58 {
            draft_entry_case(
                TOKEN_2022_PROGRAM,
                Some(0),
                &alloc::format!("short_{length}"),
            );
        }
    }

    #[test]
    fn fee_policy_engine_entry_enforces_rounded_net_minimum() {
        for mode in ["rounding_exact_minimum", "rounding_above_minimum"] {
            draft_entry_case(TOKEN_2022_PROGRAM, Some(777), mode);
        }
    }

    #[test]
    fn fee_policy_engine_entry_authenticates_context_roles_and_borrows_before_cpi() {
        for mode in ["context", "count", "frozen_layout"] {
            draft_entry_case(TOKEN_2022_PROGRAM, None, mode);
        }
        for role in 0..10 {
            for change in [
                "key",
                "signer",
                "writable",
                "executable",
                "hold_lamports",
                "hold_data",
            ] {
                if change == "hold_data" && role >= 8 {
                    continue;
                }
                draft_entry_case(TOKEN_2022_PROGRAM, None, &alloc::format!("{change}_{role}"));
            }
        }
        for role in [0, 1, 2, 3, 4, 5, 6, 7] {
            draft_entry_case(TOKEN_2022_PROGRAM, None, &alloc::format!("owner_{role}"));
        }
    }

    #[test]
    fn fee_policy_engine_entry_stops_at_cpi_faults_without_publication() {
        for index in 0..8 {
            for kind in ["error", "noop"] {
                draft_entry_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    &alloc::format!("system_{kind}_{index}"),
                );
            }
        }
        for index in 0..3 {
            for kind in ["error", "noop", "dirty"] {
                draft_entry_case(
                    TOKEN_2022_PROGRAM,
                    Some(0),
                    &alloc::format!("token_{kind}_{index}"),
                );
            }
        }
    }

    fn draft_entry_case(program: Pubkey, withheld: Option<u64>, mode: &str) {
        let _ = draft_entry_case_for_length(
            program,
            withheld,
            mode,
            if mode == "frozen_layout" {
                Sovereign::LEN
            } else {
                SovereignV2::LEN
            },
        );
    }

    fn draft_entry_case_for_length(
        program: Pubkey,
        withheld: Option<u64>,
        mode: &str,
        sovereign_data_len: usize,
    ) -> Option<eligibility::EntryOutput> {
        use sovereign_protocol_abi::instructions::EngineFeePolicyInitializeInstruction;
        let mut output = None;
        with_accounts_for_length(
            program,
            withheld,
            sovereign_data_len,
            |outer, ids, frozen| {
                let keys: Vec<_> = outer.iter().map(|account| *account.key).collect();
                let owners: Vec<_> = outer.iter().map(|account| *account.owner).collect();
                let mut balances: Vec<_> = outer.iter().map(AccountInfo::lamports).collect();
                let mut bytes: Vec<_> = outer
                    .iter()
                    .map(|account| account.try_borrow_data().unwrap().to_vec())
                    .collect();
                let mut accounts: Vec<_> = keys
                    .iter()
                    .zip(&owners)
                    .zip(&mut balances)
                    .zip(&mut bytes)
                    .enumerate()
                    .map(|(index, (((key, owner), balance), bytes))| {
                        AccountInfo::new(
                            key,
                            outer[index].is_signer,
                            outer[index].is_writable,
                            balance,
                            bytes,
                            owner,
                            outer[index].executable,
                            0,
                        )
                    })
                    .collect();
                let rent = Rent::default();
                if withheld.is_some() {
                    use spl_token_2022::extension::transfer_fee::TransferFeeConfig;
                    let mut data = accounts[3].try_borrow_mut_data().unwrap();
                    let mut mint =
                        StateWithExtensionsMut::<spl_token_2022::state::Mint>::unpack(&mut data)
                            .unwrap();
                    let config = mint.get_extension_mut::<TransferFeeConfig>().unwrap();
                    config.older_transfer_fee.maximum_fee = u64::MAX.into();
                    config.newer_transfer_fee.maximum_fee = u64::MAX.into();
                }
                let target_roles = [1, 5, 6, 7];
                let lengths = [
                    490,
                    if program == LEGACY_TOKEN_PROGRAM {
                        165
                    } else if withheld.is_some() {
                        182
                    } else {
                        170
                    },
                    123,
                    3184,
                ];
                let mut storage: Vec<_> = lengths
                    .iter()
                    .map(|length| alloc::vec![0; *length])
                    .collect();
                let mut target_balances = [0; 4];
                let targets: Vec<_> = target_roles
                    .iter()
                    .zip(&mut storage)
                    .zip(&mut target_balances)
                    .map(|((role, bytes), balance)| {
                        AccountInfo::new(
                            &keys[*role],
                            false,
                            true,
                            balance,
                            bytes,
                            &ids.engine,
                            false,
                            0,
                        )
                    })
                    .collect();
                for (role, length) in target_roles.iter().zip(lengths) {
                    **accounts[*role].try_borrow_mut_lamports().unwrap() =
                        rent.minimum_balance(length);
                }
                let EngineInstruction::InitializePool {
                    sovereign_id,
                    mut base_price,
                    mut requested_inventory,
                    mut min_initial_inventory_received,
                    ..
                } = EngineInstruction::decode(frozen).unwrap()
                else {
                    unreachable!()
                };
                let mut quote = crate::transfer_fee::load_transfer_fee_with_epoch(
                    &accounts[3],
                    accounts[3].key,
                    accounts[8].key,
                    || Ok(42),
                )
                .unwrap()
                .quote();
                match mode {
                    "quote_epoch" => quote.epoch ^= 1,
                    "quote_rate" => quote.basis_points ^= 1,
                    "quote_max" => quote.maximum_fee ^= 1,
                    "minimum" => min_initial_inventory_received = requested_inventory,
                    "rounding_exact_minimum" | "rounding_above_minimum" => {
                        requested_inventory = 99_999_801;
                        min_initial_inventory_received =
                            98_999_802 + u64::from(mode == "rounding_above_minimum");
                    }
                    "zero_capacity" => {
                        requested_inventory = 3124;
                        min_initial_inventory_received = 1;
                    }
                    "overflow" => {
                        requested_inventory = 6250;
                        min_initial_inventory_received = 1;
                        base_price = u64::MAX;
                    }
                    "rent_short" => **accounts[1].try_borrow_mut_lamports().unwrap() -= 1,
                    _ => (),
                }
                let mut data =
                    EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
                        sovereign_id,
                        base_price,
                        requested_inventory,
                        min_initial_inventory_received,
                        transfer_fee_quote: quote,
                    }
                    .encode()
                    .unwrap();
                if mode == "frozen_wire" {
                    data = frozen.to_vec();
                }
                if mode == "other_wire" {
                    data = EngineInstruction::SetSwapFee { new_fee_bps: 10 }
                        .encode()
                        .unwrap();
                }
                if mode == "trailing" {
                    data.push(0);
                }
                if let Some(length) = mode.strip_prefix("short_") {
                    data.truncate(length.parse().unwrap());
                }
                let role = mode
                    .rsplit('_')
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .ok()
                    .filter(|role| *role < 10)
                    .unwrap_or(0);
                if mode.starts_with("key_") {
                    accounts[role].key = if role == 4 {
                        accounts[5].key
                    } else if accounts[role].key == &LEGACY_TOKEN_PROGRAM {
                        &sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM
                    } else {
                        &LEGACY_TOKEN_PROGRAM
                    };
                }
                if mode.starts_with("owner_") {
                    accounts[role].owner = if accounts[role].owner == &LEGACY_TOKEN_PROGRAM {
                        &sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM
                    } else {
                        &LEGACY_TOKEN_PROGRAM
                    };
                }
                if mode.starts_with("signer_") {
                    accounts[role].is_signer = !accounts[role].is_signer;
                }
                if mode.starts_with("writable_") {
                    accounts[role].is_writable = !accounts[role].is_writable;
                }
                if mode.starts_with("executable_") {
                    accounts[role].executable = !accounts[role].executable;
                }
                let before = snapshot(&accounts);
                let borrowed = accounts[role].clone();
                let held_data = if mode.starts_with("hold_data_") {
                    Some(borrowed.try_borrow_mut_data().unwrap())
                } else {
                    None
                };
                let held_lamports = if mode.starts_with("hold_lamports_") {
                    Some(borrowed.try_borrow_mut_lamports().unwrap())
                } else {
                    None
                };
                let mut system_calls = 0;
                let mut token_calls = 0;
                let mut publications = 0;
                let mut epoch_reads = 0;
                let sovereign = accounts[0].clone();
                let result = execute_engine_fee_policy_initialization_with(
                    if mode == "context" {
                        &ids.coordinator
                    } else {
                        &ids.engine
                    },
                    ids,
                    if mode == "count" {
                        &mut accounts[..9]
                    } else {
                        &mut accounts
                    },
                    &data,
                    (
                        || {
                            if mode == "rent_resize" {
                                eligibility::replace_sovereign_layout(&sovereign);
                            }
                            if mode == "rent_error" {
                                Err(RuntimeError::Program(ProgramError::Custom(901)))
                            } else {
                                Ok(rent.clone())
                            }
                        },
                        || {
                            epoch_reads += 1;
                            if mode == "epoch_error" {
                                Err(RuntimeError::Program(ProgramError::Custom(902)))
                            } else {
                                Ok(42)
                            }
                        },
                    ),
                    (
                        |instruction, infos, seeds| {
                            let call = system_calls;
                            system_calls += 1;
                            if mode == alloc::format!("system_error_{call}") {
                                return Err(ProgramError::Custom(903));
                            }
                            if mode == alloc::format!("system_noop_{call}") {
                                return Ok(());
                            }
                            let slot = call / 2;
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                                *infos[0].key
                            );
                            if call % 2 == 0 {
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::allocate(
                                        &keys[target_roles[slot]],
                                        lengths[slot] as u64
                                    )
                                );
                                infos[0].data = targets[slot].data.clone();
                            } else {
                                let owner = if slot == 1 { &program } else { &ids.engine };
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::assign(
                                        &keys[target_roles[slot]],
                                        owner
                                    )
                                );
                                infos[0].owner = owner;
                            }
                            if mode == alloc::format!("system_resize_{call}") {
                                eligibility::replace_sovereign_layout(&sovereign);
                            }
                            Ok(())
                        },
                        |instruction, infos| {
                            let call = token_calls;
                            token_calls += 1;
                            if mode == alloc::format!("token_error_{call}") {
                                return Err(ProgramError::Custom(904));
                            }
                            if mode == alloc::format!("token_noop_{call}") {
                                return Ok(());
                            }
                            simulate_creation_token_instruction(instruction, infos, &rent)?;
                            if mode == alloc::format!("token_dirty_{call}") {
                                infos[0].try_borrow_mut_data()?[0] ^= 1;
                            }
                            if mode == alloc::format!("token_resize_{call}") {
                                eligibility::replace_sovereign_layout(&sovereign);
                            }
                            Ok(())
                        },
                    ),
                    |_| publications += 1,
                );
                drop(held_data);
                drop(held_lamports);
                if matches!(mode, "success" | "rounding_exact_minimum" | "post_resize") {
                    let receipt = result.unwrap();
                    assert_eq!(
                        receipt
                            .installed
                            .inventory
                            .initialized
                            .allocated
                            .prepared()
                            .sovereign_data_len(),
                        sovereign_data_len
                    );
                    assert_eq!(snapshot(&accounts[..1]), before[..1]);
                    assert_eq!(
                        (system_calls, token_calls, publications),
                        (
                            8,
                            if program == LEGACY_TOKEN_PROGRAM {
                                2
                            } else {
                                3
                            },
                            1
                        )
                    );
                    assert_eq!(epoch_reads, usize::from(withheld.is_some()));
                    assert_eq!(receipt.returned().transfer_fee, quote);
                    assert_eq!(
                        receipt.returned().policy.initial_inventory,
                        if mode == "rounding_exact_minimum" {
                            98_999_802
                        } else if withheld.is_some() {
                            990_000_000
                        } else {
                            1_000_000_000
                        }
                    );
                    assert_eq!(receipt.encoded_return().len(), 342);
                    receipt
                        .installed()
                        .verify_current_accounts(&ids.engine, ids, &accounts)
                        .unwrap();
                    if mode == "rounding_exact_minimum" {
                        use spl_token_2022::extension::{
                            BaseStateWithExtensions, StateWithExtensions,
                        };
                        let source_bytes = accounts[4].try_borrow_data().unwrap();
                        let source = StateWithExtensions::<Account>::unpack(&source_bytes).unwrap();
                        let vault_bytes = accounts[5].try_borrow_data().unwrap();
                        let vault = StateWithExtensions::<Account>::unpack(&vault_bytes).unwrap();
                        assert_eq!(source.base.amount, 900_000_199);
                        assert_eq!(vault.base.amount, 98_999_802);
                        assert_eq!(
                            u64::from(
                                source
                                    .get_extension::<TransferFeeAmount>()
                                    .unwrap()
                                    .withheld_amount
                            ),
                            777
                        );
                        assert_eq!(
                            u64::from(
                                vault
                                    .get_extension::<TransferFeeAmount>()
                                    .unwrap()
                                    .withheld_amount
                            ),
                            999_999
                        );
                    }
                    output = Some(eligibility::EntryOutput {
                        returned: receipt.encoded_return().to_vec(),
                        accounts: snapshot(&accounts[1..]),
                    });
                    if mode == "post_resize" {
                        eligibility::replace_sovereign_layout(&sovereign);
                        assert_eq!(
                            receipt.installed.publish_return_with(
                                &ids.engine,
                                ids,
                                &accounts,
                                |_| publications += 1,
                            ),
                            Err(RuntimeError::TokenSettlementMismatch)
                        );
                        assert_eq!(publications, 1);
                    }
                } else {
                    assert!(result.is_err(), "{mode}");
                    assert_eq!(publications, 0, "{mode}");
                    if mode.starts_with("system_") {
                        assert_eq!(system_calls, role + 1);
                        assert_eq!(token_calls, 0);
                    } else if mode.starts_with("token_") {
                        assert_eq!(system_calls, 8);
                        assert_eq!(token_calls, role + 1);
                    } else {
                        assert_eq!((system_calls, token_calls), (0, 0), "{mode}");
                        if mode == "rent_resize" {
                            assert_eq!(snapshot(&accounts[1..]), before[1..]);
                        } else {
                            assert_eq!(snapshot(&accounts), before);
                        }
                    }
                    if matches!(mode, "unsupported_layout" | "rent_resize") {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Program(ProgramError::InvalidAccountData))
                        );
                    }
                    if mode == "unsupported_layout" {
                        assert_eq!(epoch_reads, 0);
                    }
                    if mode.starts_with("quote_") {
                        assert_eq!(result, Err(RuntimeError::TransferFeeQuoteStale));
                    }
                    if mode == "rounding_above_minimum" {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Coordinator(
                                sovereign_protocol_abi::errors::CoordinatorError::InitialInventoryBelowMinimum
                            ))
                        );
                    }
                    if mode.starts_with("hold_") {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                        );
                    }
                }
            },
        );
        output
    }

    fn simulate_initial_inventory_transfer(
        infos: &[AccountInfo<'_>],
        gross: u64,
        fee: u64,
    ) -> Result<(), ProgramError> {
        let mut source_bytes = infos[0].try_borrow_mut_data()?;
        let mut source = Account::unpack(&source_bytes[..Account::LEN])?;
        source.amount = source
            .amount
            .checked_sub(gross)
            .ok_or(ProgramError::InsufficientFunds)?;
        if source.delegate == Some(source.owner).into() {
            source.delegated_amount = source
                .delegated_amount
                .checked_sub(gross)
                .ok_or(ProgramError::InsufficientFunds)?;
            if source.delegated_amount == 0 {
                source.delegate = None.into();
            }
        }
        if source.is_native.is_some() {
            **infos[0].try_borrow_mut_lamports()? -= gross;
            **infos[2].try_borrow_mut_lamports()? += gross;
        }
        Account::pack(source, &mut source_bytes[..Account::LEN])?;
        if *infos[4].key == TOKEN_2022_PROGRAM && source.delegate.is_none() {
            let state = spl_token_2022::extension::PodStateWithExtensionsMut::<
                spl_token_2022::pod::PodAccount,
            >::unpack(&mut source_bytes)?;
            state.base.delegate = spl_token_2022::pod::PodCOption::none();
        }
        let mut destination_bytes = infos[2].try_borrow_mut_data()?;
        let mut destination = Account::unpack(&destination_bytes[..Account::LEN])?;
        destination.amount = destination
            .amount
            .checked_add(gross - fee)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        Account::pack(destination, &mut destination_bytes[..Account::LEN])?;
        if fee != 0 {
            let mut state = StateWithExtensionsMut::<Account>::unpack(&mut destination_bytes)?;
            state
                .get_extension_mut::<TransferFeeAmount>()?
                .withheld_amount = fee.into();
        }
        Ok(())
    }

    fn simulate_token_initialization(
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        rent: &Rent,
    ) -> Result<(), ProgramError> {
        use spl_token_2022::{instruction::TokenInstruction, processor::Processor};
        assert_eq!(infos.last().unwrap().key, &instruction.program_id);
        match TokenInstruction::unpack(&instruction.data)? {
            TokenInstruction::InitializeImmutableOwner => {
                assert_eq!(infos.len(), 2);
                assert_eq!(
                    instruction,
                    &spl_token_2022::instruction::initialize_immutable_owner(
                        &instruction.program_id,
                        infos[0].key
                    )?
                );
                Processor::process(&instruction.program_id, &infos[..1], &instruction.data)
            }
            TokenInstruction::InitializeAccount3 { owner } => {
                assert_eq!(infos.len(), 3);
                assert_eq!(
                    instruction,
                    &spl_token_2022::instruction::initialize_account3(
                        &instruction.program_id,
                        infos[0].key,
                        infos[1].key,
                        &owner
                    )?
                );
                if instruction.program_id == LEGACY_TOKEN_PROGRAM {
                    let mut bytes = infos[0].try_borrow_mut_data()?;
                    let mut base = Account::unpack_unchecked(&bytes)?;
                    assert_eq!(base.state, AccountState::Uninitialized);
                    base.mint = *infos[1].key;
                    base.owner = owner;
                    base.state = AccountState::Initialized;
                    if *infos[1].key
                        == solana_pubkey::pubkey!("So11111111111111111111111111111111111111112")
                    {
                        let reserve = rent.minimum_balance(bytes.len());
                        base.is_native = Some(reserve).into();
                        base.amount = infos[0]
                            .try_lamports()?
                            .checked_sub(reserve)
                            .ok_or(ProgramError::InsufficientFunds)?;
                    }
                    return Account::pack(base, &mut bytes);
                }
                let address = *infos[0].key;
                let mint = *infos[1].key;
                let program = instruction.program_id;
                let mut balance = infos[0].lamports();
                let mut mint_balance = infos[1].lamports();
                let mut rent_balance = 1;
                let mut bytes = infos[0].try_borrow_data()?.to_vec();
                let mut mint_bytes = infos[1].try_borrow_data()?.to_vec();
                let mut rent_bytes = bincode::serialize(rent).unwrap();
                let target = AccountInfo::new(
                    &address,
                    false,
                    true,
                    &mut balance,
                    &mut bytes,
                    &program,
                    false,
                    0,
                );
                let mint_info = AccountInfo::new(
                    &mint,
                    false,
                    false,
                    &mut mint_balance,
                    &mut mint_bytes,
                    &program,
                    false,
                    0,
                );
                let rent_info = AccountInfo::new(
                    &solana_sdk_ids::sysvar::rent::ID,
                    false,
                    false,
                    &mut rent_balance,
                    &mut rent_bytes,
                    &solana_sdk_ids::sysvar::ID,
                    false,
                    0,
                );
                Processor::process_initialize_account2(
                    &[target.clone(), mint_info, rent_info],
                    &owner,
                )?;
                infos[0]
                    .try_borrow_mut_data()?
                    .copy_from_slice(&target.try_borrow_data()?);
                Ok(())
            }
            _ => panic!("unexpected initialization instruction"),
        }
    }

    #[test]
    fn engine_initialization_allocation_checks_preflight_rent_and_borrows_before_cpi() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            let targets = [1, 5, 6, 7];
            let lengths = [392, 170, 123, 3184];
            let before = snapshot(accounts);
            for (slot, target) in targets.iter().enumerate() {
                **accounts[*target].try_borrow_mut_lamports().unwrap() =
                    Rent::default().minimum_balance(lengths[slot]);
            }
            for target in targets {
                **accounts[target].try_borrow_mut_lamports().unwrap() -= 1;
                assert_eq!(
                    allocate_engine_creation_with(
                        &ids.engine,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |_, _, _| panic!("all rent minima must be checked before allocation")
                    ),
                    Err(RuntimeError::Program(ProgramError::InsufficientFunds))
                );
                **accounts[target].try_borrow_mut_lamports().unwrap() += 1;
            }
            accounts[0].is_signer = false;
            assert!(allocate_engine_creation_with(
                &ids.engine,
                ids,
                accounts,
                data,
                || panic!("preflight precedes Rent"),
                |_, _, _| panic!("invalid preflight must not invoke")
            )
            .is_err());
            accounts[0].is_signer = true;
            assert_eq!(
                allocate_engine_creation_checked(&ids.engine, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            assert_eq!(
                allocate_engine_creation_with(
                    &ids.engine,
                    ids,
                    accounts,
                    data,
                    || Err(RuntimeError::Program(ProgramError::Custom(5432))),
                    |_, _, _| panic!("Rent failure must not invoke")
                ),
                Err(RuntimeError::Program(ProgramError::Custom(5432)))
            );
            for index in 0..10 {
                let borrowed = accounts[index].clone();
                let held = borrowed.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    allocate_engine_creation_with(
                        &ids.engine,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |_, _, _| panic!("balance borrow failure must not invoke")
                    ),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
            }
            for index in 0..8 {
                let borrowed = accounts[index].clone();
                let held = borrowed.try_borrow_mut_data().unwrap();
                assert_eq!(
                    allocate_engine_creation_with(
                        &ids.engine,
                        ids,
                        accounts,
                        data,
                        || Ok(Rent::default()),
                        |_, _, _| panic!("data borrow failure must not invoke")
                    ),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
            }
            **accounts[7].try_borrow_mut_lamports().unwrap() = 0;
            assert_eq!(
                allocate_engine_creation_with(
                    &ids.engine,
                    ids,
                    accounts,
                    data,
                    || Ok(Rent::free()),
                    |_, _, _| panic!("free rent still requires one lamport")
                ),
                Err(RuntimeError::Program(ProgramError::InsufficientFunds))
            );
            for target in targets {
                **accounts[target].try_borrow_mut_lamports().unwrap() = before[target].0;
            }
        });
    }

    #[test]
    fn engine_initialization_accepts_coordinator_builder_without_writes() {
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(10)),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let prepared =
                    prepare_engine_initialization(&ids.engine, ids, accounts, data).unwrap();
                assert_eq!(prepared.instruction().encode().unwrap(), data);
                assert_eq!(prepared.creator(), accounts[2].key);
                assert_eq!(prepared.token_program(), &program);
                assert_eq!(prepared.source().address, *accounts[4].key);
                assert_eq!(prepared.source().balances.spendable_tokens, 1_000_000_000);
                assert_eq!(
                    prepared.source().balances.withheld_tokens,
                    withheld.unwrap_or(0)
                );
                assert_eq!(
                    prepared.mint().transfer_fee_config.is_some(),
                    withheld.is_some()
                );
                let addresses = prepared.addresses();
                for (index, pda) in [
                    (0, addresses.sovereign),
                    (1, addresses.engine_pool),
                    (5, addresses.token_vault),
                    (6, addresses.gor_vault),
                    (7, addresses.page_zero),
                ] {
                    assert_eq!(pda.address, accounts[index].key.to_bytes());
                }
            });
        }
    }

    #[test]
    fn engine_initialization_rejects_authority_identity_and_privilege_substitution() {
        const OTHER: Pubkey = Pubkey::new_from_array([90; 32]);
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            for index in 0..10 {
                let original = accounts[index].clone();
                accounts[index].is_signer = !original.is_signer;
                assert!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data).is_err(),
                    "signer {index}"
                );
                accounts[index] = original.clone();
                accounts[index].is_writable = !original.is_writable;
                assert!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data).is_err(),
                    "writable {index}"
                );
                accounts[index] = original.clone();
                accounts[index].executable = !original.executable;
                assert!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data).is_err(),
                    "executable {index}"
                );
                accounts[index] = original.clone();
                accounts[index].key = &OTHER;
                let result = prepare_engine_initialization(&ids.engine, ids, accounts, data);
                if index == 4 {
                    assert!(result.is_ok());
                } else {
                    assert!(result.is_err(), "key {index}");
                }
                accounts[index] = original;
            }
            let authority = accounts[0].clone();
            accounts[0].owner = &solana_system_interface::program::ID;
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, accounts, data),
                Err(RuntimeError::Abi(AbiError::OwnerMismatch))
            );
            accounts[0] = authority.clone();
            accounts[0].data = accounts[3].data.clone();
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, accounts, data),
                Err(RuntimeError::Program(ProgramError::InvalidAccountData))
            );
            accounts[0] = authority;
            let source = accounts[4].clone();
            accounts[4] = accounts[2].clone();
            assert!(prepare_engine_initialization(&ids.engine, ids, accounts, data).is_err());
            accounts[4] = source;
        });
    }

    #[test]
    fn engine_initialization_rejects_bad_dispatch_wire_and_creation_terms() {
        with_accounts(LEGACY_TOKEN_PROGRAM, None, |accounts, ids, data| {
            assert_eq!(
                prepare_engine_initialization(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::WrongProgram)
            );
            for invalid in [
                ProgramIds {
                    coordinator: ids.coordinator,
                    engine: ids.coordinator,
                },
                ProgramIds {
                    coordinator: Pubkey::default(),
                    engine: ids.engine,
                },
                ProgramIds {
                    coordinator: ids.coordinator,
                    engine: Pubkey::default(),
                },
            ] {
                assert_eq!(
                    prepare_engine_initialization(&invalid.engine, &invalid, accounts, data),
                    Err(RuntimeError::WrongProgram)
                );
            }
            for length in 0..data.len() {
                assert!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, &data[..length])
                        .is_err()
                );
            }
            let mut extra_data = data.to_vec();
            extra_data.push(0);
            assert!(
                prepare_engine_initialization(&ids.engine, ids, accounts, &extra_data).is_err()
            );
            for length in 0..10 {
                assert_eq!(
                    prepare_engine_initialization(&ids.engine, ids, &accounts[..length], data),
                    Err(RuntimeError::Metas(MetaError::AccountCount))
                );
            }
            let mut extra_accounts = accounts.to_vec();
            extra_accounts.push(accounts[0].clone());
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, &extra_accounts, data),
                Err(RuntimeError::Metas(MetaError::AccountCount))
            );
            let other_operation = EngineInstruction::ClaimCreatorFees {}.encode().unwrap();
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, accounts, &other_operation),
                Err(RuntimeError::OperationMismatch)
            );
            for case in 0..6 {
                let mut instruction = EngineInstruction::decode(data).unwrap();
                if let EngineInstruction::InitializePool {
                    sovereign_id,
                    base_price,
                    requested_inventory,
                    min_initial_inventory_received,
                    creator_swap_fee_bps,
                } = &mut instruction
                {
                    match case {
                        0 => *base_price = 0,
                        1 => *requested_inventory = 0,
                        2 => *min_initial_inventory_received = 0,
                        3 => *min_initial_inventory_received = *requested_inventory + 1,
                        4 => *creator_swap_fee_bps = 20,
                        5 => *sovereign_id += 1,
                        _ => unreachable!(),
                    }
                }
                let result = prepare_engine_initialization(
                    &ids.engine,
                    ids,
                    accounts,
                    &instruction.encode().unwrap(),
                );
                assert!(result.is_err(), "case {case}");
                if case < 5 {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::InvalidArgument))
                    );
                }
            }
        });
    }

    #[test]
    fn engine_initialization_preserves_donations_and_rejects_occupied_or_borrowed_accounts() {
        with_accounts(TOKEN_2022_PROGRAM, None, |accounts, ids, data| {
            for index in [1, 5, 6, 7] {
                let original = accounts[index].clone();
                let balance = accounts[index].lamports();
                for donated in [0, 333, u64::MAX] {
                    **accounts[index].try_borrow_mut_lamports().unwrap() = donated;
                    assert!(
                        prepare_engine_initialization(&ids.engine, ids, accounts, data).is_ok()
                    );
                    assert_eq!(accounts[index].lamports(), donated);
                }
                **accounts[index].try_borrow_mut_lamports().unwrap() = balance;
                accounts[index].owner = &TOKEN_2022_PROGRAM;
                assert_eq!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data),
                    Err(RuntimeError::Program(
                        ProgramError::AccountAlreadyInitialized
                    ))
                );
                accounts[index] = original.clone();
                accounts[index].data = accounts[3].data.clone();
                assert_eq!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data),
                    Err(RuntimeError::Program(
                        ProgramError::AccountAlreadyInitialized
                    ))
                );
                accounts[index] = original;
            }
            for index in 0..8 {
                let borrowed = accounts[index].clone();
                let held = borrowed.try_borrow_mut_data().unwrap();
                assert_eq!(
                    prepare_engine_initialization(&ids.engine, ids, accounts, data),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
            }
            let creator = accounts[2].clone();
            accounts[2].owner = &TOKEN_2022_PROGRAM;
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, accounts, data),
                Err(RuntimeError::AccountRelationship)
            );
            accounts[2] = creator.clone();
            accounts[2].data = accounts[3].data.clone();
            assert_eq!(
                prepare_engine_initialization(&ids.engine, ids, accounts, data),
                Err(RuntimeError::AccountRelationship)
            );
            accounts[2] = creator;
        });
    }

    #[test]
    fn engine_initialization_checks_live_mint_and_source_not_withheld_funds() {
        use solana_program_option::COption;
        use solana_program_pack::Pack;
        use spl_token_2022::state::{Account, AccountState, Mint};
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(u64::MAX)),
        ] {
            with_accounts(program, withheld, |accounts, ids, data| {
                let source_bytes = accounts[4].try_borrow_data().unwrap().to_vec();
                for case in 0..6 {
                    let mut source = Account::unpack(&source_bytes[..Account::LEN]).unwrap();
                    match case {
                        0 => source.amount -= 1,
                        1 => source.mint = Pubkey::new_from_array([91; 32]),
                        2 => {
                            source.owner = Pubkey::new_from_array([92; 32]);
                            source.delegate = COption::Some(*accounts[2].key);
                            source.delegated_amount = u64::MAX;
                        }
                        3 => source.state = AccountState::Frozen,
                        4 => source.state = AccountState::Uninitialized,
                        5 => {
                            source.delegate = COption::Some(Pubkey::new_from_array([93; 32]));
                            source.close_authority =
                                COption::Some(Pubkey::new_from_array([94; 32]));
                            source.delegated_amount = u64::MAX;
                        }
                        _ => unreachable!(),
                    }
                    Account::pack(
                        source,
                        &mut accounts[4].try_borrow_mut_data().unwrap()[..Account::LEN],
                    )
                    .unwrap();
                    let result = prepare_engine_initialization(&ids.engine, ids, accounts, data);
                    if case == 5 {
                        assert!(result.is_ok());
                    } else {
                        assert!(result.is_err(), "case {case}");
                    }
                    if case == 0 {
                        assert_eq!(result, Err(RuntimeError::InsufficientTokenBalance));
                    }
                    accounts[4]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&source_bytes);
                }
                let mint_bytes = accounts[3].try_borrow_data().unwrap().to_vec();
                for case in 0..3 {
                    let mut mint = Mint::unpack(&mint_bytes[..Mint::LEN]).unwrap();
                    match case {
                        0 => mint.freeze_authority = COption::Some(*accounts[2].key),
                        1 => mint.decimals = 20,
                        2 => mint.is_initialized = false,
                        _ => unreachable!(),
                    }
                    Mint::pack(
                        mint,
                        &mut accounts[3].try_borrow_mut_data().unwrap()[..Mint::LEN],
                    )
                    .unwrap();
                    assert!(
                        prepare_engine_initialization(&ids.engine, ids, accounts, data).is_err()
                    );
                    accounts[3]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&mint_bytes);
                }
            });
        }
    }
}
