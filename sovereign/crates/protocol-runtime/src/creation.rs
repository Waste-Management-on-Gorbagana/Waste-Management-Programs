use alloc::boxed::Box;
use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    account_metas::MetaError,
    accounts::{Bin, BinArray, EnginePool, EnginePoolV2, EngineState, GorVault, VaultState},
    errors::CoordinatorError,
    fee_policy::InventoryFeePolicyV1,
    instructions::{CoordinatorInstruction, EngineInstruction},
    pda::{CanonicalPda, CoordinatorPda, EnginePda},
    AccountLayout,
};

use crate::{
    creation_approval::{
        load_creation_token, CreationApprovalAccounts, CreationTerms, CreationToken,
        CreationTokenAccounts, CreationTokenView,
    },
    dispatch::ProgramIds,
    token_vault::{load_wallet_token_snapshot, ExpectedWalletTokenAccount, WalletTokenAccountKind},
    transfer_fee::TokenAccountSnapshot,
    RuntimeError,
};

#[cfg(feature = "creation-eligibility")]
pub mod eligibility;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreationAddresses {
    pub sovereign: CanonicalPda,
    pub name: CanonicalPda,
    pub engine_pool: CanonicalPda,
    pub page_zero: CanonicalPda,
    pub gor_vault: CanonicalPda,
    pub token_vault: CanonicalPda,
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Creation preflight does not reserve accounts, transfer inventory or initialize the Engine"]
pub struct PreparedSovereignCreation<T = CreationToken> {
    token: Box<T>,
    terms: CreationTerms,
    addresses: CreationAddresses,
    source: TokenAccountSnapshot,
    creator: Pubkey,
    coordinator_program: Pubkey,
    engine_program: Pubkey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "Initial Engine state is a plan, not proof of inventory receipt or an account commit"]
pub struct InitialEngineState {
    pool: EnginePool,
    gor_vault: GorVault,
    page_zero: alloc::sync::Arc<BinArray>,
    economics: sovereign_engine_math::InitialEconomics,
    nominal_capacity: u128,
}

impl InitialEngineState {
    pub fn pool(&self) -> &EnginePool {
        &self.pool
    }
    pub fn gor_vault(&self) -> &GorVault {
        &self.gor_vault
    }
    pub fn page_zero(&self) -> &BinArray {
        &self.page_zero
    }
    pub fn economics(&self) -> &sovereign_engine_math::InitialEconomics {
        &self.economics
    }
    pub fn nominal_capacity(&self) -> u128 {
        self.nominal_capacity
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "Draft V2 initial state is a read-only plan, not verified inventory receipt, allocation, migration or a commit"]
pub struct InitialFeePolicyEngineState {
    pool: EnginePoolV2,
    gor_vault: GorVault,
    page_zero: alloc::sync::Arc<BinArray>,
    economics: sovereign_engine_math::InitialEconomics,
    nominal_capacity: u128,
}

impl InitialFeePolicyEngineState {
    pub fn pool(&self) -> &EnginePoolV2 {
        &self.pool
    }
    pub fn gor_vault(&self) -> &GorVault {
        &self.gor_vault
    }
    pub fn page_zero(&self) -> &BinArray {
        &self.page_zero
    }
    pub(crate) fn shared_page_zero(&self) -> alloc::sync::Arc<BinArray> {
        alloc::sync::Arc::clone(&self.page_zero)
    }
    pub fn economics(&self) -> &sovereign_engine_math::InitialEconomics {
        &self.economics
    }
    pub fn nominal_capacity(&self) -> u128 {
        self.nominal_capacity
    }
}

impl InitialEngineState {
    pub(crate) fn into_fee_policy(self) -> Result<InitialFeePolicyEngineState, RuntimeError> {
        let previous = self.pool;
        let pool = EnginePoolV2 {
            account_version: EnginePoolV2::VERSION,
            bump: previous.bump,
            gor_vault_bump: previous.gor_vault_bump,
            pool_state: previous.pool_state,
            token_decimals: previous.token_decimals,
            open_vault_count: previous.open_vault_count,
            sovereign: previous.sovereign,
            coordinator_program: previous.coordinator_program,
            creator: previous.creator,
            token_mint: previous.token_mint,
            token_program: previous.token_program,
            gor_vault: previous.gor_vault,
            token_vault: previous.token_vault,
            rent_refund_recipient: previous.rent_refund_recipient,
            initial_spendable_inventory: previous.initial_spendable_inventory,
            spendable_token_reserve: previous.spendable_token_reserve,
            virtual_gor_offset: previous.virtual_gor_offset,
            principal_gor_reserve: previous.principal_gor_reserve,
            outstanding_settled_tokens: previous.outstanding_settled_tokens,
            unclaimed_creator_fees: previous.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: previous.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: previous.cumulative_creator_fees_claimed,
            base_price: previous.base_price,
            bin_zero_capacity: previous.bin_zero_capacity,
            cumulative_gross_buy_token_debits: previous.cumulative_gross_buy_token_debits,
            cumulative_net_sell_token_credits: previous.cumulative_net_sell_token_credits,
            core_bins: previous.core_bins,
            extension_bins: previous.extension_bins,
            total_bins: previous.total_bins,
            active_bin: previous.active_bin,
            highest_allocated_page: previous.highest_allocated_page,
            open_bin_array_count: previous.open_bin_array_count,
            fee_policy: InventoryFeePolicyV1::creation_default(
                previous.initial_spendable_inventory,
            )
            .map_err(RuntimeError::Abi)?,
        };
        Ok(InitialFeePolicyEngineState {
            pool,
            gor_vault: self.gor_vault,
            page_zero: self.page_zero,
            economics: self.economics,
            nominal_capacity: self.nominal_capacity,
        })
    }
}

impl<T: CreationTokenView> PreparedSovereignCreation<T> {
    #[inline(never)]
    pub fn plan_initial_fee_policy_engine_state(
        &self,
        received_inventory: u64,
    ) -> Result<InitialFeePolicyEngineState, RuntimeError> {
        self.plan_initial_engine_state(received_inventory)?
            .into_fee_policy()
    }

    pub fn token(&self) -> &T {
        &self.token
    }
    pub fn terms(&self) -> &CreationTerms {
        &self.terms
    }
    pub fn addresses(&self) -> &CreationAddresses {
        &self.addresses
    }
    pub fn source(&self) -> &TokenAccountSnapshot {
        &self.source
    }
    pub fn creator(&self) -> &Pubkey {
        &self.creator
    }

    pub fn initialize_pool_instruction(
        &self,
    ) -> Result<solana_instruction::Instruction, RuntimeError> {
        let instruction = EngineInstruction::InitializePool {
            sovereign_id: self.terms.sovereign_id(),
            base_price: self.terms.base_price(),
            requested_inventory: self.terms.requested_inventory(),
            min_initial_inventory_received: self.terms.min_initial_inventory_received(),
            creator_swap_fee_bps: 10,
        };
        Ok(self.initialize_pool_instruction_with_data(
            instruction.encode().map_err(RuntimeError::Abi)?,
        ))
    }

    pub(crate) fn initialize_pool_instruction_with_data(
        &self,
        data: alloc::vec::Vec<u8>,
    ) -> solana_instruction::Instruction {
        use solana_instruction::AccountMeta;
        solana_instruction::Instruction {
            program_id: self.engine_program,
            accounts: alloc::vec![
                AccountMeta::new_readonly(
                    Pubkey::new_from_array(self.addresses.sovereign.address),
                    true
                ),
                AccountMeta::new(
                    Pubkey::new_from_array(self.addresses.engine_pool.address),
                    false
                ),
                AccountMeta::new(self.creator, true),
                AccountMeta::new_readonly(
                    Pubkey::new_from_array(*self.token.mint_address()),
                    false
                ),
                AccountMeta::new(self.source.address, false),
                AccountMeta::new(
                    Pubkey::new_from_array(self.addresses.token_vault.address),
                    false
                ),
                AccountMeta::new(
                    Pubkey::new_from_array(self.addresses.gor_vault.address),
                    false
                ),
                AccountMeta::new(
                    Pubkey::new_from_array(self.addresses.page_zero.address),
                    false
                ),
                AccountMeta::new_readonly(
                    Pubkey::new_from_array(*self.token.token_program()),
                    false
                ),
                AccountMeta::new_readonly(solana_system_interface::program::ID, false),
            ],
            data,
        }
    }

    pub fn plan_initial_engine_state(
        &self,
        received_inventory: u64,
    ) -> Result<InitialEngineState, RuntimeError> {
        InitialEngineStateInputs {
            addresses: crate::engine_initialization::EngineInitializationAddresses {
                sovereign: self.addresses.sovereign,
                engine_pool: self.addresses.engine_pool,
                token_vault: self.addresses.token_vault,
                gor_vault: self.addresses.gor_vault,
                page_zero: self.addresses.page_zero,
            },
            creator: self.creator,
            coordinator_program: self.coordinator_program,
            token_mint: *self.token.mint_address(),
            token_program: *self.token.token_program(),
            token_decimals: self.token.mint().base.decimals,
            base_price: self.terms.base_price(),
            requested_inventory: self.terms.requested_inventory(),
            minimum_inventory: self.terms.min_initial_inventory_received(),
        }
        .plan(received_inventory)
    }
}

pub(crate) struct InitialEngineStateInputs {
    pub addresses: crate::engine_initialization::EngineInitializationAddresses,
    pub creator: Pubkey,
    pub coordinator_program: Pubkey,
    pub token_mint: [u8; 32],
    pub token_program: [u8; 32],
    pub token_decimals: u8,
    pub base_price: u64,
    pub requested_inventory: u64,
    pub minimum_inventory: u64,
}

impl InitialEngineStateInputs {
    pub(crate) fn validate(&self, received_inventory: u64) -> Result<(), RuntimeError> {
        self.plan_bins(received_inventory, |_, _| {}).map(|_| ())
    }

    fn plan_bins(
        &self,
        received_inventory: u64,
        mut set_capacity: impl FnMut(u16, u64),
    ) -> Result<(sovereign_engine_math::InitialEconomics, u128), RuntimeError> {
        use sovereign_engine_math::{
            bin_capacity, initialize_economics, total_bin_capacity, MathError,
        };
        if received_inventory == 0 || received_inventory > self.requested_inventory {
            return Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidInventory,
            ));
        }
        if received_inventory < self.minimum_inventory {
            return Err(RuntimeError::Coordinator(
                CoordinatorError::InitialInventoryBelowMinimum,
            ));
        }
        let economics =
            initialize_economics(self.base_price, received_inventory, self.token_decimals)
                .map_err(RuntimeError::Math)?;
        let nominal_capacity =
            total_bin_capacity(economics.bin_zero_capacity).map_err(RuntimeError::Math)?;
        for index in 0..128 {
            let capacity =
                bin_capacity(economics.bin_zero_capacity, index).map_err(RuntimeError::Math)?;
            set_capacity(index, capacity);
        }
        if nominal_capacity == 0 {
            return Err(RuntimeError::Math(MathError::ZeroCapacity));
        }
        Ok((economics, nominal_capacity))
    }

    pub(crate) fn plan(&self, received_inventory: u64) -> Result<InitialEngineState, RuntimeError> {
        use sovereign_engine_math::{CORE_BINS, EXTENSION_BINS, TOTAL_BINS};
        let mut bins = [Bin {
            original_capacity: 0,
            tokens_remaining: 0,
            gor_locked: 0,
        }; 128];
        let economics = self.plan_bins(received_inventory, |index, capacity| {
            bins[usize::from(index)] = Bin {
                original_capacity: capacity,
                tokens_remaining: capacity,
                gor_locked: 0,
            };
        });
        #[cfg(test)]
        assert_eq!(
            self.validate(received_inventory).as_ref().err(),
            economics.as_ref().err()
        );
        let (economics, nominal_capacity) = economics?;
        let creator = self.creator.to_bytes();
        let pool = EnginePool {
            account_version: 1,
            bump: self.addresses.engine_pool.bump,
            gor_vault_bump: self.addresses.gor_vault.bump,
            pool_state: EngineState::Trading,
            token_decimals: self.token_decimals,
            open_vault_count: 2,
            sovereign: self.addresses.sovereign.address,
            coordinator_program: self.coordinator_program.to_bytes(),
            creator,
            token_mint: self.token_mint,
            token_program: self.token_program,
            gor_vault: self.addresses.gor_vault.address,
            token_vault: self.addresses.token_vault.address,
            rent_refund_recipient: creator,
            initial_spendable_inventory: received_inventory,
            spendable_token_reserve: received_inventory,
            virtual_gor_offset: economics.virtual_gor_offset,
            principal_gor_reserve: 0,
            outstanding_settled_tokens: 0,
            unclaimed_creator_fees: 0,
            cumulative_creator_fees_accrued: 0,
            cumulative_creator_fees_claimed: 0,
            base_price: self.base_price,
            bin_zero_capacity: economics.bin_zero_capacity,
            cumulative_gross_buy_token_debits: 0,
            cumulative_net_sell_token_credits: 0,
            core_bins: u32::from(CORE_BINS),
            extension_bins: u32::from(EXTENSION_BINS),
            total_bins: u32::from(TOTAL_BINS),
            active_bin: 0,
            highest_allocated_page: 0,
            open_bin_array_count: 1,
            creator_swap_fee_bps: 10,
        };
        let gor_vault = GorVault {
            account_version: 1,
            bump: self.addresses.gor_vault.bump,
            vault_state: VaultState::Active,
            sovereign: self.addresses.sovereign.address,
            engine_pool: self.addresses.engine_pool.address,
            rent_refund_recipient: creator,
            accounted_principal_gor: 0,
            accounted_creator_fees: 0,
        };
        let page_zero = alloc::sync::Arc::new(BinArray {
            sovereign: self.addresses.sovereign.address,
            engine_pool: self.addresses.engine_pool.address,
            rent_refund_recipient: creator,
            page_index: 0,
            initialized_bins: 128,
            account_version: 1,
            bump: self.addresses.page_zero.bump,
            bins,
        });
        Ok(InitialEngineState {
            pool,
            gor_vault,
            page_zero,
            economics,
            nominal_capacity,
        })
    }
}

pub fn prepare_sovereign_creation(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedSovereignCreation, RuntimeError> {
    if executing_program != &ids.coordinator
        || ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.engine == ids.coordinator
    {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    let CoordinatorInstruction::CreateSovereign { ref args } = instruction else {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidInstructionData,
        ));
    };
    if accounts.len() != 19 {
        return Err(RuntimeError::Metas(MetaError::AccountCount));
    }
    let token = Box::new(load_creation_token(
        &ids.coordinator,
        CreationTokenAccounts {
            protocol_state: &accounts[1],
            mint: &accounts[12],
            token_program: &accounts[14],
            approval: CreationApprovalAccounts {
                approved_token: &accounts[3],
                vetted_launcher: &accounts[4],
                launcher_verifier: &accounts[5],
            },
        },
    )?);
    let terms = token.prepare_creation_terms(args)?;
    let coordinator = ids.coordinator.to_bytes();
    let engine = ids.engine.to_bytes();
    let creator = accounts[0].key.to_bytes();
    let CreationAddresses {
        sovereign,
        name,
        engine_pool,
        page_zero,
        gor_vault,
        token_vault,
    } = derive_creation_addresses(ids, &creator, &terms)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let expected = [
        creator,
        accounts[1].key.to_bytes(),
        token.protocol().treasury,
        accounts[3].key.to_bytes(),
        token.approval().vetted_launcher,
        token.approval().launcher_verifier,
        sovereign.address,
        name.address,
        engine_pool.address,
        page_zero.address,
        gor_vault.address,
        token_vault.address,
        token.approval().mint,
        accounts[13].key.to_bytes(),
        token.approval().token_program,
        engine,
        solana_system_interface::program::ID.to_bytes(),
        event.address,
        coordinator,
    ];
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &expected)?;
    validate_creation_creator(&accounts[0])?;
    for (index, account) in accounts.iter().enumerate().take(12).skip(6) {
        validate_creation_target(account, index == 7)?;
    }
    let source = prepare_creation_source(
        &accounts[13],
        &accounts[12],
        accounts[0].key,
        accounts[14].key,
        terms.requested_inventory(),
    )?;
    Ok(PreparedSovereignCreation {
        token,
        terms,
        addresses: CreationAddresses {
            sovereign,
            name,
            engine_pool,
            page_zero,
            gor_vault,
            token_vault,
        },
        source,
        creator: *accounts[0].key,
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
    })
}

fn derive_creation_addresses(
    ids: &ProgramIds,
    creator: &[u8; 32],
    terms: &CreationTerms,
) -> Result<CreationAddresses, RuntimeError> {
    let coordinator = ids.coordinator.to_bytes();
    let engine = ids.engine.to_bytes();
    let sovereign = CoordinatorPda::Sovereign {
        sovereign_id: terms.sovereign_id(),
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    let name = CoordinatorPda::SovereignName {
        creator,
        normalized_name_hash: &terms.name().normalized_name_hash,
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    let engine_pool = EnginePda::EnginePool {
        sovereign: &sovereign.address,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let page_zero = EnginePda::BinArray {
        sovereign: &sovereign.address,
        page_index: 0,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let gor_vault = EnginePda::GorVault {
        engine_pool: &engine_pool.address,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    let token_vault = EnginePda::TokenVault {
        engine_pool: &engine_pool.address,
    }
    .derive(&engine)
    .map_err(RuntimeError::Pda)?;
    Ok(CreationAddresses {
        sovereign,
        name,
        engine_pool,
        page_zero,
        gor_vault,
        token_vault,
    })
}

fn validate_creation_creator(account: &AccountInfo<'_>) -> Result<(), RuntimeError> {
    if account.owner != &solana_system_interface::program::ID {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidOwner));
    }
    if !account
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .is_empty()
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidAccountRelationship,
        ));
    }
    Ok(())
}

fn validate_creation_target(account: &AccountInfo<'_>, is_name: bool) -> Result<(), RuntimeError> {
    if account.owner != &solana_system_interface::program::ID
        || !account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
    {
        return Err(if is_name {
            RuntimeError::Coordinator(CoordinatorError::SovereignNameAlreadyExists)
        } else {
            RuntimeError::Program(ProgramError::AccountAlreadyInitialized)
        });
    }
    Ok(())
}

#[inline(never)]
fn prepare_creation_source(
    source_account: &AccountInfo<'_>,
    mint: &AccountInfo<'_>,
    creator: &Pubkey,
    token_program: &Pubkey,
    requested_inventory: u64,
) -> Result<TokenAccountSnapshot, RuntimeError> {
    let source = load_wallet_token_snapshot(
        source_account,
        mint,
        &ExpectedWalletTokenAccount {
            address: *source_account.key,
            mint: *mint.key,
            authority: *creator,
            token_program: *token_program,
            kind: WalletTokenAccountKind::Trader,
        },
    )?;
    if source.balances.spendable_tokens < requested_inventory {
        return Err(RuntimeError::InsufficientTokenBalance);
    }
    Ok(source)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use solana_program_option::COption;
    use sovereign_protocol_abi::{
        names::normalize_sovereign_name,
        pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    };
    use spl_token_2022::state::{Account, AccountState};

    #[test]
    fn eligibility_creation_instruction_requires_explicit_sbf_fixture() {
        use sovereign_protocol_abi::{
            creation_eligibility::CreationEligibilitySourceV1,
            instructions::CoordinatorEligibilityCreateInstruction,
        };
        let ids = ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        };
        for source in [
            CreationEligibilitySourceV1::Admin,
            CreationEligibilitySourceV1::Dumpster,
        ] {
            let data = CoordinatorEligibilityCreateInstruction::CreateSovereignEligibilityV1 {
                source,
                args: crate::creation_approval::tests::creation_args(),
            }
            .encode()
            .unwrap();
            assert_eq!(
                crate::dispatch::process_coordinator(&ids.coordinator, &ids, &[], &data),
                Err(if cfg!(feature = "eligibility-sbf-fixture") {
                    RuntimeError::Metas(
                        sovereign_protocol_abi::account_metas::MetaError::AccountCount,
                    )
                } else if cfg!(feature = "production-creation") {
                    RuntimeError::WrongProgram
                } else {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                })
            );
        }
    }

    fn with_accounts(
        program: Pubkey,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        with_source_accounts(program, None, test);
    }

    pub(crate) fn with_source_accounts(
        program: Pubkey,
        withheld: Option<u64>,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        with_creator_source_accounts(program, withheld, Pubkey::new_from_array([20; 32]), test);
    }

    pub(crate) fn with_creator_source_accounts(
        program: Pubkey,
        withheld: Option<u64>,
        creator: Pubkey,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        with_creator_fee_source_accounts(
            program,
            withheld,
            0,
            creator,
            crate::creation_approval::tests::creation_args(),
            None,
            test,
        );
    }

    fn with_creator_fee_source_accounts(
        program: Pubkey,
        withheld: Option<u64>,
        maximum_fee: u64,
        creator: Pubkey,
        args: sovereign_protocol_abi::instructions::CreateSovereignArgs,
        mint_metadata_fields: Option<usize>,
        test: impl FnOnce(&mut [AccountInfo<'_>], &ProgramIds, &[u8]),
    ) {
        crate::creation_approval::tests::with_token_accounts(
            program,
            |protocol, mint_data| {
                use spl_token_2022::extension::{transfer_fee::TransferFeeConfig, ExtensionType};
                let mut config = TransferFeeConfig::default();
                if withheld.is_some() {
                    protocol.allowed_extension_count = 1;
                    protocol.allowed_extension_ids[0] = ExtensionType::TransferFeeConfig as u16;
                    config.older_transfer_fee.transfer_fee_basis_points = 100.into();
                    config.newer_transfer_fee.transfer_fee_basis_points = 100.into();
                    config.older_transfer_fee.maximum_fee = maximum_fee.into();
                    config.newer_transfer_fee.maximum_fee = maximum_fee.into();
                    *mint_data = crate::mint::tests::mint_bytes(
                        crate::mint::tests::base_mint(),
                        Some(config),
                    );
                }
                if let Some(field_count) = mint_metadata_fields {
                    use spl_token_2022::extension::{
                        metadata_pointer::MetadataPointer, BaseStateWithExtensionsMut,
                        StateWithExtensionsMut,
                    };
                    use spl_token_metadata_interface::state::TokenMetadata;
                    let mint = Pubkey::new_from_array([7; 32]);
                    let pointer = MetadataPointer {
                        authority: None.try_into().unwrap(),
                        metadata_address: Some(mint).try_into().unwrap(),
                    };
                    let mut metadata = TokenMetadata {
                        mint,
                        name: "Boundary".into(),
                        symbol: "BOUND".into(),
                        uri: "https://example.invalid/token".into(),
                        additional_metadata: (0..field_count)
                            .map(|index| (alloc::format!("{index:04}"), "".into()))
                            .collect(),
                        ..TokenMetadata::default()
                    };
                    let initial_length = crate::mint::tests::metadata_bytes(
                        mint,
                        &metadata,
                        pointer,
                        withheld.is_some(),
                    )
                    .len();
                    assert!(initial_length <= 4096);
                    metadata.name = "x".repeat(metadata.name.len() + 4096 - initial_length);
                    *mint_data = crate::mint::tests::metadata_bytes(
                        mint,
                        &metadata,
                        pointer,
                        withheld.is_some(),
                    );
                    assert_eq!(mint_data.len(), 4096);
                    if withheld.is_some() {
                        let mut state =
                            StateWithExtensionsMut::<spl_token_2022::state::Mint>::unpack(
                                mint_data,
                            )
                            .unwrap();
                        *state.get_extension_mut::<TransferFeeConfig>().unwrap() = config;
                        protocol.allowed_extension_count = 3;
                        protocol.allowed_extension_ids[..3].copy_from_slice(&[
                            ExtensionType::TransferFeeConfig as u16,
                            ExtensionType::MetadataPointer as u16,
                            ExtensionType::TokenMetadata as u16,
                        ]);
                    } else {
                        protocol.allowed_extension_count = 2;
                        protocol.allowed_extension_ids[..2].copy_from_slice(&[
                            ExtensionType::MetadataPointer as u16,
                            ExtensionType::TokenMetadata as u16,
                        ]);
                    }
                }
            },
            |input, coordinator| {
                let ids = ProgramIds {
                    coordinator: *coordinator,
                    engine: Pubkey::new_from_array([5; 32]),
                };
                let name = normalize_sovereign_name(&args.display_name).unwrap();
                let sovereign = CoordinatorPda::Sovereign {
                    sovereign_id: args.expected_sovereign_id,
                }
                .derive(&coordinator.to_bytes())
                .unwrap();
                let name = CoordinatorPda::SovereignName {
                    creator: &creator.to_bytes(),
                    normalized_name_hash: &name.normalized_name_hash,
                }
                .derive(&coordinator.to_bytes())
                .unwrap();
                let pool = EnginePda::EnginePool {
                    sovereign: &sovereign.address,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap();
                let page = EnginePda::BinArray {
                    sovereign: &sovereign.address,
                    page_index: 0,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap();
                let gor = EnginePda::GorVault {
                    engine_pool: &pool.address,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap();
                let vault = EnginePda::TokenVault {
                    engine_pool: &pool.address,
                }
                .derive(&ids.engine.to_bytes())
                .unwrap();
                let event = CoordinatorPda::EventAuthority
                    .derive(&coordinator.to_bytes())
                    .unwrap();
                let system = solana_system_interface::program::ID;
                let source = Account {
                    mint: *input[4].key,
                    owner: creator,
                    amount: args.requested_inventory,
                    delegate: COption::None,
                    state: AccountState::Initialized,
                    is_native: COption::None,
                    delegated_amount: 0,
                    close_authority: COption::None,
                };
                let copy = |index: usize| {
                    let account = &input[index];
                    (
                        *account.key,
                        *account.owner,
                        account.is_signer,
                        account.is_writable,
                        account.executable,
                        account.lamports(),
                        account.try_borrow_data().unwrap().to_vec(),
                    )
                };
                let mut storage = vec![
                    (creator, system, true, true, false, 10_000_000, Vec::new()),
                    copy(3),
                    (
                        Pubkey::new_from_array([2; 32]),
                        system,
                        false,
                        true,
                        false,
                        100,
                        Vec::new(),
                    ),
                    copy(0),
                    copy(1),
                    copy(2),
                ];
                for canonical in [sovereign, name, pool, page, gor, vault] {
                    storage.push((
                        Pubkey::new_from_array(canonical.address),
                        system,
                        false,
                        true,
                        false,
                        333,
                        Vec::new(),
                    ));
                }
                storage.extend([
                    copy(4),
                    (
                        Pubkey::new_from_array([21; 32]),
                        program,
                        false,
                        true,
                        false,
                        100,
                        crate::token_vault::tests::account_bytes(
                            source,
                            program == TOKEN_2022_PROGRAM,
                            withheld,
                        ),
                    ),
                    copy(5),
                    (ids.engine, system, false, false, true, 100, Vec::new()),
                    (
                        system,
                        solana_sdk_ids::native_loader::ID,
                        false,
                        false,
                        true,
                        100,
                        Vec::new(),
                    ),
                    (
                        Pubkey::new_from_array(event.address),
                        system,
                        false,
                        false,
                        false,
                        100,
                        Vec::new(),
                    ),
                    (ids.coordinator, system, false, false, true, 100, Vec::new()),
                ]);
                let mut accounts: Vec<_> = storage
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
                let before = snapshot(&accounts);
                let data = CoordinatorInstruction::CreateSovereign { args }
                    .encode()
                    .unwrap();
                test(&mut accounts, &ids, &data);
                assert_eq!(snapshot(&accounts), before);
            },
        );
    }

    fn validator_creation_fixture(
        creator: Pubkey,
        token_program: Pubkey,
        withheld: Option<u64>,
    ) -> serde_json::Value {
        validator_creation_fixture_with_profile(creator, token_program, withheld, "baseline")
    }

    pub(crate) fn validator_creation_fixture_with_profile(
        creator: Pubkey,
        token_program: Pubkey,
        withheld: Option<u64>,
        profile: &str,
    ) -> serde_json::Value {
        use alloc::string::ToString;
        use sovereign_protocol_abi::{
            accounts::{
                EngineOwnershipV1, OwnershipAuthorityV1, OwnershipOfferV1, SovereignOwnershipV1,
                SovereignV2,
            },
            encode_account,
            instructions::CoordinatorFeePolicyCreateInstruction,
            pda::OwnershipPda,
            primitives::OptionalPubkey,
        };
        assert!([LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM].contains(&token_program));
        assert!(withheld.is_none() || token_program == TOKEN_2022_PROGRAM);
        assert!([
            "baseline",
            "maximum-metadata",
            "fee-rounding",
            "maximum-mint",
            "maximum-mint-fields",
            "business-maximum-mint-fields"
        ]
        .contains(&profile));
        let mint_metadata_fields = match profile {
            "maximum-mint" => Some(0),
            "maximum-mint-fields" | "business-maximum-mint-fields" => Some(256),
            _ => None,
        };
        if mint_metadata_fields.is_some() {
            assert_eq!(token_program, TOKEN_2022_PROGRAM);
            assert_eq!(
                withheld.is_none(),
                profile == "business-maximum-mint-fields"
            );
        }
        let maximum_metadata = profile == "maximum-metadata" || mint_metadata_fields.is_some();
        let mut args = crate::creation_approval::tests::creation_args();
        if profile == "fee-rounding" {
            assert_eq!(token_program, TOKEN_2022_PROGRAM);
            assert!(withheld.is_some());
            args.requested_inventory = 99_999_801;
            args.min_initial_inventory_received = 98_999_802;
        }
        if maximum_metadata {
            args.display_name.len = 32;
            args.display_name.bytes = *b"ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
            args.image_uri.len = 200;
            args.image_uri.bytes.fill(b'x');
            let prefix = b"https://example.invalid/";
            args.image_uri.bytes[..prefix.len()].copy_from_slice(prefix);
        }
        let mut fixture = None;
        with_creator_fee_source_accounts(
            token_program,
            withheld,
            1_000_000,
            creator,
            args,
            mint_metadata_fields,
            |accounts, ids, data| {
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                let CoordinatorInstruction::CreateSovereign { args } =
                    CoordinatorInstruction::decode(data).unwrap()
                else {
                    panic!("creation fixture instruction");
                };
                let requested_inventory = args.requested_inventory;
                let transfer_fee = prepared
                    .token()
                    .mint()
                    .transfer_fee_config
                    .map(|config| {
                        assert_eq!(config.older_transfer_fee, config.newer_transfer_fee);
                        config
                            .older_transfer_fee
                            .calculate_fee(requested_inventory)
                            .unwrap()
                    })
                    .unwrap_or(0);
                let inventory = requested_inventory.checked_sub(transfer_fee).unwrap();
                let minimum_rejected = (profile == "fee-rounding").then(|| {
                    let mut rejected = args.clone();
                    rejected.min_initial_inventory_received = inventory + 1;
                    CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
                        args: rejected,
                    }
                    .encode()
                    .unwrap()
                });
                let instruction =
                    CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
                        args,
                    }
                    .encode()
                    .unwrap();
                let sovereign = accounts[6].key.to_bytes();
                let engine_pool = accounts[8].key.to_bytes();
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
                let authority = OwnershipAuthorityV1 {
                    sovereign,
                    engine_pool,
                    original_creator: creator.to_bytes(),
                    current_owner: creator.to_bytes(),
                    permanently_locked: false,
                    ownership_revision: 0,
                };
                let coordinator_ownership = SovereignOwnershipV1 {
                    account_version: SovereignOwnershipV1::VERSION,
                    bump: coordinator_pda.bump,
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
                };
                let engine_ownership = EngineOwnershipV1 {
                    account_version: EngineOwnershipV1::VERSION,
                    bump: engine_pda.bump,
                    authority,
                };
                let mut metas: Vec<_> = accounts.iter().map(|account| serde_json::json!({
                "pubkey": account.key.to_string(), "isSigner": account.is_signer, "isWritable": account.is_writable,
            })).collect();
                for address in [coordinator_pda.address, engine_pda.address] {
                    metas.push(serde_json::json!({ "pubkey": Pubkey::new_from_array(address).to_string(), "isSigner": false, "isWritable": true }));
                }
                let rent = solana_sysvar::rent::Rent::default();
                let prerequisites: Vec<_> = accounts.iter().enumerate().filter(|(role, account)| !account.executable && !(6..12).contains(role)).map(|(role, account)| {
                let bytes = account.try_borrow_data().unwrap().to_vec();
                serde_json::json!({ "pubkey": account.key.to_string(), "owner": account.owner.to_string(),
                    "lamports": if role == 0 { 2_000_000_000 } else { rent.minimum_balance(bytes.len()).max(1) }, "data": bytes })
            }).collect();
                let state = prepared
                    .plan_initial_fee_policy_engine_state(inventory)
                    .unwrap();
                fixture = Some(serde_json::json!({
                    "version": 1,
                    "scenario": if withheld.is_some() { "token-2022-transfer-fee-unlocked-creation" } else if token_program == LEGACY_TOKEN_PROGRAM { "legacy-unlocked-creation" } else { "token-2022-unlocked-creation" },
                    "creator": creator.to_string(),
                    "coordinator": ids.coordinator.to_string(), "engine": ids.engine.to_string(),
                    "accounts": prerequisites, "metas": metas, "create": instruction,
                    "newRoles": [6, 7, 8, 9, 10, 11, 19, 20],
                    "expected": { "inventory": inventory.to_string(), "creationFee": prepared.token().protocol().creation_fee_lamports.to_string(),
                        "sovereignLength": SovereignV2::LEN, "nameLength": sovereign_protocol_abi::accounts::SovereignName::LEN,
                        "pool": encode_account(state.pool()).unwrap(), "page": encode_account(state.page_zero()).unwrap(),
                        "gorVault": encode_account(state.gor_vault()).unwrap(),
                        "coordinatorOwnership": encode_account(&coordinator_ownership).unwrap(), "engineOwnership": encode_account(&engine_ownership).unwrap() },
                    "limitations": "Approval/protocol/mint prerequisites are fixtures, not on-chain approval or a complete lifecycle. Market and ownership accounts must be created by the transaction."
                }));
                if maximum_metadata {
                    let fixture = fixture.as_mut().unwrap();
                    fixture["inputProfile"] = serde_json::json!(profile);
                    fixture["expected"]["sovereignMetadata"] =
                        serde_json::json!(&instruction[16..250]);
                    if let Some(field_count) = mint_metadata_fields {
                        fixture["expected"]["mintLength"] = serde_json::json!(4096);
                        fixture["expected"]["mintMetadataFields"] = serde_json::json!(field_count);
                    }
                }
                if let Some(source_withheld) = withheld {
                    let expected = &mut fixture.as_mut().unwrap()["expected"];
                    expected["requestedInventory"] =
                        serde_json::json!(requested_inventory.to_string());
                    expected["transferFee"] = serde_json::json!(transfer_fee.to_string());
                    expected["sourceWithheld"] = serde_json::json!(source_withheld.to_string());
                    assert_eq!(
                        transfer_fee,
                        if profile == "fee-rounding" {
                            999_999
                        } else {
                            1_000_000
                        }
                    );
                }
                if let Some(rejected) = minimum_rejected {
                    let fixture = fixture.as_mut().unwrap();
                    fixture["inputProfile"] = serde_json::json!("fee-rounding");
                    fixture["minimumRejectedCreate"] = serde_json::json!(rejected);
                    fixture["expected"]["minimumRejectedError"] = serde_json::json!(
                        sovereign_protocol_abi::errors::CoordinatorError::InitialInventoryBelowMinimum as u32
                    );
                }
            },
        );
        fixture.unwrap()
    }

    #[test]
    fn validator_creation_fixture_excludes_market_and_ownership_state() {
        use alloc::string::ToString;
        let creator = Pubkey::new_from_array([27; 32]);
        for token_program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let fixture = validator_creation_fixture(creator, token_program, None);
            assert_eq!(fixture["metas"][14]["pubkey"], token_program.to_string());
            for role in [12, 13] {
                let account = fixture["accounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|account| account["pubkey"] == fixture["metas"][role]["pubkey"])
                    .unwrap();
                assert_eq!(account["owner"], token_program.to_string());
            }
            assert_validator_creation_fixture(&fixture);
        }
        let fixture = validator_creation_fixture(creator, TOKEN_2022_PROGRAM, Some(777));
        assert_validator_creation_fixture(&fixture);
        assert_eq!(fixture["expected"]["inventory"], "999000000");
        assert_eq!(fixture["expected"]["requestedInventory"], "1000000000");
        assert_eq!(fixture["expected"]["transferFee"], "1000000");
        assert_eq!(fixture["expected"]["sourceWithheld"], "777");
    }

    fn assert_validator_creation_fixture(fixture: &serde_json::Value) {
        let metas = fixture["metas"].as_array().unwrap();
        assert_eq!(metas.len(), 21);
        assert_eq!(metas[0]["pubkey"], fixture["creator"]);
        assert_eq!(metas[0]["isSigner"], true);
        for role in fixture["newRoles"].as_array().unwrap() {
            let target = &metas[role.as_u64().unwrap() as usize]["pubkey"];
            assert!(fixture["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|account| &account["pubkey"] != target));
        }
        assert_eq!(
            fixture["expected"]["coordinatorOwnership"]
                .as_array()
                .unwrap()
                .len(),
            205
        );
        assert_eq!(
            fixture["expected"]["engineOwnership"]
                .as_array()
                .unwrap()
                .len(),
            147
        );
    }

    #[test]
    fn validator_creation_fixture_accepts_maximum_metadata_without_wire_growth() {
        use sovereign_protocol_abi::instructions::CoordinatorFeePolicyCreateInstruction;
        let creator = Pubkey::new_from_array([27; 32]);
        for (program, withheld) in [
            (LEGACY_TOKEN_PROGRAM, None),
            (TOKEN_2022_PROGRAM, None),
            (TOKEN_2022_PROGRAM, Some(777)),
        ] {
            let baseline = validator_creation_fixture(creator, program, withheld);
            let maximum = validator_creation_fixture_with_profile(
                creator,
                program,
                withheld,
                "maximum-metadata",
            );
            assert_validator_creation_fixture(&maximum);
            let wire: Vec<u8> = serde_json::from_value(maximum["create"].clone()).unwrap();
            let CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args } =
                CoordinatorFeePolicyCreateInstruction::decode(&wire).unwrap();
            assert_eq!(args.display_name.len, 32);
            assert_eq!(args.image_uri.len, 200);
            assert!(args.image_uri.bytes.iter().all(u8::is_ascii_graphic));
            assert_eq!(wire.len(), baseline["create"].as_array().unwrap().len());
            assert_eq!(wire.len(), 274);
            assert_ne!(maximum["metas"][7], baseline["metas"][7]);
            for role in (0..21).filter(|role| *role != 7) {
                assert_eq!(maximum["metas"][role], baseline["metas"][role]);
            }
            assert_eq!(maximum["accounts"], baseline["accounts"]);
            assert_eq!(maximum["inputProfile"], "maximum-metadata");
            assert_eq!(
                maximum["expected"]["sovereignMetadata"],
                serde_json::json!(&wire[16..250])
            );
            let mut expected = maximum["expected"].clone();
            expected
                .as_object_mut()
                .unwrap()
                .remove("sovereignMetadata");
            assert_eq!(expected, baseline["expected"]);
        }
    }

    #[test]
    fn validator_creation_fixture_covers_fee_rounding_and_minimum() {
        use sovereign_protocol_abi::instructions::CoordinatorFeePolicyCreateInstruction;
        let fixture = validator_creation_fixture_with_profile(
            Pubkey::new_from_array([27; 32]),
            TOKEN_2022_PROGRAM,
            Some(777),
            "fee-rounding",
        );
        assert_validator_creation_fixture(&fixture);
        assert_eq!(fixture["expected"]["requestedInventory"], "99999801");
        assert_eq!(fixture["expected"]["transferFee"], "999999");
        assert_eq!(fixture["expected"]["inventory"], "98999802");
        assert_eq!(fixture["expected"]["sourceWithheld"], "777");
        assert_eq!(fixture["expected"]["minimumRejectedError"], 6705);
        let wire: Vec<u8> = serde_json::from_value(fixture["create"].clone()).unwrap();
        let rejected: Vec<u8> =
            serde_json::from_value(fixture["minimumRejectedCreate"].clone()).unwrap();
        let CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { mut args } =
            CoordinatorFeePolicyCreateInstruction::decode(&wire).unwrap();
        assert_eq!(args.min_initial_inventory_received, 98_999_802);
        args.min_initial_inventory_received += 1;
        assert_eq!(
            CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args }
                .encode()
                .unwrap(),
            rejected
        );
    }

    #[test]
    fn validator_creation_fixture_accepts_maximum_mint_shapes() {
        use spl_token_2022::extension::{
            metadata_pointer::MetadataPointer, BaseStateWithExtensions, StateWithExtensions,
        };
        use spl_token_metadata_interface::state::TokenMetadata;
        for (profile, field_count, withheld) in [
            ("maximum-mint", 0, Some(777)),
            ("maximum-mint-fields", 256, Some(777)),
            ("business-maximum-mint-fields", 256, None),
        ] {
            let fixture = validator_creation_fixture_with_profile(
                Pubkey::new_from_array([27; 32]),
                TOKEN_2022_PROGRAM,
                withheld,
                profile,
            );
            assert_validator_creation_fixture(&fixture);
            let account = fixture["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["pubkey"] == fixture["metas"][12]["pubkey"])
                .unwrap();
            let bytes: Vec<u8> = serde_json::from_value(account["data"].clone()).unwrap();
            assert_eq!(bytes.len(), 4096);
            let state = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&bytes).unwrap();
            let metadata = state.get_variable_len_extension::<TokenMetadata>().unwrap();
            assert_eq!(metadata.additional_metadata.len(), field_count);
            for (index, (key, value)) in metadata.additional_metadata.iter().enumerate() {
                assert_eq!(key, &alloc::format!("{index:04}"));
                assert!(value.is_empty());
            }
            assert!(metadata.name.bytes().all(|byte| byte == b'x'));
            assert_eq!(Option::<Pubkey>::from(metadata.update_authority), None);
            let pointer = state.get_extension::<MetadataPointer>().unwrap();
            assert_eq!(Option::<Pubkey>::from(pointer.authority), None);
            assert_eq!(
                Option::<Pubkey>::from(pointer.metadata_address),
                Some(metadata.mint)
            );
            if withheld.is_some() {
                assert_eq!(fixture["expected"]["inventory"], "999000000");
                assert_eq!(fixture["expected"]["transferFee"], "1000000");
            } else {
                assert_eq!(fixture["expected"]["inventory"], "1000000000");
                assert!(fixture["expected"]["transferFee"].is_null());
                assert_eq!(
                    state.get_extension_types().unwrap(),
                    [
                        spl_token_2022::extension::ExtensionType::MetadataPointer,
                        spl_token_2022::extension::ExtensionType::TokenMetadata,
                    ]
                );
            }
            assert_eq!(fixture["expected"]["mintMetadataFields"], field_count);
        }
    }

    #[test]
    #[ignore = "exports public prerequisites for the isolated creation validator"]
    fn export_validator_creation_fixture() {
        extern crate std;
        use core::str::FromStr;
        let directory = std::path::PathBuf::from(
            std::env::var("SOVEREIGN_FIXTURE_DIR").expect("SOVEREIGN_FIXTURE_DIR"),
        );
        let creator = Pubkey::from_str(
            &std::env::var("SOVEREIGN_TEST_CREATOR").expect("SOVEREIGN_TEST_CREATOR"),
        )
        .unwrap();
        let (token_program, withheld) =
            match std::env::var("SOVEREIGN_FIXTURE_TOKEN_PROGRAM").as_deref() {
                Ok("legacy") | Err(std::env::VarError::NotPresent) => (LEGACY_TOKEN_PROGRAM, None),
                Ok("token-2022") => (TOKEN_2022_PROGRAM, None),
                Ok("token-2022-transfer-fee") => (TOKEN_2022_PROGRAM, Some(777)),
                other => panic!("unsupported fixture token program: {other:?}"),
            };
        let profile = match std::env::var("SOVEREIGN_FIXTURE_INPUT_PROFILE").as_deref() {
            Ok("baseline") | Err(std::env::VarError::NotPresent) => "baseline",
            Ok("maximum-metadata") => "maximum-metadata",
            Ok("fee-rounding") => "fee-rounding",
            Ok("maximum-mint") => "maximum-mint",
            Ok("maximum-mint-fields") => "maximum-mint-fields",
            Ok("business-maximum-mint-fields") => "business-maximum-mint-fields",
            other => panic!("unsupported fixture input profile: {other:?}"),
        };
        let fixture =
            validator_creation_fixture_with_profile(creator, token_program, withheld, profile);
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("creation-fixture.json"))
            .unwrap();
        serde_json::to_writer_pretty(&mut output, &fixture).unwrap();
    }

    #[test]
    fn initial_engine_state_uses_received_inventory_and_exact_empty_accounting() {
        use sovereign_protocol_abi::{decode_account, encode_account, AccountLayout, AccountView};
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |accounts, ids, data| {
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                let before = prepared.clone();
                for received in [
                    prepared.terms().requested_inventory(),
                    prepared.terms().min_initial_inventory_received(),
                ] {
                    let planned = prepared.plan_initial_engine_state(received).unwrap();
                    let pool = planned.pool();
                    assert_eq!(
                        (pool.account_version, pool.bump, pool.gor_vault_bump),
                        (
                            1,
                            prepared.addresses.engine_pool.bump,
                            prepared.addresses.gor_vault.bump
                        )
                    );
                    assert_eq!(
                        (pool.pool_state, pool.token_decimals, pool.open_vault_count),
                        (EngineState::Trading, 9, 2)
                    );
                    assert_eq!(pool.sovereign, accounts[6].key.to_bytes());
                    assert_eq!(pool.coordinator_program, ids.coordinator.to_bytes());
                    assert_eq!(pool.creator, accounts[0].key.to_bytes());
                    assert_eq!(pool.token_mint, accounts[12].key.to_bytes());
                    assert_eq!(pool.token_program, program.to_bytes());
                    assert_eq!(pool.gor_vault, accounts[10].key.to_bytes());
                    assert_eq!(pool.token_vault, accounts[11].key.to_bytes());
                    assert_eq!(pool.rent_refund_recipient, pool.creator);
                    assert_eq!(pool.initial_spendable_inventory, received);
                    assert_eq!(pool.spendable_token_reserve, received);
                    assert_eq!((pool.base_price, pool.virtual_gor_offset), (1, 1));
                    assert_eq!(planned.economics().initial_spot_price, 1);
                    assert_eq!(pool.bin_zero_capacity, received / 3125);
                    assert_eq!(
                        (pool.core_bins, pool.extension_bins, pool.total_bins),
                        (5000, 1250, 6250)
                    );
                    assert_eq!(
                        (
                            pool.active_bin,
                            pool.highest_allocated_page,
                            pool.open_bin_array_count,
                            pool.creator_swap_fee_bps
                        ),
                        (0, 0, 1, 10)
                    );
                    assert_eq!(
                        [
                            pool.principal_gor_reserve,
                            pool.outstanding_settled_tokens,
                            pool.unclaimed_creator_fees,
                            pool.cumulative_creator_fees_accrued,
                            pool.cumulative_creator_fees_claimed,
                            pool.cumulative_gross_buy_token_debits,
                            pool.cumulative_net_sell_token_credits
                        ],
                        [0; 7]
                    );
                    assert_eq!(
                        planned.gor_vault(),
                        &GorVault {
                            account_version: 1,
                            bump: prepared.addresses.gor_vault.bump,
                            vault_state: VaultState::Active,
                            sovereign: accounts[6].key.to_bytes(),
                            engine_pool: accounts[8].key.to_bytes(),
                            rent_refund_recipient: pool.creator,
                            accounted_principal_gor: 0,
                            accounted_creator_fees: 0
                        }
                    );
                    let page = planned.page_zero();
                    assert_eq!(page.sovereign, pool.sovereign);
                    assert_eq!(page.engine_pool, accounts[8].key.to_bytes());
                    assert_eq!(page.rent_refund_recipient, pool.creator);
                    assert_eq!(
                        (
                            page.page_index,
                            page.initialized_bins,
                            page.account_version,
                            page.bump
                        ),
                        (0, 128, 1, prepared.addresses.page_zero.bump)
                    );
                    for (index, bin) in page.bins.iter().enumerate() {
                        let expected = pool.bin_zero_capacity
                            - (8000_u128 * u128::from(pool.bin_zero_capacity) * index as u128
                                / (10000 * 4999)) as u64;
                        assert_eq!(
                            bin,
                            &Bin {
                                original_capacity: expected,
                                tokens_remaining: expected,
                                gor_locked: 0
                            }
                        );
                    }
                    let pool_bytes = encode_account(pool).unwrap();
                    let vault_bytes = encode_account(planned.gor_vault()).unwrap();
                    let page_bytes = encode_account(page).unwrap();
                    assert_eq!(
                        (pool_bytes.len(), vault_bytes.len(), page_bytes.len()),
                        (EnginePool::LEN, GorVault::LEN, BinArray::LEN)
                    );
                    for (address, bytes, kind) in [
                        (accounts[8].key.to_bytes(), pool_bytes, 0),
                        (accounts[10].key.to_bytes(), vault_bytes, 1),
                        (accounts[9].key.to_bytes(), page_bytes, 2),
                    ] {
                        let owner = ids.engine.to_bytes();
                        let view = AccountView {
                            address: &address,
                            owner: &owner,
                            data: &bytes,
                        };
                        match kind {
                            0 => assert_eq!(
                                decode_account::<EnginePool>(view, &address, &owner).unwrap(),
                                *pool
                            ),
                            1 => assert_eq!(
                                decode_account::<GorVault>(view, &address, &owner).unwrap(),
                                *planned.gor_vault()
                            ),
                            _ => assert_eq!(
                                decode_account::<BinArray>(view, &address, &owner).unwrap(),
                                *page
                            ),
                        }
                    }
                    assert!(planned.nominal_capacity() > 0);
                }
                assert_eq!(prepared, before);
            });
        }
    }

    #[test]
    fn initial_fee_policy_engine_state_binds_received_inventory_and_preserves_shared_state() {
        use sovereign_protocol_abi::{decode_account, encode_account, AccountView};
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |accounts, ids, data| {
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                let preparation_before = prepared.clone();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| {
                        (
                            account.try_borrow_data().unwrap().to_vec(),
                            account.lamports(),
                        )
                    })
                    .collect();
                for received in [
                    prepared.terms().requested_inventory(),
                    prepared.terms().min_initial_inventory_received(),
                ] {
                    let frozen = prepared.plan_initial_engine_state(received).unwrap();
                    let planned = prepared
                        .plan_initial_fee_policy_engine_state(received)
                        .unwrap();
                    let pool = planned.pool();
                    assert_eq!(pool.account_version, 2);
                    assert_eq!(pool.initial_spendable_inventory, received);
                    assert_eq!(pool.spendable_token_reserve, received);
                    assert_eq!(
                        pool.fee_policy,
                        InventoryFeePolicyV1::creation_default(received).unwrap()
                    );
                    assert_eq!(planned.gor_vault(), frozen.gor_vault());
                    assert_eq!(planned.page_zero(), frozen.page_zero());
                    assert_eq!(planned.economics(), frozen.economics());
                    assert_eq!(planned.nominal_capacity(), frozen.nominal_capacity());
                    let frozen_bytes = encode_account(frozen.pool()).unwrap();
                    let revised_bytes = encode_account(pool).unwrap();
                    assert_eq!(revised_bytes.len(), EnginePoolV2::LEN);
                    assert_eq!(revised_bytes.len(), 490);
                    assert_eq!(frozen_bytes.len(), 392);
                    assert_eq!(revised_bytes[8], 2);
                    assert_eq!(revised_bytes[9..390], frozen_bytes[9..390]);
                    assert_eq!(revised_bytes[390..], pool.fee_policy.encode().unwrap());
                    let address = accounts[8].key.to_bytes();
                    let owner = ids.engine.to_bytes();
                    assert_eq!(
                        decode_account::<EnginePoolV2>(
                            AccountView {
                                address: &address,
                                owner: &owner,
                                data: &revised_bytes
                            },
                            &address,
                            &owner
                        )
                        .unwrap(),
                        *pool
                    );
                    assert!(decode_account::<EnginePool>(
                        AccountView {
                            address: &address,
                            owner: &owner,
                            data: &revised_bytes
                        },
                        &address,
                        &owner
                    )
                    .is_err());
                    assert!(decode_account::<EnginePoolV2>(
                        AccountView {
                            address: &address,
                            owner: &owner,
                            data: &frozen_bytes
                        },
                        &address,
                        &owner
                    )
                    .is_err());
                }
                assert_eq!(prepared, preparation_before);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (
                            account.try_borrow_data().unwrap().to_vec(),
                            account.lamports()
                        ))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn initial_fee_policy_engine_state_preserves_nominal_capacity_vectors() {
        for (received, capacity, nominal) in [
            (3125, 1, 6249),
            (1_000_000, 320, 1_003_085),
            (1_000_000_000, 320_000, 999_963_130),
        ] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let CoordinatorInstruction::CreateSovereign { mut args } =
                    CoordinatorInstruction::decode(data).unwrap()
                else {
                    panic!("fixture instruction");
                };
                args.min_initial_inventory_received = 1;
                let wire = CoordinatorInstruction::CreateSovereign { args }
                    .encode()
                    .unwrap();
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, &wire).unwrap();
                let planned = prepared
                    .plan_initial_fee_policy_engine_state(received)
                    .unwrap();
                assert_eq!(planned.pool().bin_zero_capacity, capacity);
                assert_eq!(planned.nominal_capacity(), nominal);
                assert_eq!(planned.pool().fee_policy.initial_inventory, received);
                assert_eq!(planned.pool().fee_policy.revision, 0);
                assert_eq!(planned.pool().open_bin_array_count, 1);
                assert_eq!(planned.page_zero().initialized_bins, 128);
            });
        }
    }

    #[test]
    fn initial_fee_policy_engine_state_rejects_invalid_receipts_and_economic_overflow() {
        use sovereign_engine_math::MathError;
        for (requested, minimum, price, received, error) in [
            (
                1_000_000_000,
                900_000_000,
                1,
                0,
                RuntimeError::Coordinator(CoordinatorError::InvalidInventory),
            ),
            (
                1_000_000_000,
                900_000_000,
                1,
                1_000_000_001,
                RuntimeError::Coordinator(CoordinatorError::InvalidInventory),
            ),
            (
                1_000_000_000,
                900_000_000,
                1,
                899_999_999,
                RuntimeError::Coordinator(CoordinatorError::InitialInventoryBelowMinimum),
            ),
            (
                3124,
                1,
                1,
                3124,
                RuntimeError::Math(MathError::ZeroCapacity),
            ),
            (
                6250,
                6250,
                u64::MAX,
                6250,
                RuntimeError::Math(MathError::ArithmeticOverflow),
            ),
        ] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let CoordinatorInstruction::CreateSovereign { mut args } =
                    CoordinatorInstruction::decode(data).unwrap()
                else {
                    panic!("fixture instruction");
                };
                args.requested_inventory = requested;
                args.min_initial_inventory_received = minimum;
                args.base_price = price;
                let wire = CoordinatorInstruction::CreateSovereign { args }
                    .encode()
                    .unwrap();
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, &wire).unwrap();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| {
                        (
                            account.try_borrow_data().unwrap().to_vec(),
                            account.lamports(),
                        )
                    })
                    .collect();
                assert_eq!(
                    prepared.plan_initial_fee_policy_engine_state(received),
                    Err(error)
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (
                            account.try_borrow_data().unwrap().to_vec(),
                            account.lamports()
                        ))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn initial_fee_policy_engine_state_uses_fixed_defaults_not_protocol_cap() {
        use sovereign_protocol_abi::{accounts::ProtocolState, encode_account};
        for cap in [10, 50, 2_000] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let previous_protocol = accounts[1].try_borrow_data().unwrap().to_vec();
                let mut protocol: ProtocolState =
                    crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator)
                        .unwrap();
                protocol.max_swap_fee_bps = cap;
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&encode_account(&protocol).unwrap());
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                let planned = prepared
                    .plan_initial_fee_policy_engine_state(
                        prepared.terms().min_initial_inventory_received(),
                    )
                    .unwrap();
                assert_eq!(planned.pool().fee_policy.buy_tiers[0].fee_bps, 10);
                assert_eq!(planned.pool().fee_policy.sell_fee_bps, 10);
                assert_eq!(planned.pool().fee_policy.revision, 0);
                assert_eq!(
                    prepared.initialize_pool_instruction().unwrap().data.len(),
                    42
                );
                assert_eq!(
                    prepared
                        .plan_initial_engine_state(prepared.terms().requested_inventory())
                        .unwrap()
                        .pool()
                        .account_version,
                    1
                );
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&previous_protocol);
            });
        }
    }

    #[test]
    fn initial_engine_state_preserves_frozen_nominal_capacity_vectors() {
        for (received, expected_capacity, nominal) in [
            (3125, 1, 6249),
            (1_000_000, 320, 1_003_085),
            (1_000_000_000, 320_000, 999_963_130),
        ] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let CoordinatorInstruction::CreateSovereign { mut args } =
                    CoordinatorInstruction::decode(data).unwrap()
                else {
                    panic!("fixture instruction");
                };
                args.min_initial_inventory_received = 1;
                let wire = CoordinatorInstruction::CreateSovereign { args }
                    .encode()
                    .unwrap();
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, &wire).unwrap();
                let planned = prepared.plan_initial_engine_state(received).unwrap();
                assert_eq!(planned.pool().bin_zero_capacity, expected_capacity);
                assert_eq!(planned.nominal_capacity(), nominal);
                assert_eq!(planned.pool().spendable_token_reserve, received);
                assert_eq!(planned.pool().initial_spendable_inventory, received);
                assert_eq!(planned.pool().open_bin_array_count, 1);
                assert_eq!(planned.page_zero().initialized_bins, 128);
            });
        }
    }

    #[test]
    fn initial_engine_state_rejects_invalid_receipts_zero_capacity_and_price_overflow() {
        use sovereign_engine_math::MathError;
        for (requested, minimum, price, received, error) in [
            (
                1_000_000_000,
                900_000_000,
                1,
                0,
                RuntimeError::Coordinator(CoordinatorError::InvalidInventory),
            ),
            (
                1_000_000_000,
                900_000_000,
                1,
                1_000_000_001,
                RuntimeError::Coordinator(CoordinatorError::InvalidInventory),
            ),
            (
                1_000_000_000,
                900_000_000,
                1,
                899_999_999,
                RuntimeError::Coordinator(CoordinatorError::InitialInventoryBelowMinimum),
            ),
            (
                3124,
                1,
                1,
                3124,
                RuntimeError::Math(MathError::ZeroCapacity),
            ),
            (
                6250,
                6250,
                u64::MAX,
                6250,
                RuntimeError::Math(MathError::ArithmeticOverflow),
            ),
        ] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let CoordinatorInstruction::CreateSovereign { mut args } =
                    CoordinatorInstruction::decode(data).unwrap()
                else {
                    panic!("fixture instruction");
                };
                args.requested_inventory = requested;
                args.min_initial_inventory_received = minimum;
                args.base_price = price;
                let wire = CoordinatorInstruction::CreateSovereign { args }
                    .encode()
                    .unwrap();
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, &wire).unwrap();
                assert_eq!(prepared.plan_initial_engine_state(received), Err(error));
            });
        }
        with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
            let CoordinatorInstruction::CreateSovereign { mut args } =
                CoordinatorInstruction::decode(data).unwrap()
            else {
                panic!("fixture instruction");
            };
            args.base_price = u64::MAX;
            let received = args.requested_inventory;
            let wire = CoordinatorInstruction::CreateSovereign { args }
                .encode()
                .unwrap();
            let prepared =
                prepare_sovereign_creation(&ids.coordinator, ids, accounts, &wire).unwrap();
            let planned = prepared.plan_initial_engine_state(received).unwrap();
            assert_eq!(planned.pool().virtual_gor_offset, u64::MAX);
            assert_eq!(planned.economics().initial_spot_price, u64::MAX);
        });
    }

    #[test]
    fn initial_engine_state_and_instruction_use_fixed_fee_not_protocol_cap() {
        use solana_instruction::AccountMeta;
        use sovereign_protocol_abi::{accounts::ProtocolState, encode_account};
        for cap in [10, 50, 2000] {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let before = accounts[1].try_borrow_data().unwrap().to_vec();
                let mut protocol: ProtocolState =
                    crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator)
                        .unwrap();
                protocol.max_swap_fee_bps = cap;
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&encode_account(&protocol).unwrap());
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                let planned = prepared
                    .plan_initial_engine_state(prepared.terms().requested_inventory())
                    .unwrap();
                assert_eq!(planned.pool().creator_swap_fee_bps, 10);
                let instruction = prepared.initialize_pool_instruction().unwrap();
                assert_eq!(instruction.program_id, ids.engine);
                assert_eq!(instruction.data.len(), 42);
                let decoded = EngineInstruction::decode(&instruction.data).unwrap();
                assert_eq!(
                    decoded,
                    EngineInstruction::InitializePool {
                        sovereign_id: 0,
                        base_price: 1,
                        requested_inventory: 1_000_000_000,
                        min_initial_inventory_received: 900_000_000,
                        creator_swap_fee_bps: 10
                    }
                );
                assert_eq!(
                    instruction.accounts,
                    vec![
                        AccountMeta::new_readonly(*accounts[6].key, true),
                        AccountMeta::new(*accounts[8].key, false),
                        AccountMeta::new(*accounts[0].key, true),
                        AccountMeta::new_readonly(*accounts[12].key, false),
                        AccountMeta::new(*accounts[13].key, false),
                        AccountMeta::new(*accounts[11].key, false),
                        AccountMeta::new(*accounts[10].key, false),
                        AccountMeta::new(*accounts[9].key, false),
                        AccountMeta::new_readonly(*accounts[14].key, false),
                        AccountMeta::new_readonly(*accounts[16].key, false),
                    ]
                );
                let inner: Vec<_> = [6, 8, 0, 12, 13, 11, 10, 9, 14, 16]
                    .into_iter()
                    .zip(&instruction.accounts)
                    .map(|(index, meta)| {
                        let mut account = accounts[index].clone();
                        account.is_signer = meta.is_signer;
                        account.is_writable = meta.is_writable;
                        account
                    })
                    .collect();
                let expected: Vec<_> = instruction
                    .accounts
                    .iter()
                    .map(|meta| meta.pubkey.to_bytes())
                    .collect();
                crate::validate_runtime_metas(decoded.account_schema(), &inner, &expected).unwrap();
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&before);
            });
        }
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
    fn creation_preflight_authenticates_all_accounts_without_reserving_or_transferring() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |accounts, ids, data| {
                let prepared =
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
                assert_eq!(prepared.creator(), accounts[0].key);
                assert_eq!(
                    prepared.addresses().sovereign.address,
                    accounts[6].key.to_bytes()
                );
                assert_eq!(
                    prepared.addresses().name.address,
                    accounts[7].key.to_bytes()
                );
                assert_eq!(
                    prepared.addresses().engine_pool.address,
                    accounts[8].key.to_bytes()
                );
                assert_eq!(
                    prepared.addresses().page_zero.address,
                    accounts[9].key.to_bytes()
                );
                assert_eq!(
                    prepared.addresses().gor_vault.address,
                    accounts[10].key.to_bytes()
                );
                assert_eq!(
                    prepared.addresses().token_vault.address,
                    accounts[11].key.to_bytes()
                );
                assert_eq!(prepared.terms().next_sovereign_counter(), 1);
                assert_eq!(prepared.token().protocol().sovereign_counter, 0);
                assert_eq!(
                    prepared.source().balances.spendable_tokens,
                    prepared.terms().requested_inventory()
                );
                assert_eq!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                    Ok(prepared)
                );
            });
        }
    }

    #[test]
    fn creation_preflight_rejects_substituted_addresses_and_privileges() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for index in 0..19 {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let original = accounts[index].clone();
                accounts[index].key = &WRONG;
                let result = prepare_sovereign_creation(&ids.coordinator, ids, accounts, data);
                if index == 13 {
                    assert_eq!(result.unwrap().source().address, WRONG);
                } else {
                    assert!(result.is_err(), "substituted account {index}");
                }
                accounts[index] = original.clone();
                accounts[index].is_signer = !original.is_signer;
                assert!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).is_err(),
                    "signer {index}"
                );
                accounts[index] = original.clone();
                accounts[index].is_writable = !original.is_writable;
                assert!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).is_err(),
                    "writable {index}"
                );
                accounts[index] = original.clone();
                accounts[index].executable = !original.executable;
                assert!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).is_err(),
                    "executable {index}"
                );
                accounts[index] = original;
            });
        }
    }

    #[test]
    fn creation_preflight_rejects_occupied_pdas_and_propagates_borrows() {
        const FOREIGN: Pubkey = Pubkey::new_from_array([99; 32]);
        for index in 6..12 {
            with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
                let original = accounts[index].clone();
                let expected = if index == 7 {
                    RuntimeError::Coordinator(CoordinatorError::SovereignNameAlreadyExists)
                } else {
                    RuntimeError::Program(ProgramError::AccountAlreadyInitialized)
                };
                accounts[index].owner = &FOREIGN;
                let held = original.try_borrow_mut_data().unwrap();
                assert_eq!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                    Err(expected.clone())
                );
                accounts[index].owner = original.owner;
                assert_eq!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
                drop(held);
                let other_data = accounts[1].data.clone();
                accounts[index].data = other_data;
                assert_eq!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                    Err(expected)
                );
                accounts[index].data = original.data;
                **accounts[index].try_borrow_mut_lamports().unwrap() = 0;
                assert!(prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).is_ok());
                **accounts[index].try_borrow_mut_lamports().unwrap() = 333;
            });
        }
    }

    #[test]
    fn creation_preflight_binds_source_owner_mint_state_and_spendable_inventory() {
        use solana_program_pack::Pack;
        use spl_token_2022::extension::StateWithExtensionsMut;
        const FOREIGN: Pubkey = Pubkey::new_from_array([99; 32]);
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "owner",
                "mint",
                "frozen",
                "short_balance",
                "delegate",
                "close_authority",
            ] {
                with_accounts(program, |accounts, ids, data| {
                    let before = accounts[13].try_borrow_data().unwrap().to_vec();
                    let mut base = Account::unpack(&before[..Account::LEN]).unwrap();
                    match case {
                        "owner" => {
                            base.owner = FOREIGN;
                            base.delegate = COption::Some(*accounts[0].key);
                            base.delegated_amount = base.amount;
                        }
                        "mint" => base.mint = FOREIGN,
                        "frozen" => base.state = AccountState::Frozen,
                        "short_balance" => base.amount -= 1,
                        "delegate" => {
                            base.delegate = COption::Some(FOREIGN);
                            base.delegated_amount = base.amount;
                        }
                        _ => base.close_authority = COption::Some(FOREIGN),
                    }
                    {
                        let mut bytes = accounts[13].try_borrow_mut_data().unwrap();
                        if program == LEGACY_TOKEN_PROGRAM {
                            Account::pack(base, &mut bytes).unwrap();
                        } else {
                            let mut state =
                                StateWithExtensionsMut::<Account>::unpack(&mut bytes).unwrap();
                            state.base = base;
                            state.pack_base();
                        }
                    }
                    let result = prepare_sovereign_creation(&ids.coordinator, ids, accounts, data);
                    match case {
                        "owner" | "mint" => {
                            assert_eq!(result, Err(RuntimeError::AccountRelationship))
                        }
                        "frozen" => assert_eq!(result, Err(RuntimeError::TokenAccountPolicy)),
                        "short_balance" => {
                            assert_eq!(result, Err(RuntimeError::InsufficientTokenBalance))
                        }
                        _ => {
                            assert!(result.is_ok());
                        }
                    }
                    accounts[13]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&before);
                    let source = accounts[13].clone();
                    let held = source.try_borrow_mut_data().unwrap();
                    accounts[13].owner = &FOREIGN;
                    assert_eq!(
                        prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                        Err(RuntimeError::Abi(
                            sovereign_protocol_abi::AbiError::OwnerMismatch
                        ))
                    );
                    accounts[13].owner = source.owner;
                    assert_eq!(
                        prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    drop(held);
                });
            }
        }
    }

    #[test]
    fn creation_preflight_never_counts_source_withheld_fees_as_inventory() {
        use spl_token_2022::extension::StateWithExtensionsMut;
        with_source_accounts(TOKEN_2022_PROGRAM, Some(u64::MAX), |accounts, ids, data| {
            let prepared =
                prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
            assert_eq!(prepared.source().balances.withheld_tokens, u64::MAX);
            assert_eq!(
                prepared.source().balances.spendable_tokens,
                prepared.terms().requested_inventory()
            );
            let before = accounts[13].try_borrow_data().unwrap().to_vec();
            {
                let mut bytes = accounts[13].try_borrow_mut_data().unwrap();
                let mut state = StateWithExtensionsMut::<Account>::unpack(&mut bytes).unwrap();
                state.base.amount -= 1;
                state.pack_base();
            }
            assert_eq!(
                prepare_sovereign_creation(&ids.coordinator, ids, accounts, data),
                Err(RuntimeError::InsufficientTokenBalance)
            );
            accounts[13]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before);
        });
    }

    #[test]
    fn creation_preflight_rejects_wrong_dispatch_context_and_wire() {
        with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
            let held = accounts[1].try_borrow_mut_data().unwrap();
            for bad_ids in [
                ProgramIds {
                    coordinator: ids.engine,
                    engine: ids.engine,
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
                    prepare_sovereign_creation(&ids.coordinator, &bad_ids, accounts, data),
                    Err(RuntimeError::WrongProgram)
                );
            }
            assert_eq!(
                prepare_sovereign_creation(&ids.engine, ids, accounts, data),
                Err(RuntimeError::WrongProgram)
            );
            for length in [0, 8, data.len() - 1] {
                assert_eq!(
                    prepare_sovereign_creation(&ids.coordinator, ids, accounts, &data[..length]),
                    Err(RuntimeError::Coordinator(
                        CoordinatorError::InvalidInstructionData
                    ))
                );
            }
            let mut trailing = data.to_vec();
            trailing.push(0);
            assert_eq!(
                prepare_sovereign_creation(&ids.coordinator, ids, accounts, &trailing),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::InvalidInstructionData
                ))
            );
            assert_eq!(
                prepare_sovereign_creation(&ids.coordinator, ids, &accounts[..18], data),
                Err(RuntimeError::Metas(MetaError::AccountCount))
            );
            let mut extra = accounts.to_vec();
            extra.push(accounts[0].clone());
            assert_eq!(
                prepare_sovereign_creation(&ids.coordinator, ids, &extra, data),
                Err(RuntimeError::Metas(MetaError::AccountCount))
            );
            drop(held);
        });
    }

    #[test]
    fn creation_preflight_accepts_creator_treasury_alias_without_changing_state() {
        use sovereign_protocol_abi::{accounts::ProtocolState, encode_account};
        with_accounts(TOKEN_2022_PROGRAM, |accounts, ids, data| {
            let original_treasury = accounts[2].clone();
            let before = accounts[1].try_borrow_data().unwrap().to_vec();
            let mut protocol: ProtocolState =
                crate::decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator)
                    .unwrap();
            protocol.treasury = accounts[0].key.to_bytes();
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&protocol).unwrap());
            accounts[2] = accounts[0].clone();
            let prepared =
                prepare_sovereign_creation(&ids.coordinator, ids, accounts, data).unwrap();
            assert_eq!(
                prepared.token().protocol().treasury,
                prepared.creator().to_bytes()
            );
            accounts[2] = original_treasury;
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before);
        });
    }
}
