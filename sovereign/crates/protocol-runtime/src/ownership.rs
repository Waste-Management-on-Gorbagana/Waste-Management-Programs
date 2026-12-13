use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::accounts::Lifecycle;

#[cfg(any(
    feature = "business-cleanup-fixture",
    feature = "business-settlement-fixture",
    all(test, feature = "production-lifecycle")
))]
pub(crate) fn validate_unlocked_business_ownership<'info>(
    authority: &Pubkey,
    floor: &Pubkey,
    pool: &Pubkey,
    coordinator_info: &AccountInfo<'info>,
    engine_info: &AccountInfo<'info>,
    ids: &crate::dispatch::ProgramIds,
) -> Result<(), crate::RuntimeError> {
    use sovereign_protocol_abi::{
        accounts::{EngineOwnershipV1, SovereignOwnershipV1},
        pda::OwnershipPda,
    };
    let coordinator: SovereignOwnershipV1 =
        crate::decode_runtime_account(coordinator_info, coordinator_info.key, &ids.coordinator)?;
    let engine: EngineOwnershipV1 =
        crate::decode_runtime_account(engine_info, engine_info.key, &ids.engine)?;
    for (pda, program, info, bump) in [
        (
            OwnershipPda::Coordinator {
                sovereign: &floor.to_bytes(),
            },
            ids.coordinator,
            coordinator_info,
            coordinator.bump,
        ),
        (
            OwnershipPda::Engine {
                engine_pool: &pool.to_bytes(),
            },
            ids.engine,
            engine_info,
            engine.bump,
        ),
    ] {
        pda.derive(&program.to_bytes())
            .map_err(crate::RuntimeError::Pda)?
            .validate(&info.key.to_bytes(), bump)
            .map_err(crate::RuntimeError::Pda)?;
    }
    let owner = &coordinator.authority;
    if owner != &engine.authority
        || owner.sovereign != floor.to_bytes()
        || owner.engine_pool != pool.to_bytes()
        || owner.original_creator != authority.to_bytes()
        || owner.current_owner != authority.to_bytes()
        || owner.permanently_locked
        || owner.ownership_revision != 0
        || coordinator.sale_nonce != 0
        || coordinator.offer.active
    {
        return Err(crate::RuntimeError::AccountRelationship);
    }
    Ok(())
}

pub fn process_ownership_sale_fee_event_cpi(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), crate::RuntimeError> {
    use sovereign_protocol_abi::events::{
        OwnershipSaleFeeConfigInitializedV1, OwnershipSaleFeeRecipientUpdatedV1,
    };
    crate::coordinator_sell::validate_event_cpi_authority(
        executing_program,
        expected_coordinator,
        accounts,
    )?;
    let initialization =
        sovereign_protocol_abi::discriminator("event", "OwnershipSaleFeeConfigInitializedV1");
    if data.get(8..16) == Some(initialization.as_slice()) {
        OwnershipSaleFeeConfigInitializedV1::decode_cpi(data).map_err(crate::RuntimeError::Abi)?;
    } else {
        OwnershipSaleFeeRecipientUpdatedV1::decode_cpi(data).map_err(crate::RuntimeError::Abi)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
#[must_use = "Read-only ownership binding: recheck before use; this is not lock, migration or settlement authorization"]
pub struct LoadedOwnershipAccounts {
    executing_program: Pubkey,
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    market: alloc::boxed::Box<crate::fee_policy::LoadedFeePolicyAccounts>,
    coordinator: sovereign_protocol_abi::accounts::SovereignOwnershipV1,
    engine: sovereign_protocol_abi::accounts::EngineOwnershipV1,
    snapshots: alloc::vec::Vec<OwnershipAccountSnapshot>,
}

#[derive(Debug, PartialEq)]
struct OwnershipAccountSnapshot {
    address: Pubkey,
    is_signer: bool,
    is_writable: bool,
    lamports: u64,
    data: alloc::vec::Vec<u8>,
}

#[inline(never)]
fn load_ownership_market(
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<alloc::boxed::Box<crate::fee_policy::LoadedFeePolicyAccounts>, crate::RuntimeError> {
    Ok(alloc::boxed::Box::new(
        crate::fee_policy::load_fee_policy_accounts(
            &accounts[0],
            &accounts[1],
            &ids.engine,
            &ids.coordinator,
        )?,
    ))
}

pub fn load_ownership_accounts(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<LoadedOwnershipAccounts, crate::RuntimeError> {
    load_ownership_accounts_with_closing(executing_program, ids, accounts, false)
}

#[cfg(any(
    feature = "eligibility-management-sbf-fixture",
    feature = "production-lifecycle"
))]
pub(crate) fn load_closing_ownership_accounts(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<LoadedOwnershipAccounts, crate::RuntimeError> {
    if executing_program != &ids.engine {
        return Err(crate::RuntimeError::WrongProgram);
    }
    if !accounts.first().is_some_and(|account| account.is_signer) {
        return Err(crate::RuntimeError::Program(
            solana_program_error::ProgramError::MissingRequiredSignature,
        ));
    }
    load_ownership_accounts_with_closing(executing_program, ids, accounts, true)
}

fn load_ownership_accounts_with_closing(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    closing: bool,
) -> Result<LoadedOwnershipAccounts, crate::RuntimeError> {
    use crate::RuntimeError;
    use sovereign_protocol_abi::{
        accounts::{EngineOwnershipV1, EngineState, SovereignOwnershipV1},
        pda::OwnershipPda,
    };
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || (executing_program != &ids.coordinator && executing_program != &ids.engine)
    {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 4 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    if accounts.iter().enumerate().any(|(index, account)| {
        accounts[..index]
            .iter()
            .any(|other| other.key == account.key)
    }) {
        return Err(RuntimeError::AccountRelationship);
    }
    let market = load_ownership_market(ids, accounts)?;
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
    let coordinator: SovereignOwnershipV1 = crate::decode_runtime_account(
        &accounts[2],
        &Pubkey::new_from_array(coordinator_pda.address),
        &ids.coordinator,
    )?;
    let engine: EngineOwnershipV1 = crate::decode_runtime_account(
        &accounts[3],
        &Pubkey::new_from_array(engine_pda.address),
        &ids.engine,
    )?;
    coordinator_pda
        .validate(&accounts[2].key.to_bytes(), coordinator.bump)
        .map_err(RuntimeError::Pda)?;
    engine_pda
        .validate(&accounts[3].key.to_bytes(), engine.bump)
        .map_err(RuntimeError::Pda)?;
    if coordinator.authority != engine.authority
        || coordinator.authority.sovereign != sovereign
        || coordinator.authority.engine_pool != engine_pool
        || coordinator.authority.original_creator != market.sovereign.creator
        || market.sovereign.creator_control_renounced
        || (coordinator.authority.permanently_locked
            && market.sovereign.lifecycle == Lifecycle::Closed)
        || !(matches!(
            (market.sovereign.lifecycle, market.pool.pool_state),
            (Lifecycle::Open, EngineState::Trading)
                | (Lifecycle::Paused, EngineState::Paused)
                | (Lifecycle::Closed, EngineState::Unwound)
        ) || (closing
            && matches!(
                (market.sovereign.lifecycle, market.pool.pool_state),
                (
                    Lifecycle::Closed,
                    EngineState::Trading | EngineState::Paused
                )
            )))
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let snapshots = accounts
        .iter()
        .map(|account| {
            Ok(OwnershipAccountSnapshot {
                address: *account.key,
                is_signer: account.is_signer,
                is_writable: account.is_writable,
                lamports: account.try_lamports().map_err(RuntimeError::Program)?,
                data: account
                    .try_borrow_data()
                    .map_err(RuntimeError::Program)?
                    .to_vec(),
            })
        })
        .collect::<Result<alloc::vec::Vec<_>, RuntimeError>>()?;
    Ok(LoadedOwnershipAccounts {
        executing_program: *executing_program,
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
        market,
        coordinator,
        engine,
        snapshots,
    })
}

impl LoadedOwnershipAccounts {
    pub fn coordinator(&self) -> &sovereign_protocol_abi::accounts::SovereignOwnershipV1 {
        &self.coordinator
    }
    pub fn engine(&self) -> &sovereign_protocol_abi::accounts::EngineOwnershipV1 {
        &self.engine
    }
    pub fn market(&self) -> &crate::fee_policy::LoadedFeePolicyAccounts {
        &self.market
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        let current = load_ownership_accounts(executing_program, ids, accounts)?;
        if self != &current {
            return Err(crate::RuntimeError::AccountRelationship);
        }
        Ok(())
    }

    pub fn authenticate_current_owner(
        &self,
        actor: &AccountInfo<'_>,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        if !actor.is_signer {
            return Err(crate::RuntimeError::Program(
                solana_program_error::ProgramError::MissingRequiredSignature,
            ));
        }
        if actor.key.to_bytes() != self.coordinator.authority.current_owner {
            return Err(crate::RuntimeError::AccountRelationship);
        }
        Ok(())
    }

    pub fn authorize_owner_close(
        &self,
        actor: &AccountInfo<'_>,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), OwnershipOperationError> {
        self.detached_model_checked(executing_program, ids, accounts)?
            .authorize_close(actor)?;
        Ok(())
    }

    pub fn detached_model_checked(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<SovereignOwnership, crate::RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let authority = &self.coordinator.authority;
        let offer = &self.coordinator.offer;
        Ok(SovereignOwnership {
            sovereign: Pubkey::new_from_array(authority.sovereign),
            original_creator: Pubkey::new_from_array(authority.original_creator),
            owner: Pubkey::new_from_array(authority.current_owner),
            permanently_locked: authority.permanently_locked,
            lifecycle: self.market.sovereign.lifecycle,
            nonce: self.coordinator.sale_nonce,
            offer: offer.active.then_some(SaleTerms {
                sovereign: Pubkey::new_from_array(authority.sovereign),
                seller: Pubkey::new_from_array(authority.current_owner),
                nonce: self.coordinator.sale_nonce,
                price_lamports: offer.price_lamports,
                expires_at_slot: offer.expires_at_slot,
                designated_buyer: offer
                    .designated_buyer
                    .present
                    .then_some(Pubkey::new_from_array(offer.designated_buyer.key)),
            }),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipOfferChange {
    Offer {
        price_lamports: u64,
        expires_at_slot: u64,
        designated_buyer: Option<Pubkey>,
    },
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipOfferRequest {
    pub expected_ownership_revision: u64,
    pub expected_nonce: u64,
    pub change: OwnershipOfferChange,
}

#[derive(Debug, PartialEq)]
pub enum OwnershipOperationError {
    Runtime(crate::RuntimeError),
    Ownership(OwnershipError),
}

impl From<crate::RuntimeError> for OwnershipOperationError {
    fn from(error: crate::RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<OwnershipError> for OwnershipOperationError {
    fn from(error: OwnershipError) -> Self {
        Self::Ownership(error)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Account-backed offer update still requires an atomic instruction/event boundary before production routing"]
pub struct CommittedOwnershipOffer {
    binding: LoadedOwnershipAccounts,
    previous_offer: sovereign_protocol_abi::accounts::OwnershipOfferV1,
    previous_nonce: u64,
}

impl CommittedOwnershipOffer {
    pub fn binding(&self) -> &LoadedOwnershipAccounts {
        &self.binding
    }
    pub fn previous_offer(&self) -> &sovereign_protocol_abi::accounts::OwnershipOfferV1 {
        &self.previous_offer
    }
    pub fn previous_nonce(&self) -> u64 {
        self.previous_nonce
    }
}

impl LoadedOwnershipAccounts {
    pub fn update_sale_offer_checked(
        self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        owner: &AccountInfo<'_>,
        request: OwnershipOfferRequest,
    ) -> Result<CommittedOwnershipOffer, OwnershipOperationError> {
        self.update_sale_offer_with_clock(
            executing_program,
            ids,
            accounts,
            owner,
            request,
            crate::sysvars::read_clock,
        )
    }

    fn update_sale_offer_with_clock(
        mut self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        owner: &AccountInfo<'_>,
        request: OwnershipOfferRequest,
        read_clock: impl FnOnce() -> Result<solana_sysvar::clock::Clock, crate::RuntimeError>,
    ) -> Result<CommittedOwnershipOffer, OwnershipOperationError> {
        use crate::RuntimeError;
        if executing_program != &ids.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        self.authenticate_current_owner(owner, executing_program, ids, accounts)?;
        if !accounts[2].is_writable
            || owner.executable
            || accounts.iter().any(|account| account.key == owner.key)
        {
            return Err(RuntimeError::AccountRelationship.into());
        }
        if request.expected_ownership_revision != self.coordinator.authority.ownership_revision
            || request.expected_nonce != self.coordinator.sale_nonce
        {
            return Err(OwnershipError::StaleOffer.into());
        }
        let mut model = self.detached_model_checked(executing_program, ids, accounts)?;
        match request.change {
            OwnershipOfferChange::Offer {
                price_lamports,
                expires_at_slot,
                designated_buyer,
            } => {
                if designated_buyer.is_some_and(|buyer| {
                    buyer == ids.coordinator
                        || buyer == ids.engine
                        || accounts.iter().any(|account| *account.key == buyer)
                }) {
                    return Err(OwnershipError::InvalidTerms.into());
                }
                let clock = read_clock()?;
                model.offer_sale(
                    owner,
                    price_lamports,
                    expires_at_slot,
                    clock.slot,
                    designated_buyer,
                )?;
            }
            OwnershipOfferChange::Cancel => model.cancel_sale(owner)?,
        }
        self.verify_current_accounts(executing_program, ids, accounts)?;
        let previous_offer = self.coordinator.offer.clone();
        let previous_nonce = self.coordinator.sale_nonce;
        let mut next = self.coordinator.clone();
        next.sale_nonce = model.nonce();
        next.offer = match model.offer() {
            Some(terms) => sovereign_protocol_abi::accounts::OwnershipOfferV1 {
                active: true,
                price_lamports: terms.price_lamports,
                expires_at_slot: terms.expires_at_slot,
                designated_buyer: sovereign_protocol_abi::primitives::OptionalPubkey {
                    present: terms.designated_buyer.is_some(),
                    key: terms.designated_buyer.unwrap_or_default().to_bytes(),
                },
            },
            None => sovereign_protocol_abi::accounts::OwnershipOfferV1 {
                active: false,
                price_lamports: 0,
                expires_at_slot: 0,
                designated_buyer: sovereign_protocol_abi::primitives::OptionalPubkey {
                    present: false,
                    key: [0; 32],
                },
            },
        };
        let encoded = sovereign_protocol_abi::encode_account(&next).map_err(RuntimeError::Abi)?;
        accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?
            .copy_from_slice(&encoded);
        self.coordinator = next;
        self.snapshots[2].data = encoded;
        Ok(CommittedOwnershipOffer {
            binding: self,
            previous_offer,
            previous_nonce,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipError {
    InvalidIdentity,
    MissingSignature,
    NotOwner,
    Closed,
    NotOpen,
    AlreadyLocked,
    NotLocked,
    PermanentlyLocked,
    InvalidTerms,
    MissingOffer,
    StaleOffer,
    Expired,
    WrongBuyer,
    Overflow,
    InsufficientPayment,
    ProtocolPaused,
    InvalidFeeAccounting,
    InsolventVault,
}

pub const OWNERSHIP_SALE_FEE_BPS: u16 = 100;

#[derive(Debug, PartialEq)]
struct SaleFeeInitializationSnapshot {
    address: Pubkey,
    owner: Pubkey,
    is_signer: bool,
    is_writable: bool,
    executable: bool,
    lamports: u64,
    data: Option<alloc::vec::Vec<u8>>,
}

fn snapshot_sale_fee_initialization(
    accounts: &[AccountInfo<'_>],
) -> Result<alloc::vec::Vec<SaleFeeInitializationSnapshot>, crate::RuntimeError> {
    accounts
        .iter()
        .map(|account| {
            Ok(SaleFeeInitializationSnapshot {
                address: *account.key,
                owner: *account.owner,
                is_signer: account.is_signer,
                is_writable: account.is_writable,
                executable: account.executable,
                lamports: account
                    .try_lamports()
                    .map_err(crate::RuntimeError::Program)?,
                data: if account.executable {
                    None
                } else {
                    Some(
                        account
                            .try_borrow_data()
                            .map_err(crate::RuntimeError::Program)?
                            .to_vec(),
                    )
                },
            })
        })
        .collect()
}

fn verify_sale_fee_initialization(
    expected: &[SaleFeeInitializationSnapshot],
    accounts: &[AccountInfo<'_>],
) -> Result<(), crate::RuntimeError> {
    if snapshot_sale_fee_initialization(accounts)? != expected {
        return Err(crate::RuntimeError::AccountRelationship);
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub enum OwnershipSaleFeeConfigurationEvent {
    Initialized(sovereign_protocol_abi::events::OwnershipSaleFeeConfigInitializedV1),
    RecipientUpdated(sovereign_protocol_abi::events::OwnershipSaleFeeRecipientUpdatedV1),
}

impl OwnershipSaleFeeConfigurationEvent {
    fn encode_cpi(&self) -> Result<alloc::vec::Vec<u8>, crate::RuntimeError> {
        match self {
            Self::Initialized(event) => event.encode_cpi(),
            Self::RecipientUpdated(event) => event.encode_cpi(),
        }
        .map_err(crate::RuntimeError::Abi)
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Completed draft configuration operation: recheck exact accounts before further use"]
pub struct CompletedOwnershipSaleFeeConfiguration {
    binding: LoadedOwnershipSaleFeeConfig,
    event: OwnershipSaleFeeConfigurationEvent,
    snapshots: alloc::vec::Vec<SaleFeeInitializationSnapshot>,
}

impl CompletedOwnershipSaleFeeConfiguration {
    pub fn binding(&self) -> &LoadedOwnershipSaleFeeConfig {
        &self.binding
    }
    pub fn event(&self) -> &OwnershipSaleFeeConfigurationEvent {
        &self.event
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        if accounts.len() != self.snapshots.len() {
            return Err(crate::RuntimeError::Metas(
                sovereign_protocol_abi::account_metas::MetaError::AccountCount,
            ));
        }
        self.binding
            .verify_current_accounts(executing_program, ids, &accounts[..2])?;
        verify_sale_fee_initialization(&self.snapshots, accounts)
    }
}

pub fn execute_ownership_sale_fee_configuration(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<CompletedOwnershipSaleFeeConfiguration, crate::RuntimeError> {
    execute_ownership_sale_fee_configuration_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        data,
        (crate::sysvars::read_rent, crate::sysvars::read_clock),
        (
            |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
            |instruction, infos, seeds| {
                solana_cpi::invoke_signed(instruction, infos, seeds)
                    .map_err(crate::RuntimeError::Program)
            },
        ),
    )
}

fn execute_ownership_sale_fee_configuration_with<'info>(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    data: &[u8],
    (read_rent, read_clock): (
        impl FnOnce() -> Result<solana_sysvar::rent::Rent, crate::RuntimeError>,
        impl FnOnce() -> Result<solana_sysvar::clock::Clock, crate::RuntimeError>,
    ),
    (mut invoke_system, invoke_event): (
        impl FnMut(
            &solana_instruction::Instruction,
            &mut [AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), solana_program_error::ProgramError>,
        impl FnOnce(
            &solana_instruction::Instruction,
            &[AccountInfo<'info>],
            &[&[&[u8]]],
        ) -> Result<(), crate::RuntimeError>,
    ),
) -> Result<CompletedOwnershipSaleFeeConfiguration, crate::RuntimeError> {
    use crate::RuntimeError;
    use solana_program_error::ProgramError;
    use sovereign_protocol_abi::{
        accounts::ProtocolState,
        events::{
            OwnershipSaleFeeConfigInitializedV1, OwnershipSaleFeeRecipientUpdatedV1,
            ProtocolEventHeader,
        },
        instructions::CoordinatorOwnershipSaleFeeInstruction,
        pda::{CoordinatorPda, OwnershipPda},
    };
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || executing_program != &ids.coordinator
    {
        return Err(RuntimeError::WrongProgram);
    }
    let instruction =
        CoordinatorOwnershipSaleFeeInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let schema = instruction.account_schema();
    if accounts.len() != schema.declared.len() {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    let base_count = accounts.len() - 2;
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let config_pda = OwnershipPda::SaleFeeConfig
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let event_pda = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let mut protocol: ProtocolState = crate::decode_runtime_account(
        &accounts[0],
        &Pubkey::new_from_array(protocol_pda.address),
        &ids.coordinator,
    )?;
    protocol_pda
        .validate(&accounts[0].key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    let mut addresses: alloc::vec::Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    addresses[0] = protocol_pda.address;
    addresses[1] = config_pda.address;
    addresses[2] = protocol.authority;
    addresses[base_count] = event_pda.address;
    addresses[base_count + 1] = ids.coordinator.to_bytes();
    if base_count == 6 {
        addresses[5] = solana_system_interface::program::ID.to_bytes();
    }
    crate::validate_runtime_metas(schema, accounts, &addresses)?;
    protocol.protocol_event_sequence = protocol
        .protocol_event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let protocol_encoded =
        sovereign_protocol_abi::encode_account(&protocol).map_err(RuntimeError::Abi)?;
    {
        let data = accounts[0]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if data.len() != protocol_encoded.len() {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let mut expected = snapshot_sale_fee_initialization(accounts)?;
    let clock = read_clock()?;
    verify_sale_fee_initialization(&expected, accounts)?;
    let header = ProtocolEventHeader {
        event_version: 2,
        protocol_state: protocol_pda.address,
        sequence: protocol.protocol_event_sequence,
        slot: clock.slot,
        unix_timestamp: clock.unix_timestamp,
    };
    let event_accounts = accounts[base_count..].to_vec();
    let event_expected = snapshot_sale_fee_initialization(&event_accounts)?;
    let (mut binding, event) = match instruction {
        CoordinatorOwnershipSaleFeeInstruction::InitializeOwnershipSaleFeeConfigV1 {} => {
            let initialized = initialize_ownership_sale_fee_config_with(
                executing_program,
                ids,
                &mut accounts[..6],
                || {
                    let rent = read_rent()?;
                    verify_sale_fee_initialization(&event_expected, &event_accounts)?;
                    Ok(rent)
                },
                |instruction, infos, seeds| {
                    invoke_system(instruction, infos, seeds)?;
                    verify_sale_fee_initialization(&event_expected, &event_accounts).map_err(
                        |error| match error {
                            RuntimeError::Program(error) => error,
                            _ => ProgramError::InvalidAccountData,
                        },
                    )
                },
            )?;
            initialized.verify_current_accounts(executing_program, ids, &accounts[..6])?;
            let event = OwnershipSaleFeeConfigInitializedV1 {
                header,
                configuration: config_pda.address,
                authority: initialized.binding.protocol.authority,
                payer: initialized.snapshots[3].address.to_bytes(),
                recipient: initialized.binding.record.recipient,
                revision: initialized.binding.record.revision,
                funding_lamports: initialized.funding_lamports,
                configuration_lamports: initialized.snapshots[1].lamports,
                sale_fee_bps: OWNERSHIP_SALE_FEE_BPS,
            };
            for (current, next) in expected[..6].iter_mut().zip(initialized.snapshots) {
                *current = next;
            }
            (
                initialized.binding,
                OwnershipSaleFeeConfigurationEvent::Initialized(event),
            )
        }
        CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
            expected_revision,
        } => {
            let loaded = load_ownership_sale_fee_config(executing_program, ids, &accounts[..2])?;
            let committed = loaded.update_recipient_checked(
                executing_program,
                ids,
                &accounts[..4],
                expected_revision,
            )?;
            let event = OwnershipSaleFeeRecipientUpdatedV1 {
                header,
                configuration: config_pda.address,
                authority: committed.authority.to_bytes(),
                previous_recipient: committed.previous_recipient.to_bytes(),
                recipient: committed.binding.record.recipient,
                previous_revision: committed.previous_revision,
                revision: committed.binding.record.revision,
                sale_fee_bps: OWNERSHIP_SALE_FEE_BPS,
            };
            expected[1].data = Some(committed.binding.snapshots[1].data.clone());
            (
                committed.binding,
                OwnershipSaleFeeConfigurationEvent::RecipientUpdated(event),
            )
        }
    };
    verify_sale_fee_initialization(&expected, accounts)?;
    let event_instruction = solana_instruction::Instruction {
        program_id: ids.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            Pubkey::new_from_array(event_pda.address),
            true
        )],
        data: event.encode_cpi()?,
    };
    {
        let mut data = accounts[0]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if data.len() != protocol_encoded.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        data.copy_from_slice(&protocol_encoded);
    }
    binding.protocol = protocol;
    binding.snapshots[0].data = protocol_encoded.clone();
    expected[0].data = Some(protocol_encoded);
    verify_sale_fee_initialization(&expected, accounts)?;
    invoke_event(
        &event_instruction,
        &event_accounts,
        &[&[b"__event_authority", &[event_pda.bump]]],
    )?;
    let completed = CompletedOwnershipSaleFeeConfiguration {
        binding,
        event,
        snapshots: expected,
    };
    completed.verify_current_accounts(executing_program, ids, accounts)?;
    Ok(completed)
}

#[derive(Debug, PartialEq)]
#[must_use = "Configuration is initialized; canonical event completion and outer instruction integration remain required"]
pub struct InitializedOwnershipSaleFeeConfig {
    binding: LoadedOwnershipSaleFeeConfig,
    funding_lamports: u64,
    snapshots: alloc::vec::Vec<SaleFeeInitializationSnapshot>,
}

impl InitializedOwnershipSaleFeeConfig {
    pub fn binding(&self) -> &LoadedOwnershipSaleFeeConfig {
        &self.binding
    }
    pub fn funding_lamports(&self) -> u64 {
        self.funding_lamports
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        if accounts.len() != 6 {
            return Err(crate::RuntimeError::Metas(
                sovereign_protocol_abi::account_metas::MetaError::AccountCount,
            ));
        }
        self.binding
            .verify_current_accounts(executing_program, ids, &accounts[..2])?;
        verify_sale_fee_initialization(&self.snapshots, accounts)
    }
}

pub fn initialize_ownership_sale_fee_config_checked(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<InitializedOwnershipSaleFeeConfig, crate::RuntimeError> {
    initialize_ownership_sale_fee_config_with(
        executing_program,
        ids,
        &mut accounts.to_vec(),
        crate::sysvars::read_rent,
        |instruction, infos, seeds| solana_cpi::invoke_signed(instruction, infos, seeds),
    )
}

fn initialize_ownership_sale_fee_config_with<'info>(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &mut [AccountInfo<'info>],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, crate::RuntimeError>,
    mut invoke: impl FnMut(
        &solana_instruction::Instruction,
        &mut [AccountInfo<'info>],
        &[&[&[u8]]],
    ) -> Result<(), solana_program_error::ProgramError>,
) -> Result<InitializedOwnershipSaleFeeConfig, crate::RuntimeError> {
    use crate::RuntimeError;
    use solana_program_error::ProgramError;
    use sovereign_protocol_abi::{
        accounts::{OwnershipSaleFeeConfigV1, ProtocolState},
        pda::{CoordinatorPda, OwnershipPda},
        AccountLayout,
    };
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || executing_program != &ids.coordinator
    {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 6 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    for role in [0, 1, 5] {
        if accounts
            .iter()
            .enumerate()
            .any(|(other, account)| other != role && account.key == accounts[role].key)
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let config_pda = OwnershipPda::SaleFeeConfig
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState = crate::decode_runtime_account(
        &accounts[0],
        &Pubkey::new_from_array(protocol_pda.address),
        &ids.coordinator,
    )?;
    protocol_pda
        .validate(&accounts[0].key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    if !accounts[2].is_signer || !accounts[3].is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    if protocol.authority == [0; 32]
        || accounts[2].key.to_bytes() != protocol.authority
        || accounts[1].key.to_bytes() != config_pda.address
        || !accounts[1].is_writable
        || accounts[1].is_signer
        || !accounts[3].is_writable
        || accounts[5].key != &solana_system_interface::program::ID
        || !accounts[5].executable
        || accounts[5].is_signer
        || accounts[5].is_writable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    for role in [1, 3, 4] {
        let account = &accounts[role];
        if *account.key == Pubkey::default()
            || account.owner != &solana_system_interface::program::ID
            || account.executable
            || !account
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let record = OwnershipSaleFeeConfigV1 {
        account_version: OwnershipSaleFeeConfigV1::VERSION,
        bump: config_pda.bump,
        protocol: protocol_pda.address,
        recipient: accounts[4].key.to_bytes(),
        revision: 0,
    };
    let encoded = sovereign_protocol_abi::encode_account(&record).map_err(RuntimeError::Abi)?;
    let mut expected = snapshot_sale_fee_initialization(accounts)?;
    let rent = read_rent()?;
    verify_sale_fee_initialization(&expected, accounts)?;
    let top_up = rent
        .minimum_balance(encoded.len())
        .max(1)
        .saturating_sub(expected[1].lamports);
    let payer = *accounts[3].key;
    let target = *accounts[1].key;
    let payer_after = expected[3]
        .lamports
        .checked_sub(top_up)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    if top_up != 0 {
        expected[1].lamports = expected[1]
            .lamports
            .checked_add(top_up)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
        for snapshot in &mut expected {
            if snapshot.address == payer {
                snapshot.lamports = payer_after;
            }
        }
        let instruction = solana_system_interface::instruction::transfer(&payer, &target, top_up);
        let mut infos = [
            accounts[3].clone(),
            accounts[1].clone(),
            accounts[5].clone(),
        ];
        invoke(&instruction, &mut infos, &[]).map_err(RuntimeError::Program)?;
        accounts[3] = infos[0].clone();
        accounts[1] = infos[1].clone();
        accounts[5] = infos[2].clone();
        verify_sale_fee_initialization(&expected, accounts)?;
    }
    let bump = [config_pda.bump];
    let seeds: &[&[u8]] = &[b"ownership_sale_fee_v1", &bump];
    for allocate in [true, false] {
        let instruction = if allocate {
            expected[1].data = Some(alloc::vec![0; encoded.len()]);
            solana_system_interface::instruction::allocate(&target, encoded.len() as u64)
        } else {
            expected[1].owner = ids.coordinator;
            solana_system_interface::instruction::assign(&target, &ids.coordinator)
        };
        let mut infos = [accounts[1].clone(), accounts[5].clone()];
        invoke(&instruction, &mut infos, &[seeds]).map_err(RuntimeError::Program)?;
        accounts[1] = infos[0].clone();
        accounts[5] = infos[1].clone();
        verify_sale_fee_initialization(&expected, accounts)?;
    }
    {
        let mut data = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if data.len() != encoded.len() {
            return Err(RuntimeError::AccountRelationship);
        }
        data.copy_from_slice(&encoded);
    }
    expected[1].data = Some(encoded);
    verify_sale_fee_initialization(&expected, accounts)?;
    let binding = load_ownership_sale_fee_config(executing_program, ids, &accounts[..2])?;
    Ok(InitializedOwnershipSaleFeeConfig {
        binding,
        funding_lamports: top_up,
        snapshots: expected,
    })
}

#[derive(Debug, PartialEq)]
#[must_use = "Authenticated sale fee binding: recheck before use; only the consuming recipient-update method writes existing configuration"]
pub struct LoadedOwnershipSaleFeeConfig {
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    protocol: sovereign_protocol_abi::accounts::ProtocolState,
    record: sovereign_protocol_abi::accounts::OwnershipSaleFeeConfigV1,
    snapshots: alloc::vec::Vec<OwnershipAccountSnapshot>,
}

pub fn load_ownership_sale_fee_config(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<LoadedOwnershipSaleFeeConfig, crate::RuntimeError> {
    use crate::RuntimeError;
    use sovereign_protocol_abi::{
        accounts::{OwnershipSaleFeeConfigV1, ProtocolState},
        pda::{CoordinatorPda, OwnershipPda},
    };
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || executing_program != &ids.coordinator
    {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.len() != 2 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    if accounts[0].key == accounts[1].key {
        return Err(RuntimeError::AccountRelationship);
    }
    let protocol_pda = CoordinatorPda::ProtocolState
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let config_pda = OwnershipPda::SaleFeeConfig
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState = crate::decode_runtime_account(
        &accounts[0],
        &Pubkey::new_from_array(protocol_pda.address),
        &ids.coordinator,
    )?;
    let record: OwnershipSaleFeeConfigV1 = crate::decode_runtime_account(
        &accounts[1],
        &Pubkey::new_from_array(config_pda.address),
        &ids.coordinator,
    )?;
    protocol_pda
        .validate(&accounts[0].key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    config_pda
        .validate(&accounts[1].key.to_bytes(), record.bump)
        .map_err(RuntimeError::Pda)?;
    if protocol.authority == [0; 32]
        || record.protocol != accounts[0].key.to_bytes()
        || record.recipient == accounts[1].key.to_bytes()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let snapshots = accounts
        .iter()
        .map(|account| {
            Ok(OwnershipAccountSnapshot {
                address: *account.key,
                is_signer: account.is_signer,
                is_writable: account.is_writable,
                lamports: account.try_lamports().map_err(RuntimeError::Program)?,
                data: account
                    .try_borrow_data()
                    .map_err(RuntimeError::Program)?
                    .to_vec(),
            })
        })
        .collect::<Result<alloc::vec::Vec<_>, RuntimeError>>()?;
    Ok(LoadedOwnershipSaleFeeConfig {
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
        protocol,
        record,
        snapshots,
    })
}

impl LoadedOwnershipSaleFeeConfig {
    pub fn update_recipient_checked(
        mut self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        expected_revision: u64,
    ) -> Result<CommittedOwnershipSaleFeeRecipientUpdate, crate::RuntimeError> {
        use crate::RuntimeError;
        use solana_program_error::ProgramError;
        if accounts.len() != 4 {
            return Err(RuntimeError::Metas(
                sovereign_protocol_abi::account_metas::MetaError::AccountCount,
            ));
        }
        self.authenticate_protocol_authority(&accounts[2], executing_program, ids, &accounts[..2])?;
        let recipient = &accounts[3];
        if !accounts[1].is_writable
            || accounts[1].is_signer
            || expected_revision != self.record.revision
            || accounts[..2]
                .iter()
                .any(|account| account.key == accounts[2].key || account.key == recipient.key)
            || *recipient.key == Pubkey::default()
            || recipient.owner != &solana_system_interface::program::ID
            || recipient.executable
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if !recipient
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .is_empty()
        {
            return Err(RuntimeError::AccountRelationship);
        }
        let previous_recipient = self.record.recipient;
        let previous_revision = self.record.revision;
        let mut record = self.record.clone();
        record.recipient = recipient.key.to_bytes();
        record.revision = record
            .revision
            .checked_add(1)
            .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
        let encoded = sovereign_protocol_abi::encode_account(&record).map_err(RuntimeError::Abi)?;
        {
            let mut data = accounts[1]
                .try_borrow_mut_data()
                .map_err(RuntimeError::Program)?;
            if data.len() != encoded.len() {
                return Err(RuntimeError::AccountRelationship);
            }
            data.copy_from_slice(&encoded);
        }
        self.record = record;
        self.snapshots[1].data = encoded;
        self.verify_current_accounts(executing_program, ids, &accounts[..2])?;
        Ok(CommittedOwnershipSaleFeeRecipientUpdate {
            binding: self,
            authority: *accounts[2].key,
            previous_recipient: Pubkey::new_from_array(previous_recipient),
            previous_revision,
        })
    }

    pub fn record(&self) -> &sovereign_protocol_abi::accounts::OwnershipSaleFeeConfigV1 {
        &self.record
    }

    pub fn protocol_authority(&self) -> Pubkey {
        Pubkey::new_from_array(self.protocol.authority)
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        let current = load_ownership_sale_fee_config(executing_program, ids, accounts)?;
        if self != &current {
            return Err(crate::RuntimeError::AccountRelationship);
        }
        Ok(())
    }

    pub fn authenticate_protocol_authority(
        &self,
        actor: &AccountInfo<'_>,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        if !actor.is_signer {
            return Err(crate::RuntimeError::Program(
                solana_program_error::ProgramError::MissingRequiredSignature,
            ));
        }
        if *actor.key != self.protocol_authority() {
            return Err(crate::RuntimeError::AccountRelationship);
        }
        Ok(())
    }

    pub fn detached_model_checked(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<OwnershipSaleFeeConfig, crate::RuntimeError> {
        self.verify_current_accounts(executing_program, ids, accounts)?;
        Ok(OwnershipSaleFeeConfig {
            authority: self.protocol_authority(),
            recipient: Pubkey::new_from_array(self.record.recipient),
        })
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Recipient bytes are committed; canonical event completion and outer instruction integration remain required"]
pub struct CommittedOwnershipSaleFeeRecipientUpdate {
    binding: LoadedOwnershipSaleFeeConfig,
    authority: Pubkey,
    previous_recipient: Pubkey,
    previous_revision: u64,
}

impl CommittedOwnershipSaleFeeRecipientUpdate {
    pub fn binding(&self) -> &LoadedOwnershipSaleFeeConfig {
        &self.binding
    }
    pub fn authority(&self) -> Pubkey {
        self.authority
    }
    pub fn previous_recipient(&self) -> Pubkey {
        self.previous_recipient
    }
    pub fn previous_revision(&self) -> u64 {
        self.previous_revision
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Detached fee configuration: authenticate protocol authority and persisted configuration before on-chain use"]
pub struct OwnershipSaleFeeConfig {
    authority: Pubkey,
    recipient: Pubkey,
}

impl OwnershipSaleFeeConfig {
    pub fn new(authority: &AccountInfo<'_>, recipient: Pubkey) -> Result<Self, OwnershipError> {
        if !authority.is_signer {
            return Err(OwnershipError::MissingSignature);
        }
        if *authority.key == Pubkey::default() || recipient == Pubkey::default() {
            return Err(OwnershipError::InvalidIdentity);
        }
        Ok(Self {
            authority: *authority.key,
            recipient,
        })
    }

    pub fn recipient(&self) -> Pubkey {
        self.recipient
    }

    pub fn set_recipient(
        &mut self,
        authority: &AccountInfo<'_>,
        recipient: Pubkey,
    ) -> Result<(), OwnershipError> {
        if !authority.is_signer {
            return Err(OwnershipError::MissingSignature);
        }
        if *authority.key != self.authority {
            return Err(OwnershipError::InvalidIdentity);
        }
        if recipient == Pubkey::default() {
            return Err(OwnershipError::InvalidIdentity);
        }
        self.recipient = recipient;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleTerms {
    pub sovereign: Pubkey,
    pub seller: Pubkey,
    pub nonce: u64,
    pub price_lamports: u64,
    pub expires_at_slot: u64,
    pub designated_buyer: Option<Pubkey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "Detached ownership model: bind to versioned accounts and validated market state before on-chain use"]
pub struct SovereignOwnership {
    sovereign: Pubkey,
    original_creator: Pubkey,
    owner: Pubkey,
    permanently_locked: bool,
    lifecycle: Lifecycle,
    nonce: u64,
    offer: Option<SaleTerms>,
}

impl SovereignOwnership {
    pub fn new(sovereign: Pubkey, creator: Pubkey) -> Result<Self, OwnershipError> {
        if sovereign == Pubkey::default() || creator == Pubkey::default() || sovereign == creator {
            return Err(OwnershipError::InvalidIdentity);
        }
        Ok(Self {
            sovereign,
            original_creator: creator,
            owner: creator,
            permanently_locked: false,
            lifecycle: Lifecycle::Open,
            nonce: 0,
            offer: None,
        })
    }

    pub fn original_creator(&self) -> Pubkey {
        self.original_creator
    }
    pub fn owner(&self) -> Pubkey {
        self.owner
    }
    pub fn permanently_locked(&self) -> bool {
        self.permanently_locked
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn offer(&self) -> Option<SaleTerms> {
        self.offer
    }
    pub fn nonce(&self) -> u64 {
        self.nonce
    }

    fn require_owner(&self, actor: &AccountInfo<'_>) -> Result<(), OwnershipError> {
        if !actor.is_signer {
            return Err(OwnershipError::MissingSignature);
        }
        if *actor.key != self.owner {
            return Err(OwnershipError::NotOwner);
        }
        Ok(())
    }

    fn require_market(&self) -> Result<(), OwnershipError> {
        if self.lifecycle == Lifecycle::Closed {
            return Err(OwnershipError::Closed);
        }
        Ok(())
    }

    fn invalidate_offer(&mut self) -> Result<(), OwnershipError> {
        let nonce = self.nonce.checked_add(1).ok_or(OwnershipError::Overflow)?;
        self.nonce = nonce;
        self.offer = None;
        Ok(())
    }

    pub fn lock_closure(&mut self, actor: &AccountInfo<'_>) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        if self.permanently_locked {
            return Err(OwnershipError::AlreadyLocked);
        }
        if self.lifecycle != Lifecycle::Open {
            return Err(OwnershipError::NotOpen);
        }
        self.invalidate_offer()?;
        self.permanently_locked = true;
        Ok(())
    }

    pub fn set_paused(
        &mut self,
        actor: &AccountInfo<'_>,
        paused: bool,
    ) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        self.require_market()?;
        self.invalidate_offer()?;
        self.lifecycle = if paused {
            Lifecycle::Paused
        } else {
            Lifecycle::Open
        };
        Ok(())
    }

    pub fn record_configuration_change(
        &mut self,
        actor: &AccountInfo<'_>,
    ) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        self.require_market()?;
        self.invalidate_offer()
    }

    pub fn record_reward_or_surplus_claim(
        &mut self,
        actor: &AccountInfo<'_>,
    ) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        self.require_market()?;
        self.invalidate_offer()
    }

    pub fn authorize_swap_fee_claim(&self, actor: &AccountInfo<'_>) -> Result<(), OwnershipError> {
        self.require_owner(actor)
    }

    pub fn authorize_close(&self, actor: &AccountInfo<'_>) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        self.require_market()?;
        if self.permanently_locked {
            return Err(OwnershipError::PermanentlyLocked);
        }
        Ok(())
    }

    pub fn offer_sale(
        &mut self,
        actor: &AccountInfo<'_>,
        price_lamports: u64,
        expires_at_slot: u64,
        current_slot: u64,
        designated_buyer: Option<Pubkey>,
    ) -> Result<SaleTerms, OwnershipError> {
        self.require_owner(actor)?;
        self.require_market()?;
        if !self.permanently_locked {
            return Err(OwnershipError::NotLocked);
        }
        if price_lamports == 0
            || expires_at_slot <= current_slot
            || designated_buyer.is_some_and(|buyer| {
                buyer == Pubkey::default() || buyer == self.owner || buyer == self.sovereign
            })
        {
            return Err(OwnershipError::InvalidTerms);
        }
        self.invalidate_offer()?;
        let offer = SaleTerms {
            sovereign: self.sovereign,
            seller: self.owner,
            nonce: self.nonce,
            price_lamports,
            expires_at_slot,
            designated_buyer,
        };
        self.offer = Some(offer);
        Ok(offer)
    }

    pub fn cancel_sale(&mut self, actor: &AccountInfo<'_>) -> Result<(), OwnershipError> {
        self.require_owner(actor)?;
        self.invalidate_offer()
    }

    pub fn plan_sale(
        &self,
        buyer: &AccountInfo<'_>,
        accepted_terms: &SaleTerms,
        current_slot: u64,
        balances: SaleBalances,
        fee_config: &OwnershipSaleFeeConfig,
    ) -> Result<OwnershipSalePlan, OwnershipError> {
        if !buyer.is_signer {
            return Err(OwnershipError::MissingSignature);
        }
        self.require_market()?;
        if !self.permanently_locked {
            return Err(OwnershipError::NotLocked);
        }
        let offer = self.offer.ok_or(OwnershipError::MissingOffer)?;
        if offer != *accepted_terms {
            return Err(OwnershipError::StaleOffer);
        }
        if current_slot >= offer.expires_at_slot {
            return Err(OwnershipError::Expired);
        }
        if *buyer.key == Pubkey::default()
            || *buyer.key == self.owner
            || *buyer.key == self.sovereign
            || offer
                .designated_buyer
                .is_some_and(|designated| designated != *buyer.key)
        {
            return Err(OwnershipError::WrongBuyer);
        }
        if balances
            .cumulative_fees_accrued
            .checked_sub(balances.cumulative_fees_claimed)
            != Some(balances.unclaimed_fees)
        {
            return Err(OwnershipError::InvalidFeeAccounting);
        }
        let protected = balances
            .principal_gor
            .checked_add(balances.gor_vault_rent)
            .ok_or(OwnershipError::Overflow)?;
        let required = protected
            .checked_add(balances.unclaimed_fees)
            .ok_or(OwnershipError::Overflow)?;
        if balances.gor_vault_lamports < required {
            return Err(OwnershipError::InsolventVault);
        }
        if fee_config.recipient() == self.sovereign
            || (fee_config.recipient() == self.owner
                && balances.sale_fee_recipient_lamports != balances.seller_lamports)
            || (fee_config.recipient() == *buyer.key
                && balances.sale_fee_recipient_lamports != balances.buyer_lamports)
        {
            return Err(OwnershipError::InvalidIdentity);
        }
        let sale_fee = (u128::from(offer.price_lamports) * u128::from(OWNERSHIP_SALE_FEE_BPS))
            .div_ceil(10_000) as u64;
        let seller_proceeds = offer
            .price_lamports
            .checked_sub(sale_fee)
            .ok_or(OwnershipError::Overflow)?;
        let mut after = balances;
        after.buyer_lamports = balances
            .buyer_lamports
            .checked_sub(offer.price_lamports)
            .ok_or(OwnershipError::InsufficientPayment)?;
        after.seller_lamports = balances
            .seller_lamports
            .checked_add(seller_proceeds)
            .and_then(|value| value.checked_add(balances.unclaimed_fees))
            .ok_or(OwnershipError::Overflow)?;
        after.sale_fee_recipient_lamports = if fee_config.recipient() == *buyer.key {
            after.buyer_lamports = after
                .buyer_lamports
                .checked_add(sale_fee)
                .ok_or(OwnershipError::Overflow)?;
            after.buyer_lamports
        } else if fee_config.recipient() == self.owner {
            after.seller_lamports = after
                .seller_lamports
                .checked_add(sale_fee)
                .ok_or(OwnershipError::Overflow)?;
            after.seller_lamports
        } else {
            balances
                .sale_fee_recipient_lamports
                .checked_add(sale_fee)
                .ok_or(OwnershipError::Overflow)?
        };
        after.gor_vault_lamports = balances
            .gor_vault_lamports
            .checked_sub(balances.unclaimed_fees)
            .ok_or(OwnershipError::InsolventVault)?;
        after.unclaimed_fees = 0;
        after.cumulative_fees_claimed = balances
            .cumulative_fees_claimed
            .checked_add(balances.unclaimed_fees)
            .ok_or(OwnershipError::Overflow)?;
        let mut ownership_after = self.clone();
        ownership_after.invalidate_offer()?;
        ownership_after.owner = *buyer.key;
        Ok(OwnershipSalePlan {
            terms: offer,
            buyer: *buyer.key,
            sale_fee_recipient: fee_config.recipient(),
            sale_fee,
            before: balances,
            after,
            ownership_after,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipPurchaseRequest {
    pub expected_ownership_revision: u64,
    pub accepted_terms: SaleTerms,
}

#[derive(Debug, PartialEq)]
#[must_use = "Sale preparation is not payment proof: execute payments and atomically commit both ownership records before routing"]
pub struct PreparedOwnershipSale {
    coordinator_program: Pubkey,
    engine_program: Pubkey,
    plan: OwnershipSalePlan,
    coordinator_after: sovereign_protocol_abi::accounts::SovereignOwnershipV1,
    engine_after: sovereign_protocol_abi::accounts::EngineOwnershipV1,
    expected: alloc::vec::Vec<SaleFeeInitializationSnapshot>,
}

impl PreparedOwnershipSale {
    pub fn plan(&self) -> &OwnershipSalePlan {
        &self.plan
    }
    pub fn coordinator_after(&self) -> &sovereign_protocol_abi::accounts::SovereignOwnershipV1 {
        &self.coordinator_after
    }
    pub fn engine_after(&self) -> &sovereign_protocol_abi::accounts::EngineOwnershipV1 {
        &self.engine_after
    }
    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), crate::RuntimeError> {
        if executing_program != &self.coordinator_program
            || ids.coordinator != self.coordinator_program
            || ids.engine != self.engine_program
        {
            return Err(crate::RuntimeError::WrongProgram);
        }
        verify_sale_fee_initialization(&self.expected, accounts)
    }
}

pub fn prepare_ownership_sale_checked(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    request: OwnershipPurchaseRequest,
) -> Result<PreparedOwnershipSale, OwnershipOperationError> {
    prepare_ownership_sale_with(executing_program, ids, accounts, request, || {
        Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?))
    })
}

fn prepare_ownership_sale_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    request: OwnershipPurchaseRequest,
    read_sysvars: impl FnOnce() -> Result<
        (solana_sysvar::rent::Rent, solana_sysvar::clock::Clock),
        crate::RuntimeError,
    >,
) -> Result<PreparedOwnershipSale, OwnershipOperationError> {
    use crate::RuntimeError;
    use sovereign_protocol_abi::AccountLayout;
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    if accounts.len() != 12 {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        )
        .into());
    }
    if accounts.iter().any(|account| account.executable)
        || accounts[..9].iter().any(|account| account.is_signer)
        || [0, 1, 2, 3, 6, 9, 10, 11]
            .iter()
            .any(|role| !accounts[*role].is_writable)
        || accounts[..11].iter().enumerate().any(|(role, account)| {
            accounts[..role]
                .iter()
                .any(|other| other.key == account.key)
        })
        || accounts[..9]
            .iter()
            .any(|account| account.key == accounts[11].key)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    if !accounts[9].is_signer {
        return Err(OwnershipError::MissingSignature.into());
    }
    for wallet in &accounts[9..] {
        if wallet.owner != &solana_system_interface::program::ID
            || *wallet.key == Pubkey::default()
            || wallet.key == &ids.coordinator
            || wallet.key == &ids.engine
            || !wallet
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(OwnershipError::InvalidIdentity.into());
        }
    }
    let ownership = load_ownership_accounts(executing_program, ids, &accounts[..4])?;
    let fee_config = load_ownership_sale_fee_config(executing_program, ids, &accounts[4..6])?;
    if fee_config.protocol.globally_paused {
        return Err(OwnershipError::ProtocolPaused.into());
    }
    if accounts[10].key.to_bytes() != ownership.coordinator.authority.current_owner
        || accounts[11].key.to_bytes() != fee_config.record.recipient
    {
        return Err(OwnershipError::InvalidIdentity.into());
    }
    if request.expected_ownership_revision != ownership.coordinator.authority.ownership_revision {
        return Err(OwnershipError::StaleOffer.into());
    }
    ownership
        .market
        .sovereign
        .event_sequence
        .checked_add(1)
        .ok_or(OwnershipError::Overflow)?;
    let revision_after = request
        .expected_ownership_revision
        .checked_add(1)
        .ok_or(OwnershipError::Overflow)?;
    let expected = snapshot_sale_fee_initialization(accounts)?;
    let (rent, clock) = read_sysvars()?;
    let vaults = crate::fee_policy::load_fee_policy_vaults_with_rent(
        &accounts[0],
        &accounts[1],
        &accounts[6],
        &accounts[7],
        &accounts[8],
        ids,
        || Ok(rent.clone()),
    )?;
    let balances = SaleBalances {
        buyer_lamports: accounts[9].try_lamports().map_err(RuntimeError::Program)?,
        seller_lamports: accounts[10].try_lamports().map_err(RuntimeError::Program)?,
        sale_fee_recipient_lamports: accounts[11].try_lamports().map_err(RuntimeError::Program)?,
        gor_vault_lamports: accounts[6].try_lamports().map_err(RuntimeError::Program)?,
        gor_vault_rent: rent
            .minimum_balance(sovereign_protocol_abi::accounts::GorVault::LEN)
            .max(1),
        principal_gor: vaults.accounts.pool.principal_gor_reserve,
        unclaimed_fees: vaults.accounts.pool.unclaimed_creator_fees,
        cumulative_fees_accrued: vaults.accounts.pool.cumulative_creator_fees_accrued,
        cumulative_fees_claimed: vaults.accounts.pool.cumulative_creator_fees_claimed,
        accounted_token_inventory: vaults.accounts.pool.spendable_token_reserve,
        unaccounted_token_surplus: vaults.token_surplus,
    };
    let model = ownership.detached_model_checked(executing_program, ids, &accounts[..4])?;
    let config = fee_config.detached_model_checked(executing_program, ids, &accounts[4..6])?;
    let plan = model.plan_sale(
        &accounts[9],
        &request.accepted_terms,
        clock.slot,
        balances,
        &config,
    )?;
    let mut coordinator_after = ownership.coordinator;
    coordinator_after.authority.current_owner = plan.buyer().to_bytes();
    coordinator_after.authority.ownership_revision = revision_after;
    coordinator_after.sale_nonce = plan.ownership_after().nonce();
    coordinator_after.offer = sovereign_protocol_abi::accounts::OwnershipOfferV1 {
        active: false,
        price_lamports: 0,
        expires_at_slot: 0,
        designated_buyer: sovereign_protocol_abi::primitives::OptionalPubkey {
            present: false,
            key: [0; 32],
        },
    };
    let mut engine_after = ownership.engine;
    engine_after.authority = coordinator_after.authority.clone();
    sovereign_protocol_abi::encode_account(&coordinator_after).map_err(RuntimeError::Abi)?;
    sovereign_protocol_abi::encode_account(&engine_after).map_err(RuntimeError::Abi)?;
    verify_sale_fee_initialization(&expected, accounts)?;
    Ok(PreparedOwnershipSale {
        coordinator_program: ids.coordinator,
        engine_program: ids.engine,
        plan,
        coordinator_after,
        engine_after,
        expected,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleBalances {
    pub buyer_lamports: u64,
    pub seller_lamports: u64,
    pub sale_fee_recipient_lamports: u64,
    pub gor_vault_lamports: u64,
    pub gor_vault_rent: u64,
    pub principal_gor: u64,
    pub unclaimed_fees: u64,
    pub cumulative_fees_accrued: u64,
    pub cumulative_fees_claimed: u64,
    pub accounted_token_inventory: u64,
    pub unaccounted_token_surplus: u64,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Sale plan is not settlement: authenticate live accounts, execute payments and atomically commit matching Coordinator/Engine ownership"]
pub struct OwnershipSalePlan {
    terms: SaleTerms,
    buyer: Pubkey,
    sale_fee_recipient: Pubkey,
    sale_fee: u64,
    before: SaleBalances,
    after: SaleBalances,
    ownership_after: SovereignOwnership,
}

impl OwnershipSalePlan {
    pub fn terms(&self) -> &SaleTerms {
        &self.terms
    }
    pub fn buyer(&self) -> Pubkey {
        self.buyer
    }
    pub fn sale_fee_recipient(&self) -> Pubkey {
        self.sale_fee_recipient
    }
    pub fn sale_fee(&self) -> u64 {
        self.sale_fee
    }
    pub fn seller_sale_proceeds(&self) -> u64 {
        self.terms.price_lamports - self.sale_fee
    }
    pub fn before(&self) -> &SaleBalances {
        &self.before
    }
    pub fn after(&self) -> &SaleBalances {
        &self.after
    }
    pub fn ownership_after(&self) -> &SovereignOwnership {
        &self.ownership_after
    }
    pub fn seller_fee_payout(&self) -> u64 {
        self.before.unclaimed_fees
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sale_fee_configuration_entry_emits_one_exact_event() {
        for initialization in [true, false] {
            for mode in ["success", "wallet_alias", "max_sequence"] {
                sale_fee_configuration_entry_case(initialization, mode);
            }
        }
        sale_fee_configuration_entry_case(true, "prefunded");
    }

    #[test]
    fn sale_fee_configuration_entry_rejects_requests_before_effects() {
        for initialization in [true, false] {
            for mode in [
                "context",
                "bad_wire",
                "frozen_wire",
                "sequence_overflow",
                "clock_error",
                "clock_drift",
                "protocol_read_borrow",
            ] {
                sale_fee_configuration_entry_case(initialization, mode);
            }
            let count = if initialization { 8 } else { 6 };
            for length in (0..count).chain(core::iter::once(count + 1)) {
                sale_fee_configuration_entry_case(
                    initialization,
                    &alloc::format!("count_{length}"),
                );
            }
            for role in 0..count {
                for change in ["signer", "writable", "executable"] {
                    sale_fee_configuration_entry_case(
                        initialization,
                        &alloc::format!("{change}_{role}"),
                    );
                }
            }
            for role in [0, 1, 2, count - 2, count - 1] {
                sale_fee_configuration_entry_case(initialization, &alloc::format!("key_{role}"));
            }
        }
        for mode in [
            "rent_error",
            "rent_tail",
            "occupied",
            "insufficient",
            "key_5",
        ] {
            sale_fee_configuration_entry_case(true, mode);
        }
        sale_fee_configuration_entry_case(false, "revision");
    }

    #[test]
    fn sale_fee_configuration_entry_stops_on_system_or_event_failure() {
        for step in 0..3 {
            for change in ["system_error", "system_tail"] {
                sale_fee_configuration_entry_case(true, &alloc::format!("{change}_{step}"));
            }
        }
        for initialization in [true, false] {
            sale_fee_configuration_entry_case(initialization, "event_error");
            for role in 0..if initialization { 8 } else { 6 } {
                sale_fee_configuration_entry_case(
                    initialization,
                    &alloc::format!("event_balance_{role}"),
                );
            }
            for role in [0, 1] {
                sale_fee_configuration_entry_case(
                    initialization,
                    &alloc::format!("event_data_{role}"),
                );
            }
        }
    }

    #[test]
    fn sale_fee_configuration_entry_propagates_borrow_failures() {
        for initialization in [true, false] {
            let count = if initialization { 8 } else { 6 };
            for role in 0..count {
                sale_fee_configuration_entry_case(
                    initialization,
                    &alloc::format!("pre_hold_lamports_{role}"),
                );
                sale_fee_configuration_entry_case(
                    initialization,
                    &alloc::format!("event_hold_lamports_{role}"),
                );
            }
            for role in 0..count {
                if role != count - 1 && !(initialization && role == 5) {
                    sale_fee_configuration_entry_case(
                        initialization,
                        &alloc::format!("pre_hold_data_{role}"),
                    );
                }
            }
        }
    }

    fn sale_fee_configuration_entry_case(initialization: bool, mode: &str) {
        use crate::RuntimeError;
        use solana_program_error::ProgramError;
        use sovereign_protocol_abi::{
            events::{OwnershipSaleFeeConfigInitializedV1, OwnershipSaleFeeRecipientUpdatedV1},
            instructions::{CoordinatorInstruction, CoordinatorOwnershipSaleFeeInstruction},
            pda::CoordinatorPda,
        };
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        with_sale_fee_accounts(None, |ids, original| {
            let draft = if initialization {
                CoordinatorOwnershipSaleFeeInstruction::InitializeOwnershipSaleFeeConfigV1 {}
            } else {
                CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                    expected_revision: if mode == "revision" { 99 } else { 0 },
                }
            };
            let mut wire = draft.encode().unwrap();
            if mode == "bad_wire" {
                wire[0] ^= 1;
            }
            if mode == "frozen_wire" {
                wire = CoordinatorInstruction::CancelAuthorityTransfer {}
                    .encode()
                    .unwrap();
            }
            let schema = draft.account_schema();
            let base_count = schema.declared.len() - 2;
            let roles = if initialization {
                alloc::vec![0, 1, 2, 4, 3]
            } else {
                alloc::vec![0, 1, 2, 4]
            };
            let mut keys: alloc::vec::Vec<_> =
                roles.iter().map(|role| *original[*role].key).collect();
            let mut owners: alloc::vec::Vec<_> =
                roles.iter().map(|role| *original[*role].owner).collect();
            let mut balances: alloc::vec::Vec<_> = roles
                .iter()
                .map(|role| original[*role].lamports())
                .collect();
            let mut storage: alloc::vec::Vec<_> = roles
                .iter()
                .map(|role| original[*role].try_borrow_data().unwrap().to_vec())
                .collect();
            let mut protocol =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &original[..2])
                    .unwrap()
                    .protocol;
            if mode == "max_sequence" {
                protocol.protocol_event_sequence = u64::MAX - 1;
            }
            if mode == "sequence_overflow" {
                protocol.protocol_event_sequence = u64::MAX;
            }
            storage[0] = sovereign_protocol_abi::encode_account(&protocol).unwrap();
            let rent = solana_sysvar::rent::Rent::default();
            let minimum = rent.minimum_balance(82).max(1);
            if initialization {
                if mode != "occupied" {
                    owners[1] = solana_system_interface::program::ID;
                    storage[1].clear();
                }
                balances[1] = if mode == "prefunded" { minimum + 99 } else { 0 };
                balances[3] = if mode == "insufficient" {
                    0
                } else {
                    10_000_000
                };
                keys.push(solana_system_interface::program::ID);
                owners.push(WRONG);
                balances.push(1);
                storage.push(alloc::vec![]);
            }
            let event_pda = CoordinatorPda::EventAuthority
                .derive(&ids.coordinator.to_bytes())
                .unwrap();
            keys.extend([Pubkey::new_from_array(event_pda.address), ids.coordinator]);
            owners.extend([solana_system_interface::program::ID, WRONG]);
            balances.extend([1, 1]);
            storage.extend([alloc::vec![], alloc::vec![]]);
            if mode == "wallet_alias" {
                if initialization {
                    keys[3] = keys[2];
                    keys[4] = keys[2];
                } else {
                    keys[3] = keys[2];
                }
            }
            let mut allocated_bytes = alloc::vec![0; 82];
            let mut allocated_lamports = 0;
            let allocated = AccountInfo::new(
                &keys[1],
                false,
                true,
                &mut allocated_lamports,
                &mut allocated_bytes,
                &owners[0],
                false,
                0,
            );
            let mut accounts: alloc::vec::Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut balances)
                .zip(&mut storage)
                .enumerate()
                .map(|(role, (((key, owner), lamports), bytes))| {
                    let spec = schema.declared[role];
                    AccountInfo::new(
                        key,
                        spec.privileges.signer,
                        spec.privileges.writable,
                        lamports,
                        bytes,
                        owner,
                        spec.executable
                            == sovereign_protocol_abi::account_metas::ExecutableRule::Program,
                        0,
                    )
                })
                .collect();
            if mode == "wallet_alias" {
                if initialization {
                    accounts[2] = accounts[3].clone();
                    accounts[4] = accounts[3].clone();
                } else {
                    accounts[3] = accounts[2].clone();
                }
            }
            let selected = mode
                .rsplit('_')
                .next()
                .and_then(|value| value.parse::<usize>().ok());
            if mode.starts_with("key_") {
                accounts[selected.unwrap()].key = &WRONG;
            }
            if mode.starts_with("signer_") {
                let role = selected.unwrap();
                accounts[role].is_signer = !accounts[role].is_signer;
            }
            if mode.starts_with("writable_") {
                let role = selected.unwrap();
                accounts[role].is_writable = !accounts[role].is_writable;
            }
            if mode.starts_with("executable_") {
                let role = selected.unwrap();
                accounts[role].executable = !accounts[role].executable;
            }
            if mode.starts_with("count_") {
                let count = selected.unwrap();
                if count < accounts.len() {
                    accounts.truncate(count);
                } else {
                    accounts.push(accounts[0].clone());
                }
            }
            let before = snapshot_sale_fee_initialization(&accounts).unwrap();
            let protected = accounts.clone();
            let held_account = accounts.get(selected.unwrap_or(0)).cloned();
            let held_data = if mode.starts_with("pre_hold_data_") {
                Some(
                    held_account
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
                    held_account
                        .as_ref()
                        .unwrap()
                        .try_borrow_mut_lamports()
                        .unwrap(),
                )
            } else {
                None
            };
            let protocol_account = accounts.first().cloned();
            let held_read = if mode == "protocol_read_borrow" {
                Some(
                    protocol_account
                        .as_ref()
                        .unwrap()
                        .try_borrow_data()
                        .unwrap(),
                )
            } else {
                None
            };
            let mut event_held = None;
            let mut clock_reads = 0;
            let mut rent_reads = 0;
            let mut system_calls = 0;
            let mut event_calls = 0;
            let mut emitted = None;
            let result = execute_ownership_sale_fee_configuration_with(
                if mode == "context" {
                    &ids.engine
                } else {
                    &ids.coordinator
                },
                ids,
                &mut accounts,
                &wire,
                (
                    || {
                        rent_reads += 1;
                        if mode == "rent_error" {
                            return Err(RuntimeError::Program(ProgramError::Custom(9301)));
                        }
                        if mode == "rent_tail" {
                            **protected[base_count].try_borrow_mut_lamports().unwrap() ^= 1;
                        }
                        Ok(rent.clone())
                    },
                    || {
                        clock_reads += 1;
                        if mode == "clock_error" {
                            return Err(RuntimeError::Program(ProgramError::Custom(9300)));
                        }
                        if mode == "clock_drift" {
                            **protected[1].try_borrow_mut_lamports().unwrap() ^= 1;
                        }
                        Ok(solana_sysvar::clock::Clock {
                            slot: 700,
                            unix_timestamp: -9,
                            ..Default::default()
                        })
                    },
                ),
                (
                    |instruction, infos, seeds| {
                        let step = system_calls;
                        system_calls += 1;
                        if mode.starts_with("system_error_") && selected == Some(step) {
                            return Err(ProgramError::Custom(9302));
                        }
                        let top_up = minimum.saturating_sub(before[1].lamports);
                        if top_up != 0 && step == 0 {
                            assert!(seeds.is_empty());
                            assert_eq!(
                                instruction,
                                &solana_system_interface::instruction::transfer(
                                    &keys[3], &keys[1], top_up
                                )
                            );
                            **infos[0].try_borrow_mut_lamports()? -= top_up;
                            **infos[1].try_borrow_mut_lamports()? += top_up;
                        } else {
                            assert_eq!(
                                Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                                keys[1]
                            );
                            if step == usize::from(top_up != 0) {
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::allocate(&keys[1], 82)
                                );
                                infos[0].data = allocated.data.clone();
                            } else {
                                assert_eq!(
                                    instruction,
                                    &solana_system_interface::instruction::assign(
                                        &keys[1],
                                        &ids.coordinator
                                    )
                                );
                                infos[0].owner = &owners[0];
                            }
                        }
                        if mode.starts_with("system_tail_") && selected == Some(step) {
                            **protected[base_count].try_borrow_mut_lamports()? ^= 1;
                        }
                        Ok(())
                    },
                    |instruction, infos, seeds| {
                        event_calls += 1;
                        assert_eq!(instruction.program_id, ids.coordinator);
                        assert_eq!(
                            instruction.accounts,
                            alloc::vec![solana_instruction::AccountMeta::new_readonly(
                                keys[base_count],
                                true
                            )]
                        );
                        assert_eq!(infos.len(), 2);
                        assert_eq!(infos[0].key, &keys[base_count]);
                        assert_eq!(infos[1].key, &ids.coordinator);
                        assert!(!infos[0].is_signer);
                        assert_eq!(
                            seeds,
                            &[&[b"__event_authority".as_slice(), &[event_pda.bump]][..]]
                        );
                        let mut signed = infos[0].clone();
                        signed.is_signer = true;
                        process_ownership_sale_fee_event_cpi(
                            &ids.coordinator,
                            &ids.coordinator,
                            &[signed],
                            &instruction.data,
                        )?;
                        let (header, recipient, revision, rate) = if initialization {
                            let event =
                                OwnershipSaleFeeConfigInitializedV1::decode_cpi(&instruction.data)
                                    .unwrap();
                            assert_eq!(event.configuration, keys[1].to_bytes());
                            assert_eq!(event.authority, protocol.authority);
                            assert_eq!(event.payer, keys[3].to_bytes());
                            assert_eq!(
                                event.funding_lamports,
                                minimum.saturating_sub(before[1].lamports)
                            );
                            assert_eq!(
                                event.configuration_lamports,
                                before[1].lamports.max(minimum)
                            );
                            (
                                event.header,
                                event.recipient,
                                event.revision,
                                event.sale_fee_bps,
                            )
                        } else {
                            let event =
                                OwnershipSaleFeeRecipientUpdatedV1::decode_cpi(&instruction.data)
                                    .unwrap();
                            assert_eq!(event.configuration, keys[1].to_bytes());
                            assert_eq!(event.authority, protocol.authority);
                            assert_eq!(event.previous_recipient, original[3].key.to_bytes());
                            assert_eq!(event.previous_revision, 0);
                            (
                                event.header,
                                event.recipient,
                                event.revision,
                                event.sale_fee_bps,
                            )
                        };
                        assert_eq!(
                            (
                                header.protocol_state,
                                header.sequence,
                                header.slot,
                                header.unix_timestamp
                            ),
                            (
                                keys[0].to_bytes(),
                                protocol.protocol_event_sequence + 1,
                                700,
                                -9
                            )
                        );
                        assert_eq!(
                            recipient,
                            keys[if initialization { 4 } else { 3 }].to_bytes()
                        );
                        assert_eq!(revision, u64::from(!initialization));
                        assert_eq!(rate, 100);
                        emitted = Some(instruction.data.clone());
                        if mode == "event_error" {
                            return Err(RuntimeError::Program(ProgramError::Custom(9303)));
                        }
                        if mode.starts_with("event_balance_") {
                            **protected[selected.unwrap()]
                                .try_borrow_mut_lamports()
                                .unwrap() ^= 1;
                        }
                        if mode.starts_with("event_data_") {
                            let account = if initialization && selected == Some(1) {
                                &allocated
                            } else {
                                &protected[selected.unwrap()]
                            };
                            account.try_borrow_mut_data().unwrap()[0] ^= 1;
                        }
                        if mode.starts_with("event_hold_lamports_") {
                            event_held = Some(
                                protected[selected.unwrap()]
                                    .try_borrow_mut_lamports()
                                    .unwrap(),
                            );
                        }
                        Ok(())
                    },
                ),
            );
            drop(event_held);
            drop(held_data);
            drop(held_lamports);
            drop(held_read);
            let success = ["success", "wallet_alias", "max_sequence", "prefunded"].contains(&mode);
            if !success {
                assert!(result.is_err(), "{initialization}:{mode}");
                if mode.starts_with("system_") {
                    assert_eq!(system_calls, selected.unwrap() + 1);
                    assert_eq!(event_calls, 0);
                } else if mode.starts_with("event_") {
                    assert_eq!(event_calls, 1);
                } else {
                    assert_eq!((system_calls, event_calls), (0, 0), "{mode}");
                    if mode == "clock_drift" {
                        **accounts[1].try_borrow_mut_lamports().unwrap() ^= 1;
                    }
                    if mode == "rent_tail" {
                        **accounts[base_count].try_borrow_mut_lamports().unwrap() ^= 1;
                    }
                    assert_eq!(
                        snapshot_sale_fee_initialization(&accounts).unwrap(),
                        before,
                        "{mode}"
                    );
                }
                if mode == "sequence_overflow" {
                    assert_eq!((clock_reads, rent_reads), (0, 0));
                }
                if mode == "event_error" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(9303)))
                    );
                    let current =
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .unwrap();
                    assert_eq!(
                        current.protocol.protocol_event_sequence,
                        protocol.protocol_event_sequence + 1
                    );
                    assert_eq!(current.record.revision, u64::from(!initialization));
                }
                return;
            }
            let completed = result.unwrap();
            assert_eq!(
                (clock_reads, rent_reads, event_calls),
                (1, usize::from(initialization), 1)
            );
            assert_eq!(
                system_calls,
                if initialization {
                    if mode == "prefunded" {
                        2
                    } else {
                        3
                    }
                } else {
                    0
                }
            );
            assert_eq!(completed.event().encode_cpi().unwrap(), emitted.unwrap());
            protocol.protocol_event_sequence += 1;
            assert_eq!(
                &**accounts[0].try_borrow_data().unwrap(),
                sovereign_protocol_abi::encode_account(&protocol)
                    .unwrap()
                    .as_slice()
            );
            completed
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .unwrap();
            for (role, account) in accounts.iter().enumerate() {
                let top_up = if initialization {
                    minimum.saturating_sub(before[1].lamports)
                } else {
                    0
                };
                let balance = if initialization && role == 1 {
                    before[role].lamports + top_up
                } else if initialization && *account.key == keys[3] {
                    before[role].lamports - top_up
                } else {
                    before[role].lamports
                };
                assert_eq!(account.lamports(), balance);
                if role > 1 {
                    if let Some(bytes) = &before[role].data {
                        assert_eq!(&**account.try_borrow_data().unwrap(), bytes.as_slice());
                    }
                }
                **account.try_borrow_mut_lamports().unwrap() ^= 1;
                assert!(completed
                    .verify_current_accounts(&ids.coordinator, ids, &accounts)
                    .is_err());
                **account.try_borrow_mut_lamports().unwrap() ^= 1;
            }
            completed
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .unwrap();
        });
    }

    fn with_sale_fee_event_receiver(
        test: impl for<'info> FnOnce(&Pubkey, &AccountInfo<'info>, &[alloc::vec::Vec<u8>; 2]),
    ) {
        use sovereign_protocol_abi::{
            events::{
                OwnershipSaleFeeConfigInitializedV1, OwnershipSaleFeeRecipientUpdatedV1,
                ProtocolEventHeader,
            },
            pda::{CoordinatorPda, OwnershipPda},
        };
        let coordinator = Pubkey::new_from_array([71; 32]);
        let event_pda = CoordinatorPda::EventAuthority
            .derive(&coordinator.to_bytes())
            .unwrap();
        let key = Pubkey::new_from_array(event_pda.address);
        let mut lamports = 1;
        let mut storage = [];
        let authority = AccountInfo::new(
            &key,
            true,
            false,
            &mut lamports,
            &mut storage,
            &solana_system_interface::program::ID,
            false,
            0,
        );
        let header = ProtocolEventHeader {
            event_version: 2,
            protocol_state: CoordinatorPda::ProtocolState
                .derive(&coordinator.to_bytes())
                .unwrap()
                .address,
            sequence: 1,
            slot: 42,
            unix_timestamp: 99,
        };
        let configuration = OwnershipPda::SaleFeeConfig
            .derive(&coordinator.to_bytes())
            .unwrap()
            .address;
        let payloads = [
            OwnershipSaleFeeConfigInitializedV1 {
                header: header.clone(),
                configuration,
                authority: [33; 32],
                payer: [44; 32],
                recipient: [55; 32],
                revision: 0,
                funding_lamports: 17,
                configuration_lamports: 20_000,
                sale_fee_bps: 100,
            }
            .encode_cpi()
            .unwrap(),
            OwnershipSaleFeeRecipientUpdatedV1 {
                header,
                configuration,
                authority: [33; 32],
                previous_recipient: [55; 32],
                recipient: [66; 32],
                previous_revision: 0,
                revision: 1,
                sale_fee_bps: 100,
            }
            .encode_cpi()
            .unwrap(),
        ];
        test(&coordinator, &authority, &payloads);
    }

    #[test]
    fn ownership_sale_fee_event_receiver_requires_canonical_signed_authority() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        with_sale_fee_event_receiver(|coordinator, authority, payloads| {
            for data in payloads {
                let accounts = core::slice::from_ref(authority);
                assert_eq!(
                    process_ownership_sale_fee_event_cpi(coordinator, coordinator, accounts, data),
                    Ok(())
                );
                assert!(
                    process_ownership_sale_fee_event_cpi(&WRONG, coordinator, accounts, data)
                        .is_err()
                );
                assert!(
                    process_ownership_sale_fee_event_cpi(coordinator, &WRONG, accounts, data)
                        .is_err()
                );
                assert!(
                    process_ownership_sale_fee_event_cpi(coordinator, coordinator, &[], data)
                        .is_err()
                );
                assert!(process_ownership_sale_fee_event_cpi(
                    coordinator,
                    coordinator,
                    &[authority.clone(), authority.clone()],
                    data
                )
                .is_err());
                for change in 0..4 {
                    let mut changed = authority.clone();
                    match change {
                        0 => changed.key = &WRONG,
                        1 => changed.is_signer = false,
                        2 => changed.is_writable = true,
                        _ => changed.executable = true,
                    }
                    assert!(process_ownership_sale_fee_event_cpi(
                        coordinator,
                        coordinator,
                        &[changed],
                        data
                    )
                    .is_err());
                }
            }
            assert_eq!(authority.lamports(), 1);
            assert!(authority.try_borrow_data().unwrap().is_empty());
        });
    }

    #[test]
    fn ownership_sale_fee_event_receiver_rejects_malformed_and_foreign_events() {
        with_sale_fee_event_receiver(|coordinator, authority, payloads| {
            let accounts = core::slice::from_ref(authority);
            for data in payloads {
                for length in 0..data.len() {
                    assert!(process_ownership_sale_fee_event_cpi(
                        coordinator,
                        coordinator,
                        accounts,
                        &data[..length]
                    )
                    .is_err());
                }
                for offset in 0..17 {
                    let mut changed = data.clone();
                    changed[offset] ^= 1;
                    assert!(process_ownership_sale_fee_event_cpi(
                        coordinator,
                        coordinator,
                        accounts,
                        &changed
                    )
                    .is_err());
                }
                let mut trailing = data.clone();
                trailing.push(0);
                assert!(process_ownership_sale_fee_event_cpi(
                    coordinator,
                    coordinator,
                    accounts,
                    &trailing
                )
                .is_err());
                assert!(process_ownership_sale_fee_event_cpi(
                    coordinator,
                    coordinator,
                    accounts,
                    &data[8..]
                )
                .is_err());
            }
            let mut frozen = sovereign_protocol_abi::events::EVENT_CPI_PREFIX.to_vec();
            frozen.extend_from_slice(&sovereign_protocol_abi::discriminator(
                "event",
                "ProtocolInitialized",
            ));
            frozen.push(1);
            frozen.extend_from_slice(&[0; 249]);
            assert!(
                sovereign_protocol_abi::events::ProtocolInitialized::decode_cpi(&frozen).is_ok()
            );
            assert!(process_ownership_sale_fee_event_cpi(
                coordinator,
                coordinator,
                accounts,
                &frozen
            )
            .is_err());
        });
    }

    fn with_sale_fee_accounts(
        truncate: Option<(usize, usize)>,
        test: impl for<'info> FnOnce(&crate::dispatch::ProgramIds, &mut [AccountInfo<'info>]),
    ) {
        use sovereign_protocol_abi::{
            accounts::{OwnershipSaleFeeConfigV1, ProtocolState},
            encode_account,
            pda::{CoordinatorPda, OwnershipPda},
        };
        let ids = crate::dispatch::ProgramIds {
            coordinator: Pubkey::new_from_array([71; 32]),
            engine: Pubkey::new_from_array([72; 32]),
        };
        let protocol_pda = CoordinatorPda::ProtocolState
            .derive(&ids.coordinator.to_bytes())
            .unwrap();
        let config_pda = OwnershipPda::SaleFeeConfig
            .derive(&ids.coordinator.to_bytes())
            .unwrap();
        let keys = [
            Pubkey::new_from_array(protocol_pda.address),
            Pubkey::new_from_array(config_pda.address),
            Pubkey::new_from_array([33; 32]),
            Pubkey::new_from_array([44; 32]),
            Pubkey::new_from_array([55; 32]),
        ];
        let protocol = ProtocolState {
            account_version: 1,
            bump: protocol_pda.bump,
            globally_paused: false,
            allowed_token_programs: 3,
            allowed_extension_count: 0,
            authority: keys[2].to_bytes(),
            pending_authority: [0; 32],
            treasury: [6; 32],
            authorized_trader: [7; 32],
            authority_transfer_nonce: 0,
            authority_proposed_at: 0,
            authority_expires_at: 0,
            sovereign_counter: 0,
            creation_fee_lamports: 0,
            min_base_price: 1,
            max_base_price: u64::MAX,
            max_swap_fee_bps: 2000,
            token_policy_version: 1,
            allowed_extension_ids: [0; 32],
            protocol_event_sequence: 0,
        };
        let record = OwnershipSaleFeeConfigV1 {
            account_version: 1,
            bump: config_pda.bump,
            protocol: protocol_pda.address,
            recipient: keys[3].to_bytes(),
            revision: 0,
        };
        let mut storage = [
            encode_account(&protocol).unwrap(),
            encode_account(&record).unwrap(),
            alloc::vec![],
            alloc::vec![],
            alloc::vec![],
        ];
        if let Some((role, length)) = truncate {
            storage[role].truncate(length);
        }
        let owners = [
            ids.coordinator,
            ids.coordinator,
            solana_system_interface::program::ID,
            solana_system_interface::program::ID,
            solana_system_interface::program::ID,
        ];
        let mut lamports = [42_000; 5];
        let mut accounts: alloc::vec::Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut lamports)
            .zip(&mut storage)
            .enumerate()
            .map(|(role, (((key, owner), balance), data))| {
                AccountInfo::new(key, role >= 2, true, balance, data, owner, false, 0)
            })
            .collect();
        test(&ids, &mut accounts);
    }

    #[test]
    fn ownership_sale_fee_initialization_funds_allocates_and_installs_once() {
        for mode in [
            "success",
            "partial",
            "prefunded",
            "zero_rent",
            "payer_authority",
            "payer_recipient",
            "authority_recipient",
            "all_wallets",
        ] {
            sale_fee_initialization_case(mode);
        }
    }

    #[test]
    fn ownership_sale_fee_initialization_rejects_invalid_preflight_without_cpi() {
        for mode in [
            "pre_context",
            "pre_ids",
            "pre_authority",
            "pre_unsigned",
            "pre_payer_unsigned",
            "pre_readonly",
            "pre_payer_readonly",
            "pre_occupied",
            "pre_owner",
            "pre_target_key",
            "pre_recipient_owner",
            "pre_recipient_data",
            "pre_recipient_zero",
            "pre_system_key",
            "pre_system_executable",
            "pre_system_writable",
            "pre_alias",
            "pre_insufficient",
            "rent_error",
            "rent_drift",
        ] {
            sale_fee_initialization_case(mode);
        }
        for count in [0, 1, 2, 3, 4, 5, 7] {
            sale_fee_initialization_case(&alloc::format!("count_{count}"));
        }
    }

    #[test]
    fn ownership_sale_fee_initialization_rejects_bad_cpi_effects_and_drift() {
        for step in 0..3 {
            for fault in [
                "error",
                "error_after",
                "noop",
                "identity",
                "owner",
                "signer",
                "writable",
                "executable",
                "system_identity",
                "system_owner",
                "system_writable",
                "system_executable",
                "borrow",
            ] {
                sale_fee_initialization_case(&alloc::format!("{fault}_{step}"));
            }
        }
        for step in 1..3 {
            for fault in ["size", "dirty"] {
                sale_fee_initialization_case(&alloc::format!("{fault}_{step}"));
            }
        }
        for role in 0..6 {
            sale_fee_initialization_case(&alloc::format!("post_balance_{role}"));
        }
        sale_fee_initialization_case("post_protocol");
        sale_fee_initialization_case("held_install");
    }

    #[test]
    fn ownership_sale_fee_initialization_propagates_preflight_borrows() {
        for role in 0..6 {
            sale_fee_initialization_case(&alloc::format!("hold_lamports_{role}"));
        }
        for role in 0..5 {
            sale_fee_initialization_case(&alloc::format!("hold_data_{role}"));
        }
    }

    fn sale_fee_initialization_case(mode: &str) {
        use crate::RuntimeError;
        use solana_program_error::ProgramError;
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        with_sale_fee_accounts(None, |ids, original| {
            let mut rent = solana_sysvar::rent::Rent::default();
            if mode == "zero_rent" {
                rent.lamports_per_byte_year = 0;
                rent.exemption_threshold = 0.0;
            }
            let minimum = rent.minimum_balance(82).max(1);
            let mut keys = [
                *original[0].key,
                *original[1].key,
                *original[2].key,
                *original[4].key,
                *original[3].key,
                solana_system_interface::program::ID,
            ];
            if mode == "payer_authority" || mode == "all_wallets" {
                keys[3] = keys[2];
            }
            if mode == "payer_recipient" || mode == "all_wallets" {
                keys[4] = keys[3];
            }
            if mode == "authority_recipient" {
                keys[4] = keys[2];
            }
            let owners = [
                ids.coordinator,
                solana_system_interface::program::ID,
                solana_system_interface::program::ID,
                solana_system_interface::program::ID,
                solana_system_interface::program::ID,
                WRONG,
            ];
            let prefunded = match mode {
                "partial" => minimum / 2,
                "prefunded" => u64::MAX,
                _ => 0,
            };
            let mut balances = [42_000, prefunded, 42_000, 10_000_000, 42_000, 1];
            if mode == "pre_insufficient" {
                balances[3] = minimum - 1;
            }
            if mode == "prefunded" {
                balances[3] = 0;
            }
            let mut storage = [
                original[0].try_borrow_data().unwrap().to_vec(),
                alloc::vec![],
                alloc::vec![],
                alloc::vec![],
                alloc::vec![],
                alloc::vec![],
            ];
            let mut allocated_bytes = alloc::vec![0; 82];
            let mut short_bytes = alloc::vec![0; 81];
            let mut allocated_balance = 0;
            let mut short_balance = 0;
            let allocated = AccountInfo::new(
                &keys[1],
                false,
                true,
                &mut allocated_balance,
                &mut allocated_bytes,
                &owners[0],
                false,
                0,
            );
            let short = AccountInfo::new(
                &keys[1],
                false,
                true,
                &mut short_balance,
                &mut short_bytes,
                &owners[0],
                false,
                0,
            );
            let mut accounts: alloc::vec::Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut balances)
                .zip(&mut storage)
                .enumerate()
                .map(|(role, (((key, owner), balance), data))| {
                    AccountInfo::new(
                        key,
                        role == 2 || role == 3,
                        role == 1 || role == 3,
                        balance,
                        data,
                        owner,
                        role == 5,
                        0,
                    )
                })
                .collect();
            if keys[2] == keys[3] {
                accounts[2] = accounts[3].clone();
            }
            if keys[4] == keys[3] {
                accounts[4] = accounts[3].clone();
            } else if keys[4] == keys[2] {
                accounts[4] = accounts[2].clone();
            }
            match mode {
                "pre_authority" => accounts[2].key = &WRONG,
                "pre_unsigned" => accounts[2].is_signer = false,
                "pre_payer_unsigned" => accounts[3].is_signer = false,
                "pre_readonly" => accounts[1].is_writable = false,
                "pre_payer_readonly" => accounts[3].is_writable = false,
                "pre_occupied" => accounts[1].data = allocated.data.clone(),
                "pre_owner" => accounts[1].owner = &WRONG,
                "pre_target_key" => accounts[1].key = &WRONG,
                "pre_recipient_owner" => accounts[4].owner = &WRONG,
                "pre_recipient_data" => accounts[4].data = short.data.clone(),
                "pre_recipient_zero" => accounts[4].key = &solana_system_interface::program::ID,
                "pre_system_key" => accounts[5].key = &WRONG,
                "pre_system_executable" => accounts[5].executable = false,
                "pre_system_writable" => accounts[5].is_writable = true,
                "pre_alias" => accounts[3] = accounts[1].clone(),
                _ => (),
            }
            if let Some(count) = mode
                .strip_prefix("count_")
                .map(|value| value.parse::<usize>().unwrap())
            {
                if count < 6 {
                    accounts.truncate(count);
                } else {
                    accounts.push(accounts[0].clone());
                }
            }
            let before = snapshot_sale_fee_initialization(&accounts).unwrap();
            let protected = accounts.clone();
            let selected = mode
                .rsplit('_')
                .next()
                .and_then(|value| value.parse::<usize>().ok());
            let held_account = accounts.get(selected.unwrap_or(0)).cloned();
            let held_data = if mode.starts_with("hold_data_") {
                Some(
                    held_account
                        .as_ref()
                        .unwrap()
                        .try_borrow_mut_data()
                        .unwrap(),
                )
            } else {
                None
            };
            let held_lamports = if mode.starts_with("hold_lamports_") {
                Some(
                    held_account
                        .as_ref()
                        .unwrap()
                        .try_borrow_mut_lamports()
                        .unwrap(),
                )
            } else {
                None
            };
            let mut held_after = None;
            let mut held_install = None;
            let mut calls = 0;
            let mut rent_reads = 0;
            let mut used_ids = *ids;
            if mode == "pre_ids" {
                used_ids.engine = ids.coordinator;
            }
            let top_up = minimum.saturating_sub(prefunded);
            let result = initialize_ownership_sale_fee_config_with(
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
                        return Err(RuntimeError::Program(ProgramError::Custom(9201)));
                    }
                    if mode == "rent_drift" {
                        **protected[0].try_borrow_mut_lamports().unwrap() ^= 1;
                    }
                    Ok(rent.clone())
                },
                |instruction, infos, seeds| {
                    let step = calls;
                    calls += 1;
                    let transfer = top_up > 0 && step == 0;
                    let allocate = step == usize::from(top_up > 0);
                    assert_eq!(instruction.program_id, solana_system_interface::program::ID);
                    if transfer {
                        assert!(seeds.is_empty());
                        assert_eq!(infos.len(), 3);
                        assert_eq!(
                            (infos[0].key, infos[1].key, infos[2].key),
                            (&keys[3], &keys[1], &keys[5])
                        );
                        assert_eq!(
                            instruction,
                            &solana_system_interface::instruction::transfer(
                                &keys[3], &keys[1], top_up
                            )
                        );
                    } else {
                        assert_eq!(infos.len(), 2);
                        assert_eq!((infos[0].key, infos[1].key), (&keys[1], &keys[5]));
                        let canonical = sovereign_protocol_abi::pda::OwnershipPda::SaleFeeConfig
                            .derive(&ids.coordinator.to_bytes())
                            .unwrap();
                        assert_eq!(
                            seeds,
                            &[&[b"ownership_sale_fee_v1".as_slice(), &[canonical.bump]][..]]
                        );
                        assert_eq!(
                            Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                            keys[1]
                        );
                        assert_eq!(
                            instruction,
                            &if allocate {
                                solana_system_interface::instruction::allocate(&keys[1], 82)
                            } else {
                                solana_system_interface::instruction::assign(
                                    &keys[1],
                                    &ids.coordinator,
                                )
                            }
                        );
                    }
                    let injected = selected == Some(step) && !mode.starts_with("post_");
                    if injected && mode.starts_with("error_") && !mode.starts_with("error_after_") {
                        return Err(ProgramError::Custom(9202));
                    }
                    if injected && mode.starts_with("noop_") {
                        return Ok(());
                    }
                    if transfer {
                        **infos[0].try_borrow_mut_lamports()? -= top_up;
                        **infos[1].try_borrow_mut_lamports()? += top_up;
                    } else if allocate {
                        infos[0].data = allocated.data.clone();
                    } else {
                        infos[0].owner = &owners[0];
                    }
                    if injected {
                        if mode.starts_with("error_after_") {
                            return Err(ProgramError::Custom(9202));
                        }
                        if mode.starts_with("identity_") {
                            infos[0].key = &WRONG;
                        }
                        if mode.starts_with("owner_") {
                            infos[0].owner = &WRONG;
                        }
                        if mode.starts_with("signer_") {
                            infos[0].is_signer = !infos[0].is_signer;
                        }
                        if mode.starts_with("writable_") {
                            infos[0].is_writable = !infos[0].is_writable;
                        }
                        if mode.starts_with("executable_") {
                            infos[0].executable = !infos[0].executable;
                        }
                        if mode.starts_with("size_") {
                            infos[0].data = short.data.clone();
                        }
                        if mode.starts_with("dirty_") {
                            infos[0].try_borrow_mut_data()?[0] = 1;
                        }
                        let system = infos.len() - 1;
                        if mode.starts_with("system_identity_") {
                            infos[system].key = &WRONG;
                        }
                        if mode.starts_with("system_owner_") {
                            infos[system].owner = &owners[0];
                        }
                        if mode.starts_with("system_writable_") {
                            infos[system].is_writable = true;
                        }
                        if mode.starts_with("system_executable_") {
                            infos[system].executable = false;
                        }
                        if mode.starts_with("borrow_") {
                            held_after = Some(if transfer {
                                protected[1].try_borrow_mut_data()?
                            } else {
                                allocated.try_borrow_mut_data()?
                            });
                        }
                    }
                    if step == 0 && mode.starts_with("post_balance_") {
                        **protected[selected.unwrap()].try_borrow_mut_lamports()? ^= 1;
                    }
                    if step == 0 && mode == "post_protocol" {
                        protected[0].try_borrow_mut_data()?[0] ^= 1;
                    }
                    if !transfer && !allocate && mode == "held_install" {
                        held_install = Some(allocated.try_borrow_data()?);
                    }
                    Ok(())
                },
            );
            drop(held_after);
            drop(held_install);
            drop(held_data);
            drop(held_lamports);
            if mode.starts_with("pre_")
                || mode.starts_with("hold_")
                || mode.starts_with("count_")
                || mode.starts_with("rent_")
            {
                assert!(result.is_err(), "{mode}");
                assert_eq!(calls, 0, "{mode}");
                if mode == "rent_drift" {
                    **accounts[0].try_borrow_mut_lamports().unwrap() ^= 1;
                }
                assert_eq!(
                    snapshot_sale_fee_initialization(&accounts).unwrap(),
                    before,
                    "{mode}"
                );
                return;
            }
            let success = [
                "success",
                "partial",
                "prefunded",
                "zero_rent",
                "payer_authority",
                "payer_recipient",
                "authority_recipient",
                "all_wallets",
            ]
            .contains(&mode);
            if !success {
                assert!(result.is_err(), "{mode}");
                assert_eq!(
                    calls,
                    if mode.starts_with("post_") {
                        1
                    } else if mode == "held_install" {
                        3
                    } else {
                        selected.unwrap() + 1
                    },
                    "{mode}"
                );
                if mode.starts_with("error_") {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::Custom(9202)))
                    );
                }
                if mode.starts_with("borrow_") || mode == "held_install" {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                }
                if mode == "error_after_0" {
                    assert_eq!(accounts[1].lamports(), minimum);
                }
                return;
            }
            let receipt = result.unwrap();
            assert_eq!((calls, rent_reads), (2 + usize::from(top_up > 0), 1));
            assert_eq!(receipt.funding_lamports(), top_up);
            assert_eq!(receipt.binding().record().revision, 0);
            assert_eq!(receipt.binding().record().recipient, keys[4].to_bytes());
            receipt
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .unwrap();
            for (role, account) in accounts.iter().enumerate() {
                let expected_lamports = if role == 1 {
                    prefunded + top_up
                } else if *account.key == keys[3] {
                    before[role].lamports - top_up
                } else {
                    before[role].lamports
                };
                assert_eq!(account.lamports(), expected_lamports);
                if role == 1 {
                    assert_eq!(account.owner, &ids.coordinator);
                    assert_eq!(
                        &**account.try_borrow_data().unwrap(),
                        sovereign_protocol_abi::encode_account(receipt.binding().record())
                            .unwrap()
                            .as_slice()
                    );
                } else {
                    assert_eq!(*account.owner, before[role].owner);
                    if let Some(data) = &before[role].data {
                        assert_eq!(&**account.try_borrow_data().unwrap(), data.as_slice());
                    }
                }
            }
            let installed = snapshot_sale_fee_initialization(&accounts).unwrap();
            assert!(initialize_ownership_sale_fee_config_with(
                &ids.coordinator,
                ids,
                &mut accounts,
                || panic!("reinitialization must fail before Rent"),
                |_, _, _| panic!("reinitialization must not invoke")
            )
            .is_err());
            assert_eq!(
                snapshot_sale_fee_initialization(&accounts).unwrap(),
                installed
            );
            for role in 0..6 {
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
                assert!(receipt
                    .verify_current_accounts(&ids.coordinator, ids, &accounts)
                    .is_err());
                **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1;
            }
            let loaded =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let update_accounts = [
                accounts[0].clone(),
                accounts[1].clone(),
                accounts[2].clone(),
                accounts[2].clone(),
            ];
            let updated = loaded
                .update_recipient_checked(&ids.coordinator, ids, &update_accounts, 0)
                .unwrap();
            assert_eq!(updated.binding().record().revision, 1);
            assert_eq!(updated.binding().record().recipient, keys[2].to_bytes());
            assert!(receipt
                .verify_current_accounts(&ids.coordinator, ids, &accounts)
                .is_err());
        });
    }

    #[test]
    fn ownership_sale_fee_binding_authenticates_live_authority_without_writes() {
        with_sale_fee_accounts(None, |ids, accounts| {
            let before: alloc::vec::Vec<_> = accounts
                .iter()
                .map(|account| {
                    (
                        account.lamports(),
                        account.try_borrow_data().unwrap().to_vec(),
                    )
                })
                .collect();
            let loaded =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            assert_eq!(loaded.record().recipient, accounts[3].key.to_bytes());
            assert_eq!(loaded.protocol_authority(), *accounts[2].key);
            loaded
                .authenticate_protocol_authority(
                    &accounts[2],
                    &ids.coordinator,
                    ids,
                    &accounts[..2],
                )
                .unwrap();
            assert!(loaded
                .authenticate_protocol_authority(
                    &accounts[3],
                    &ids.coordinator,
                    ids,
                    &accounts[..2]
                )
                .is_err());
            let mut unsigned = accounts[2].clone();
            unsigned.is_signer = false;
            assert_eq!(
                loaded.authenticate_protocol_authority(
                    &unsigned,
                    &ids.coordinator,
                    ids,
                    &accounts[..2]
                ),
                Err(crate::RuntimeError::Program(
                    solana_program_error::ProgramError::MissingRequiredSignature
                ))
            );
            let mut config = loaded
                .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                .unwrap();
            let mut ownership = state(&accounts[2]);
            ownership.lock_closure(&accounts[2]).unwrap();
            let offer = ownership
                .offer_sale(&accounts[2], 200, 100, 0, None)
                .unwrap();
            let plan = ownership
                .plan_sale(&accounts[4], &offer, 1, balances(), &config)
                .unwrap();
            assert_eq!(plan.sale_fee_recipient(), *accounts[3].key);
            assert_eq!(plan.sale_fee(), 2);
            assert!(config
                .set_recipient(&accounts[4], *accounts[4].key)
                .is_err());
            config
                .set_recipient(&accounts[2], *accounts[4].key)
                .unwrap();
            loaded
                .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                .unwrap();
            let after: alloc::vec::Vec<_> = accounts
                .iter()
                .map(|account| {
                    (
                        account.lamports(),
                        account.try_borrow_data().unwrap().to_vec(),
                    )
                })
                .collect();
            assert_eq!(before, after);
        });
    }

    #[test]
    fn ownership_sale_fee_update_writes_only_recipient_and_revision() {
        with_sale_fee_accounts(None, |ids, accounts| {
            let before: alloc::vec::Vec<_> = accounts
                .iter()
                .map(|account| {
                    (
                        account.lamports(),
                        account.try_borrow_data().unwrap().to_vec(),
                    )
                })
                .collect();
            let loaded =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let stale =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let mut expected = loaded.record().clone();
            expected.recipient = accounts[4].key.to_bytes();
            expected.revision = 1;
            let update_accounts = [
                accounts[0].clone(),
                accounts[1].clone(),
                accounts[2].clone(),
                accounts[4].clone(),
            ];
            let committed = loaded
                .update_recipient_checked(&ids.coordinator, ids, &update_accounts, 0)
                .unwrap();
            assert_eq!(committed.authority(), *accounts[2].key);
            assert_eq!(committed.previous_recipient(), *accounts[3].key);
            assert_eq!(committed.previous_revision(), 0);
            assert_eq!(committed.binding().record(), &expected);
            committed
                .binding()
                .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                .unwrap();
            assert!(stale
                .update_recipient_checked(&ids.coordinator, ids, &update_accounts, 0)
                .is_err());
            for (role, account) in accounts.iter().enumerate() {
                assert_eq!(account.lamports(), before[role].0);
                let expected_bytes = if role == 1 {
                    sovereign_protocol_abi::encode_account(&expected).unwrap()
                } else {
                    before[role].1.clone()
                };
                assert_eq!(
                    &**account.try_borrow_data().unwrap(),
                    expected_bytes.as_slice()
                );
            }
            let config = committed
                .binding()
                .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                .unwrap();
            assert_eq!(config.recipient(), *accounts[4].key);
            assert_eq!(OWNERSHIP_SALE_FEE_BPS, 100);
        });
    }

    fn sale_fee_update_snapshot(
        accounts: &[AccountInfo<'_>],
    ) -> alloc::vec::Vec<(u64, alloc::vec::Vec<u8>)> {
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
    fn ownership_sale_fee_update_rejects_invalid_requests_without_writes() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for mode in [
            "unsigned",
            "stranger",
            "readonly",
            "signed_config",
            "revision",
            "exhausted",
            "zero",
            "owner",
            "executable",
            "data",
            "protocol_recipient",
            "config_recipient",
            "context",
            "engine_ids",
        ] {
            with_sale_fee_accounts(None, |ids, accounts| {
                if mode == "exhausted" {
                    let loaded =
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .unwrap();
                    let mut record = loaded.record().clone();
                    record.revision = u64::MAX;
                    accounts[1]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&sovereign_protocol_abi::encode_account(&record).unwrap());
                }
                if mode == "readonly" {
                    accounts[1].is_writable = false;
                }
                if mode == "signed_config" {
                    accounts[1].is_signer = true;
                }
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                let mut update_accounts = [
                    accounts[0].clone(),
                    accounts[1].clone(),
                    accounts[2].clone(),
                    accounts[4].clone(),
                ];
                match mode {
                    "unsigned" => update_accounts[2].is_signer = false,
                    "stranger" => update_accounts[2] = accounts[3].clone(),
                    "zero" => update_accounts[3].key = &solana_system_interface::program::ID,
                    "owner" => update_accounts[3].owner = &WRONG,
                    "executable" => update_accounts[3].executable = true,
                    "data" => update_accounts[3].data = accounts[0].data.clone(),
                    "protocol_recipient" => update_accounts[3] = accounts[0].clone(),
                    "config_recipient" => update_accounts[3] = accounts[1].clone(),
                    _ => (),
                }
                let mut used_ids = *ids;
                if mode == "engine_ids" {
                    used_ids.engine = WRONG;
                }
                let before = sale_fee_update_snapshot(&update_accounts);
                let original = sale_fee_update_snapshot(accounts);
                let revision = match mode {
                    "exhausted" => u64::MAX,
                    "revision" => 1,
                    _ => 0,
                };
                let result = loaded.update_recipient_checked(
                    if mode == "context" {
                        &ids.engine
                    } else {
                        &ids.coordinator
                    },
                    &used_ids,
                    &update_accounts,
                    revision,
                );
                assert!(result.is_err(), "{mode}");
                if mode == "exhausted" {
                    assert_eq!(
                        result,
                        Err(crate::RuntimeError::Program(
                            solana_program_error::ProgramError::ArithmeticOverflow
                        ))
                    );
                }
                if mode == "unsigned" {
                    assert_eq!(
                        result,
                        Err(crate::RuntimeError::Program(
                            solana_program_error::ProgramError::MissingRequiredSignature
                        ))
                    );
                }
                assert_eq!(sale_fee_update_snapshot(&update_accounts), before, "{mode}");
                assert_eq!(sale_fee_update_snapshot(accounts), original, "{mode}");
            });
        }
        for count in [0, 1, 2, 3, 5] {
            with_sale_fee_accounts(None, |ids, accounts| {
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                let before = sale_fee_update_snapshot(accounts);
                assert!(loaded
                    .update_recipient_checked(&ids.coordinator, ids, &accounts[..count], 0)
                    .is_err());
                assert_eq!(sale_fee_update_snapshot(accounts), before);
            });
        }
    }

    #[test]
    fn ownership_sale_fee_update_rejects_stale_accounts_before_writing() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for role in 0..2 {
            for change in 0..7 {
                with_sale_fee_accounts(None, |ids, accounts| {
                    let loaded =
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .unwrap();
                    let mut update_accounts = [
                        accounts[0].clone(),
                        accounts[1].clone(),
                        accounts[2].clone(),
                        accounts[4].clone(),
                    ];
                    match change {
                        0 => update_accounts[role].key = &WRONG,
                        1 => update_accounts[role].owner = &WRONG,
                        2 => update_accounts[role].executable = true,
                        3 => update_accounts[role].is_signer = !update_accounts[role].is_signer,
                        4 => update_accounts[role].is_writable = !update_accounts[role].is_writable,
                        5 => **update_accounts[role].try_borrow_mut_lamports().unwrap() ^= 1,
                        _ => update_accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1,
                    }
                    let before = sale_fee_update_snapshot(accounts);
                    assert!(loaded
                        .update_recipient_checked(&ids.coordinator, ids, &update_accounts, 0)
                        .is_err());
                    assert_eq!(sale_fee_update_snapshot(accounts), before);
                });
            }
        }
    }

    #[test]
    fn ownership_sale_fee_update_propagates_borrows_without_partial_writes() {
        for mode in 0..6 {
            with_sale_fee_accounts(None, |ids, accounts| {
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                let update_accounts = [
                    accounts[0].clone(),
                    accounts[1].clone(),
                    accounts[2].clone(),
                    accounts[4].clone(),
                ];
                let before = sale_fee_update_snapshot(accounts);
                let role = match mode {
                    0 | 3 => 0,
                    1 | 4 | 5 => 1,
                    _ => 3,
                };
                let held_account = update_accounts[role].clone();
                let held_data = if mode < 3 {
                    Some(held_account.try_borrow_mut_data().unwrap())
                } else {
                    None
                };
                let held_lamports = if mode == 3 || mode == 4 {
                    Some(held_account.try_borrow_mut_lamports().unwrap())
                } else {
                    None
                };
                let held_read = if mode == 5 {
                    Some(held_account.try_borrow_data().unwrap())
                } else {
                    None
                };
                assert_eq!(
                    loaded.update_recipient_checked(&ids.coordinator, ids, &update_accounts, 0),
                    Err(crate::RuntimeError::Program(
                        solana_program_error::ProgramError::AccountBorrowFailed
                    ))
                );
                drop(held_data);
                drop(held_lamports);
                drop(held_read);
                assert_eq!(sale_fee_update_snapshot(accounts), before);
            });
        }
    }

    #[test]
    fn ownership_sale_fee_update_supports_authority_wallet_and_repeated_updates() {
        with_sale_fee_accounts(None, |ids, accounts| {
            for (revision, recipient_role) in [2, 2, 3, 4].into_iter().enumerate() {
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                let previous_recipient = Pubkey::new_from_array(loaded.record().recipient);
                let mut authority = accounts[2].clone();
                authority.is_writable = false;
                let mut recipient = accounts[recipient_role].clone();
                recipient.is_writable = false;
                recipient.is_signer = recipient_role == 2;
                let update_accounts = [
                    accounts[0].clone(),
                    accounts[1].clone(),
                    authority,
                    recipient,
                ];
                let before = sale_fee_update_snapshot(accounts);
                let committed = loaded
                    .update_recipient_checked(
                        &ids.coordinator,
                        ids,
                        &update_accounts,
                        revision as u64,
                    )
                    .unwrap();
                assert_eq!(committed.previous_recipient(), previous_recipient);
                assert_eq!(committed.previous_revision(), revision as u64);
                assert_eq!(committed.binding().record().revision, revision as u64 + 1);
                assert_eq!(
                    committed.binding().record().recipient,
                    accounts[recipient_role].key.to_bytes()
                );
                committed
                    .binding()
                    .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                    .unwrap();
                for (role, account) in accounts.iter().enumerate() {
                    assert_eq!(account.lamports(), before[role].0);
                    if role != 1 {
                        assert_eq!(
                            &**account.try_borrow_data().unwrap(),
                            before[role].1.as_slice()
                        );
                    }
                }
                accounts[1].try_borrow_mut_data().unwrap()[74] ^= 1;
                assert!(committed
                    .binding()
                    .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                    .is_err());
                accounts[1].try_borrow_mut_data().unwrap()[74] ^= 1;
                committed
                    .binding()
                    .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                    .unwrap();
            }
        });
    }

    #[test]
    fn ownership_sale_fee_update_uses_rotated_not_former_or_pending_authority() {
        with_sale_fee_accounts(None, |ids, accounts| {
            let original =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let mut protocol = original.protocol.clone();
            protocol.pending_authority = accounts[4].key.to_bytes();
            accounts[0]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&sovereign_protocol_abi::encode_account(&protocol).unwrap());
            let pending_accounts = [
                accounts[0].clone(),
                accounts[1].clone(),
                accounts[4].clone(),
                accounts[3].clone(),
            ];
            let pending =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let before = sale_fee_update_snapshot(accounts);
            assert!(pending
                .update_recipient_checked(&ids.coordinator, ids, &pending_accounts, 0)
                .is_err());
            assert_eq!(sale_fee_update_snapshot(accounts), before);
            protocol.authority = accounts[4].key.to_bytes();
            protocol.pending_authority = [0; 32];
            accounts[0]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&sovereign_protocol_abi::encode_account(&protocol).unwrap());
            let former_accounts = [
                accounts[0].clone(),
                accounts[1].clone(),
                accounts[2].clone(),
                accounts[3].clone(),
            ];
            let before = sale_fee_update_snapshot(accounts);
            assert!(original
                .update_recipient_checked(&ids.coordinator, ids, &former_accounts, 0)
                .is_err());
            let fresh =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            assert!(fresh
                .update_recipient_checked(&ids.coordinator, ids, &former_accounts, 0)
                .is_err());
            assert_eq!(sale_fee_update_snapshot(accounts), before);
            let fresh =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let committed = fresh
                .update_recipient_checked(&ids.coordinator, ids, &pending_accounts, 0)
                .unwrap();
            assert_eq!(committed.authority(), *accounts[4].key);
            assert_eq!(committed.binding().record().revision, 1);
            assert_eq!(
                &**accounts[0].try_borrow_data().unwrap(),
                before[0].1.as_slice()
            );
        });
    }

    #[test]
    fn ownership_sale_fee_binding_rejects_stale_state_and_follows_authority_rotation() {
        with_sale_fee_accounts(None, |ids, accounts| {
            let loaded =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            let mut protocol = loaded.protocol.clone();
            protocol.authority = accounts[4].key.to_bytes();
            accounts[0]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&sovereign_protocol_abi::encode_account(&protocol).unwrap());
            assert!(loaded
                .authenticate_protocol_authority(
                    &accounts[2],
                    &ids.coordinator,
                    ids,
                    &accounts[..2]
                )
                .is_err());
            assert!(loaded
                .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                .is_err());
            let current =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            assert!(current
                .authenticate_protocol_authority(
                    &accounts[2],
                    &ids.coordinator,
                    ids,
                    &accounts[..2]
                )
                .is_err());
            current
                .authenticate_protocol_authority(
                    &accounts[4],
                    &ids.coordinator,
                    ids,
                    &accounts[..2],
                )
                .unwrap();
            assert_eq!(loaded.record(), current.record());
            let mut config = current
                .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                .unwrap();
            assert!(config
                .set_recipient(&accounts[2], *accounts[2].key)
                .is_err());
            config
                .set_recipient(&accounts[4], *accounts[2].key)
                .unwrap();
        });
        for role in 0..2 {
            for change in 0..4 {
                with_sale_fee_accounts(None, |ids, accounts| {
                    let loaded =
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .unwrap();
                    match change {
                        0 => **accounts[role].try_borrow_mut_lamports().unwrap() ^= 1,
                        1 => accounts[role].is_signer = !accounts[role].is_signer,
                        2 => accounts[role].is_writable = !accounts[role].is_writable,
                        _ => {
                            let bytes = if role == 0 {
                                let mut protocol = loaded.protocol.clone();
                                protocol.sovereign_counter += 1;
                                sovereign_protocol_abi::encode_account(&protocol).unwrap()
                            } else {
                                let mut record = loaded.record().clone();
                                record.revision += 1;
                                sovereign_protocol_abi::encode_account(&record).unwrap()
                            };
                            accounts[role]
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(&bytes);
                        }
                    }
                    assert!(loaded
                        .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                        .is_err());
                    assert!(loaded
                        .authenticate_protocol_authority(
                            &accounts[2],
                            &ids.coordinator,
                            ids,
                            &accounts[..2]
                        )
                        .is_err());
                    assert!(loaded
                        .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                        .is_err());
                });
            }
        }
    }

    #[test]
    fn ownership_sale_fee_binding_rejects_bad_context_metadata_and_records() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        with_sale_fee_accounts(None, |ids, accounts| {
            let loaded =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
            for count in [0, 1, 3] {
                assert!(
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..count])
                        .is_err()
                );
            }
            assert!(load_ownership_sale_fee_config(&ids.engine, ids, &accounts[..2]).is_err());
            assert!(load_ownership_sale_fee_config(&WRONG, ids, &accounts[..2]).is_err());
            for (coordinator, engine) in [
                (Pubkey::default(), ids.engine),
                (ids.coordinator, Pubkey::default()),
                (ids.coordinator, ids.coordinator),
                (WRONG, ids.engine),
            ] {
                let changed = crate::dispatch::ProgramIds {
                    coordinator,
                    engine,
                };
                assert!(
                    load_ownership_sale_fee_config(&coordinator, &changed, &accounts[..2]).is_err()
                );
            }
            let changed = crate::dispatch::ProgramIds {
                coordinator: ids.coordinator,
                engine: WRONG,
            };
            assert!(loaded
                .verify_current_accounts(&ids.coordinator, &changed, &accounts[..2])
                .is_err());
            accounts[1] = accounts[0].clone();
            assert!(load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).is_err());
        });
        for role in 0..2 {
            for change in 0..6 {
                with_sale_fee_accounts(None, |ids, accounts| {
                    match change {
                        0 => accounts[role].key = &WRONG,
                        1 => accounts[role].owner = &WRONG,
                        2 => accounts[role].executable = true,
                        3 => accounts[role].try_borrow_mut_data().unwrap()[0] ^= 1,
                        4 => accounts[role].try_borrow_mut_data().unwrap()[8] ^= 1,
                        _ => accounts[role].try_borrow_mut_data().unwrap()[9] ^= 1,
                    }
                    assert!(
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .is_err(),
                        "{role}:{change}"
                    );
                });
            }
            for length in [0, 1, if role == 0 { 274 } else { 81 }] {
                with_sale_fee_accounts(Some((role, length)), |ids, accounts| {
                    assert!(
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .is_err()
                    );
                });
            }
        }
        for change in 0..4 {
            with_sale_fee_accounts(None, |ids, accounts| {
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                if change == 0 {
                    let mut protocol = loaded.protocol.clone();
                    protocol.authority = [0; 32];
                    accounts[0].try_borrow_mut_data().unwrap().copy_from_slice(
                        &sovereign_protocol_abi::encode_account(&protocol).unwrap(),
                    );
                } else {
                    let mut record = loaded.record().clone();
                    match change {
                        1 => record.protocol = WRONG.to_bytes(),
                        2 => record.recipient = accounts[1].key.to_bytes(),
                        _ => record.recipient = accounts[4].key.to_bytes(),
                    }
                    accounts[1]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&sovereign_protocol_abi::encode_account(&record).unwrap());
                }
                assert!(loaded
                    .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                    .is_err());
                if change < 3 {
                    assert!(
                        load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2])
                            .is_err()
                    );
                }
            });
        }
    }

    #[test]
    fn ownership_sale_fee_binding_propagates_held_account_borrows() {
        for role in 0..2 {
            with_sale_fee_accounts(None, |ids, accounts| {
                let loaded =
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]).unwrap();
                let account = accounts[role].clone();
                let held = account.try_borrow_mut_data().unwrap();
                assert_eq!(
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]),
                    Err(crate::RuntimeError::Program(
                        solana_program_error::ProgramError::AccountBorrowFailed
                    ))
                );
                assert!(loaded
                    .detached_model_checked(&ids.coordinator, ids, &accounts[..2])
                    .is_err());
                drop(held);
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    load_ownership_sale_fee_config(&ids.coordinator, ids, &accounts[..2]),
                    Err(crate::RuntimeError::Program(
                        solana_program_error::ProgramError::AccountBorrowFailed
                    ))
                );
                assert!(loaded
                    .authenticate_protocol_authority(
                        &accounts[2],
                        &ids.coordinator,
                        ids,
                        &accounts[..2]
                    )
                    .is_err());
                drop(held);
                loaded
                    .verify_current_accounts(&ids.coordinator, ids, &accounts[..2])
                    .unwrap();
            });
        }
    }

    fn market_fixture<Account: sovereign_protocol_abi::AccountLayout>(
        inventory_offset: usize,
        policy_offset: usize,
    ) -> Account {
        use sovereign_protocol_abi::{
            decode_account, discriminator, fee_policy::InventoryFeePolicyV1, AccountView,
        };
        let mut bytes = alloc::vec![0; Account::LEN];
        bytes[..8].copy_from_slice(&discriminator("account", Account::NAME));
        bytes[8] = Account::VERSION;
        bytes[inventory_offset..inventory_offset + 8].copy_from_slice(&10_000_u64.to_le_bytes());
        bytes[policy_offset..policy_offset + 100].copy_from_slice(
            &InventoryFeePolicyV1::creation_default(10_000)
                .unwrap()
                .encode()
                .unwrap(),
        );
        decode_account(
            AccountView {
                address: &[1; 32],
                owner: &[2; 32],
                data: &bytes,
            },
            &[1; 32],
            &[2; 32],
        )
        .unwrap()
    }

    fn ownership_accounts(
        creator: Pubkey,
        owner: Pubkey,
        locked: bool,
        test: impl FnOnce(&mut [AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        use sovereign_protocol_abi::{
            accounts::{
                EngineOwnershipV1, EnginePoolV2, OwnershipAuthorityV1, OwnershipOfferV1,
                SovereignOwnershipV1, SovereignV2,
            },
            encode_account,
            pda::{CoordinatorPda, EnginePda, OwnershipPda},
            primitives::OptionalPubkey,
        };
        let ids = crate::dispatch::ProgramIds {
            coordinator: Pubkey::new_from_array([31; 32]),
            engine: Pubkey::new_from_array([32; 32]),
        };
        let sovereign_pda = CoordinatorPda::Sovereign { sovereign_id: 123 }
            .derive(&ids.coordinator.to_bytes())
            .unwrap();
        let pool_pda = EnginePda::EnginePool {
            sovereign: &sovereign_pda.address,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let gor = EnginePda::GorVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let token = EnginePda::TokenVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let coordinator_pda = OwnershipPda::Coordinator {
            sovereign: &sovereign_pda.address,
        }
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
        let engine_pda = OwnershipPda::Engine {
            engine_pool: &pool_pda.address,
        }
        .derive(&ids.engine.to_bytes())
        .unwrap();
        let mut sovereign: SovereignV2 = market_fixture(648, 656);
        sovereign.bump = sovereign_pda.bump;
        sovereign.sovereign_id = 123;
        sovereign.creator = creator.to_bytes();
        sovereign.engine_pool = pool_pda.address;
        sovereign.engine_gor_vault = gor.address;
        sovereign.engine_token_vault = token.address;
        sovereign.token_mint = [55; 32];
        sovereign.token_program = sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM.to_bytes();
        sovereign.base_price = 100;
        let mut pool: EnginePoolV2 = market_fixture(270, 390);
        pool.bump = pool_pda.bump;
        pool.sovereign = sovereign_pda.address;
        pool.coordinator_program = ids.coordinator.to_bytes();
        pool.creator = creator.to_bytes();
        pool.gor_vault = gor.address;
        pool.gor_vault_bump = gor.bump;
        pool.token_vault = token.address;
        pool.token_mint = sovereign.token_mint;
        pool.token_program = sovereign.token_program;
        pool.base_price = sovereign.base_price;
        let authority = OwnershipAuthorityV1 {
            sovereign: sovereign_pda.address,
            engine_pool: pool_pda.address,
            original_creator: creator.to_bytes(),
            current_owner: owner.to_bytes(),
            permanently_locked: locked,
            ownership_revision: if locked { 2 } else { 0 },
        };
        let coordinator = SovereignOwnershipV1 {
            account_version: 1,
            bump: coordinator_pda.bump,
            authority: authority.clone(),
            sale_nonce: if locked { 3 } else { 0 },
            offer: OwnershipOfferV1 {
                active: locked,
                price_lamports: if locked { 99 } else { 0 },
                expires_at_slot: if locked { 1000 } else { 0 },
                designated_buyer: OptionalPubkey {
                    present: false,
                    key: [0; 32],
                },
            },
        };
        let engine = EngineOwnershipV1 {
            account_version: 1,
            bump: engine_pda.bump,
            authority,
        };
        let keys = [
            sovereign_pda.address,
            pool_pda.address,
            coordinator_pda.address,
            engine_pda.address,
        ]
        .map(Pubkey::new_from_array);
        let owners = [ids.coordinator, ids.engine, ids.coordinator, ids.engine];
        let mut bytes = [
            encode_account(&sovereign).unwrap(),
            encode_account(&pool).unwrap(),
            encode_account(&coordinator).unwrap(),
            encode_account(&engine).unwrap(),
        ];
        let before = bytes.clone();
        let mut balances = [100; 4];
        let mut accounts: alloc::vec::Vec<_> = keys
            .iter()
            .zip(&owners)
            .zip(&mut bytes)
            .zip(&mut balances)
            .map(|(((key, owner), data), balance)| {
                AccountInfo::new(key, false, false, balance, data, owner, false, 0)
            })
            .collect();
        test(&mut accounts, &ids);
        for (account, original) in accounts.iter().zip(&before) {
            assert_eq!(&**account.try_borrow_data().unwrap(), original);
            assert_eq!(account.lamports(), 100);
        }
    }

    #[test]
    fn ownership_purchase_uses_rotatable_authority_fee_recipient() {
        const AUTHORITY: Pubkey = Pubkey::new_from_array([78; 32]);
        const ROTATED: Pubkey = Pubkey::new_from_array([79; 32]);
        with_purchase_accounts(|accounts, ids, request| {
            let prepared = prepare_purchase_fixture(accounts, ids, request).unwrap();
            assert_eq!(prepared.plan().sale_fee(), 1);
            assert_eq!(prepared.plan().seller_fee_payout(), 50);
            assert_eq!(prepared.plan().after().seller_lamports, 168);
            assert_eq!(prepared.plan().after().buyer_lamports, 901);
            assert_eq!(prepared.plan().after().sale_fee_recipient_lamports, 8);
            assert_eq!(prepared.plan().after().unclaimed_fees, 0);
            assert_eq!(prepared.plan().after().cumulative_fees_claimed, 70);
            assert_eq!(
                prepared.coordinator_after().authority.current_owner,
                accounts[9].key.to_bytes()
            );
            assert_eq!(prepared.coordinator_after().authority.ownership_revision, 3);
            assert!(prepared.coordinator_after().authority.permanently_locked);
            assert_eq!(
                prepared.coordinator_after().authority,
                prepared.engine_after().authority
            );
            prepared
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .unwrap();
            let mut authority = accounts[9].clone();
            authority.key = &AUTHORITY;
            let mut recipient = accounts[11].clone();
            recipient.key = &ROTATED;
            let config_accounts = [
                accounts[4].clone(),
                accounts[5].clone(),
                authority,
                recipient.clone(),
            ];
            let config =
                load_ownership_sale_fee_config(&ids.coordinator, ids, &config_accounts[..2])
                    .unwrap();
            let committed = config
                .update_recipient_checked(&ids.coordinator, ids, &config_accounts, 0)
                .unwrap();
            assert_eq!(committed.binding().record().recipient, ROTATED.to_bytes());
            assert_eq!(committed.binding().record().revision, 1);
            assert!(prepared
                .verify_current_accounts(&ids.coordinator, ids, accounts)
                .is_err());
            assert_eq!(
                prepare_purchase_fixture(accounts, ids, request).err(),
                Some(OwnershipOperationError::Ownership(
                    OwnershipError::InvalidIdentity
                ))
            );
            let mut refreshed = accounts.to_vec();
            refreshed[11] = recipient;
            let next = prepare_purchase_fixture(&refreshed, ids, request).unwrap();
            assert_eq!(next.plan().sale_fee_recipient(), ROTATED);
            assert_eq!(next.plan().sale_fee(), 1);
            assert_eq!(next.plan().seller_fee_payout(), 50);
            next.verify_current_accounts(&ids.coordinator, ids, &refreshed)
                .unwrap();
        });
    }

    #[test]
    fn ownership_purchase_rejects_pause_stale_terms_and_protected_recipients() {
        use sovereign_protocol_abi::accounts::{OwnershipSaleFeeConfigV1, ProtocolState};
        for mode in [
            "pause",
            "nonce",
            "revision",
            "price",
            "unsigned",
            "insufficient",
            "protected",
            "expired",
            "borrow",
        ] {
            with_purchase_accounts(|accounts, ids, mut request| {
                let mut infos = accounts.to_vec();
                match mode {
                    "pause" => {
                        let mut protocol: ProtocolState = crate::decode_runtime_account(
                            &infos[4],
                            infos[4].key,
                            &ids.coordinator,
                        )
                        .unwrap();
                        protocol.globally_paused = true;
                        infos[4].try_borrow_mut_data().unwrap().copy_from_slice(
                            &sovereign_protocol_abi::encode_account(&protocol).unwrap(),
                        );
                    }
                    "nonce" => request.accepted_terms.nonce += 1,
                    "revision" => request.expected_ownership_revision += 1,
                    "price" => request.accepted_terms.price_lamports += 1,
                    "unsigned" => infos[9].is_signer = false,
                    "insufficient" => **infos[9].try_borrow_mut_lamports().unwrap() = 0,
                    "protected" => {
                        let mut record: OwnershipSaleFeeConfigV1 = crate::decode_runtime_account(
                            &infos[5],
                            infos[5].key,
                            &ids.coordinator,
                        )
                        .unwrap();
                        record.recipient = infos[6].key.to_bytes();
                        infos[5].try_borrow_mut_data().unwrap().copy_from_slice(
                            &sovereign_protocol_abi::encode_account(&record).unwrap(),
                        );
                        infos[11] = infos[6].clone();
                    }
                    _ => {}
                }
                let before = snapshot_sale_fee_initialization(&infos).unwrap();
                let held = (mode == "borrow").then(|| infos[5].try_borrow_mut_data().unwrap());
                let result =
                    prepare_ownership_sale_with(&ids.coordinator, ids, &infos, request, || {
                        assert_ne!(mode, "pause", "global pause must reject before sysvars");
                        Ok((
                            solana_sysvar::rent::Rent::default(),
                            solana_sysvar::clock::Clock {
                                slot: if mode == "expired" { 1000 } else { 100 },
                                ..Default::default()
                            },
                        ))
                    });
                assert!(result.is_err(), "{mode}");
                if mode == "pause" {
                    assert_eq!(
                        result.err(),
                        Some(OwnershipOperationError::Ownership(
                            OwnershipError::ProtocolPaused
                        ))
                    );
                }
                drop(held);
                verify_sale_fee_initialization(&before, &infos).unwrap();
            });
        }
    }

    fn prepare_purchase_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: OwnershipPurchaseRequest,
    ) -> Result<PreparedOwnershipSale, OwnershipOperationError> {
        prepare_ownership_sale_with(&ids.coordinator, ids, accounts, request, || {
            Ok((
                solana_sysvar::rent::Rent::default(),
                solana_sysvar::clock::Clock {
                    slot: 100,
                    ..Default::default()
                },
            ))
        })
    }

    fn with_purchase_accounts(
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds, OwnershipPurchaseRequest),
    ) {
        use solana_program_option::COption;
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::{
            accounts::{GorVault, OwnershipSaleFeeConfigV1, ProtocolState},
            encode_account,
            pda::{CoordinatorPda, OwnershipPda},
            AccountLayout,
        };
        wallets(|creator, seller, buyer| {
            ownership_accounts(*creator.key, *seller.key, true, |original, ids| {
                let ownership = load_ownership_accounts(&ids.coordinator, ids, original).unwrap();
                let request = OwnershipPurchaseRequest {
                    expected_ownership_revision: 2,
                    accepted_terms: ownership
                        .detached_model_checked(&ids.coordinator, ids, original)
                        .unwrap()
                        .offer()
                        .unwrap(),
                };
                let mut pool = ownership.market.pool.clone();
                pool.spendable_token_reserve = 8_000;
                pool.outstanding_settled_tokens = 2_000;
                pool.principal_gor_reserve = 50;
                pool.unclaimed_creator_fees = 50;
                pool.cumulative_creator_fees_accrued = 70;
                pool.cumulative_creator_fees_claimed = 20;
                let protocol_pda = CoordinatorPda::ProtocolState
                    .derive(&ids.coordinator.to_bytes())
                    .unwrap();
                let config_pda = OwnershipPda::SaleFeeConfig
                    .derive(&ids.coordinator.to_bytes())
                    .unwrap();
                let protocol = ProtocolState {
                    account_version: 1,
                    bump: protocol_pda.bump,
                    globally_paused: false,
                    allowed_token_programs: 1,
                    allowed_extension_count: 0,
                    authority: [78; 32],
                    pending_authority: [0; 32],
                    treasury: [80; 32],
                    authorized_trader: [0; 32],
                    authority_transfer_nonce: 0,
                    authority_proposed_at: 0,
                    authority_expires_at: 0,
                    sovereign_counter: 124,
                    creation_fee_lamports: 0,
                    min_base_price: 1,
                    max_base_price: u64::MAX,
                    max_swap_fee_bps: 2000,
                    token_policy_version: 1,
                    allowed_extension_ids: [0; 32],
                    protocol_event_sequence: 0,
                };
                let config = OwnershipSaleFeeConfigV1 {
                    account_version: 1,
                    bump: config_pda.bump,
                    protocol: protocol_pda.address,
                    recipient: [77; 32],
                    revision: 0,
                };
                let gor = GorVault {
                    account_version: 1,
                    bump: pool.gor_vault_bump,
                    vault_state: sovereign_protocol_abi::accounts::VaultState::Active,
                    sovereign: original[0].key.to_bytes(),
                    engine_pool: original[1].key.to_bytes(),
                    rent_refund_recipient: creator.key.to_bytes(),
                    accounted_principal_gor: 50,
                    accounted_creator_fees: 50,
                };
                let token_program = Pubkey::new_from_array(pool.token_program);
                let token = spl_token_2022::state::Account {
                    mint: Pubkey::new_from_array(pool.token_mint),
                    owner: *original[1].key,
                    amount: 8007,
                    delegate: COption::None,
                    state: spl_token_2022::state::AccountState::Initialized,
                    is_native: COption::None,
                    delegated_amount: 0,
                    close_authority: COption::None,
                };
                let mut mint = crate::mint::tests::base_mint();
                mint.decimals = pool.token_decimals;
                let mut mint_bytes = alloc::vec![0; spl_token_2022::state::Mint::LEN];
                spl_token_2022::state::Mint::pack(mint, &mut mint_bytes).unwrap();
                let keys = [
                    *original[0].key,
                    *original[1].key,
                    *original[2].key,
                    *original[3].key,
                    Pubkey::new_from_array(protocol_pda.address),
                    Pubkey::new_from_array(config_pda.address),
                    Pubkey::new_from_array(pool.gor_vault),
                    Pubkey::new_from_array(pool.token_vault),
                    Pubkey::new_from_array(pool.token_mint),
                    *buyer.key,
                    *seller.key,
                    Pubkey::new_from_array([77; 32]),
                ];
                let system = solana_system_interface::program::ID;
                let owners = [
                    ids.coordinator,
                    ids.engine,
                    ids.coordinator,
                    ids.engine,
                    ids.coordinator,
                    ids.coordinator,
                    ids.engine,
                    token_program,
                    token_program,
                    system,
                    system,
                    system,
                ];
                let mut data = [
                    ownership.market.sovereign.encode().unwrap(),
                    encode_account(&pool).unwrap(),
                    encode_account(&ownership.coordinator).unwrap(),
                    encode_account(&ownership.engine).unwrap(),
                    encode_account(&protocol).unwrap(),
                    encode_account(&config).unwrap(),
                    encode_account(&gor).unwrap(),
                    crate::token_vault::tests::account_bytes(token, false, None),
                    mint_bytes,
                    alloc::vec![],
                    alloc::vec![],
                    alloc::vec![],
                ];
                let rent = solana_sysvar::rent::Rent::default();
                let mut balances: alloc::vec::Vec<_> = data
                    .iter()
                    .map(|bytes| rent.minimum_balance(bytes.len()).max(1))
                    .collect();
                balances[6] = rent.minimum_balance(GorVault::LEN) + 107;
                balances[9] = 1000;
                balances[10] = 20;
                balances[11] = 7;
                let accounts: alloc::vec::Vec<_> = keys
                    .iter()
                    .zip(&owners)
                    .zip(&mut data)
                    .zip(&mut balances)
                    .enumerate()
                    .map(|(role, (((key, owner), bytes), balance))| {
                        AccountInfo::new(
                            key,
                            role == 9,
                            ![4, 7, 8].contains(&role),
                            balance,
                            bytes,
                            owner,
                            false,
                            0,
                        )
                    })
                    .collect();
                test(&accounts, ids, request);
            });
        });
    }

    #[test]
    fn ownership_offer_commit_replaces_cancels_and_rejects_replay() {
        wallets(|creator, owner, buyer| {
            ownership_accounts(*creator.key, *owner.key, true, |accounts, ids| {
                accounts[2].is_writable = true;
                let before = accounts[2].try_borrow_data().unwrap().to_vec();
                let request = OwnershipOfferRequest {
                    expected_ownership_revision: 2,
                    expected_nonce: 3,
                    change: OwnershipOfferChange::Offer {
                        price_lamports: 500,
                        expires_at_slot: 800,
                        designated_buyer: Some(*buyer.key),
                    },
                };
                let loaded = load_ownership_accounts(&ids.coordinator, ids, accounts).unwrap();
                let committed = loaded
                    .update_sale_offer_with_clock(
                        &ids.coordinator,
                        ids,
                        accounts,
                        owner,
                        request,
                        || {
                            Ok(solana_sysvar::clock::Clock {
                                slot: 100,
                                ..Default::default()
                            })
                        },
                    )
                    .unwrap();
                committed
                    .binding()
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .unwrap();
                assert_eq!(committed.previous_nonce(), 3);
                assert_eq!(committed.previous_offer().price_lamports, 99);
                let current = committed.binding().coordinator();
                assert_eq!(current.sale_nonce, 4);
                assert_eq!(current.offer.price_lamports, 500);
                assert_eq!(current.offer.designated_buyer.key, buyer.key.to_bytes());
                assert_eq!(current.authority.original_creator, creator.key.to_bytes());
                assert_eq!(current.authority.current_owner, owner.key.to_bytes());
                assert!(current.authority.permanently_locked);
                assert_eq!(current.authority.ownership_revision, 2);
                let loaded = load_ownership_accounts(&ids.coordinator, ids, accounts).unwrap();
                assert_eq!(
                    loaded
                        .update_sale_offer_with_clock(
                            &ids.coordinator,
                            ids,
                            accounts,
                            owner,
                            request,
                            || panic!("stale offer must fail before clock"),
                        )
                        .err(),
                    Some(OwnershipOperationError::Ownership(
                        OwnershipError::StaleOffer
                    ))
                );
                let cancelled = committed
                    .binding
                    .update_sale_offer_with_clock(
                        &ids.coordinator,
                        ids,
                        accounts,
                        owner,
                        OwnershipOfferRequest {
                            expected_ownership_revision: 2,
                            expected_nonce: 4,
                            change: OwnershipOfferChange::Cancel,
                        },
                        || panic!("cancellation needs no clock or global-pause check"),
                    )
                    .unwrap();
                cancelled
                    .binding()
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .unwrap();
                assert_eq!(cancelled.binding().coordinator().sale_nonce, 5);
                let offer = &cancelled.binding().coordinator().offer;
                assert!(!offer.active);
                assert_eq!((offer.price_lamports, offer.expires_at_slot), (0, 0));
                assert!(!offer.designated_buyer.present);
                assert_eq!(offer.designated_buyer.key, [0; 32]);
                accounts[2]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&before);
            });
        });
    }

    #[test]
    fn ownership_offer_commit_rejects_invalid_or_stale_authority_without_writes() {
        wallets(|creator, owner, _| {
            for mode in [
                "creator", "unsigned", "readonly", "revision", "context", "expired", "stale",
                "borrow", "clock",
            ] {
                ownership_accounts(*creator.key, *owner.key, true, |accounts, ids| {
                    accounts[2].is_writable = mode != "readonly";
                    let loaded = load_ownership_accounts(&ids.coordinator, ids, accounts).unwrap();
                    let original = accounts[2].try_borrow_data().unwrap().to_vec();
                    let mut actor = if mode == "creator" {
                        creator.clone()
                    } else {
                        owner.clone()
                    };
                    if mode == "unsigned" {
                        actor.is_signer = false;
                    }
                    if mode == "stale" {
                        **accounts[0].try_borrow_mut_lamports().unwrap() += 1;
                    }
                    let held = (mode == "borrow").then(|| accounts[2].try_borrow_data().unwrap());
                    let result = loaded.update_sale_offer_with_clock(
                        if mode == "context" {
                            &ids.engine
                        } else {
                            &ids.coordinator
                        },
                        ids,
                        accounts,
                        &actor,
                        OwnershipOfferRequest {
                            expected_ownership_revision: if mode == "revision" { 1 } else { 2 },
                            expected_nonce: 3,
                            change: OwnershipOfferChange::Offer {
                                price_lamports: 500,
                                expires_at_slot: if mode == "expired" { 100 } else { 800 },
                                designated_buyer: None,
                            },
                        },
                        || {
                            if mode == "clock" {
                                return Err(crate::RuntimeError::Program(
                                    solana_program_error::ProgramError::UnsupportedSysvar,
                                ));
                            }
                            Ok(solana_sysvar::clock::Clock {
                                slot: 100,
                                ..Default::default()
                            })
                        },
                    );
                    assert!(result.is_err(), "{mode}");
                    drop(held);
                    assert_eq!(
                        &**accounts[2].try_borrow_data().unwrap(),
                        original.as_slice()
                    );
                    if mode == "stale" {
                        **accounts[0].try_borrow_mut_lamports().unwrap() -= 1;
                    }
                });
            }
        });
    }

    #[test]
    fn ownership_binding_restores_owner_only_rights_without_rewriting_creator() {
        wallets(|creator, buyer, stranger| {
            for locked in [false, true] {
                let owner = if locked { buyer } else { creator };
                ownership_accounts(*creator.key, *owner.key, locked, |accounts, ids| {
                    for executing in [&ids.coordinator, &ids.engine] {
                        let loaded = load_ownership_accounts(executing, ids, accounts).unwrap();
                        assert_eq!(loaded.coordinator().authority, loaded.engine().authority);
                        assert_eq!(loaded.market().sovereign.creator, creator.key.to_bytes());
                        loaded
                            .authenticate_current_owner(owner, executing, ids, accounts)
                            .unwrap();
                        assert!(loaded
                            .authenticate_current_owner(stranger, executing, ids, accounts)
                            .is_err());
                        let mut unsigned = owner.clone();
                        unsigned.is_signer = false;
                        assert_eq!(
                            loaded.authenticate_current_owner(&unsigned, executing, ids, accounts),
                            Err(crate::RuntimeError::Program(
                                solana_program_error::ProgramError::MissingRequiredSignature
                            ))
                        );
                        let mut model = loaded
                            .detached_model_checked(executing, ids, accounts)
                            .unwrap();
                        assert_eq!(model.original_creator(), *creator.key);
                        assert_eq!(model.owner(), *owner.key);
                        assert_eq!(model.permanently_locked(), locked);
                        if locked {
                            assert_eq!(
                                loaded.authorize_owner_close(owner, executing, ids, accounts),
                                Err(OwnershipOperationError::Ownership(
                                    OwnershipError::PermanentlyLocked
                                ))
                            );
                            assert!(loaded
                                .authenticate_current_owner(creator, executing, ids, accounts)
                                .is_err());
                            assert_eq!(
                                model.authorize_close(owner),
                                Err(OwnershipError::PermanentlyLocked)
                            );
                            let offer = model.offer().unwrap();
                            assert_eq!(
                                (
                                    offer.sovereign,
                                    offer.seller,
                                    offer.nonce,
                                    offer.price_lamports,
                                    offer.expires_at_slot,
                                    offer.designated_buyer
                                ),
                                (*accounts[0].key, *buyer.key, 3, 99, 1000, None)
                            );
                            assert_eq!(
                                model.authorize_swap_fee_claim(creator),
                                Err(OwnershipError::NotOwner)
                            );
                        } else {
                            assert_eq!(
                                loaded.authorize_owner_close(owner, executing, ids, accounts),
                                Ok(())
                            );
                            assert_eq!(
                                loaded.authorize_owner_close(stranger, executing, ids, accounts),
                                Err(OwnershipOperationError::Ownership(OwnershipError::NotOwner))
                            );
                            assert_eq!(
                                loaded.authorize_owner_close(&unsigned, executing, ids, accounts),
                                Err(OwnershipOperationError::Ownership(
                                    OwnershipError::MissingSignature
                                ))
                            );
                            **accounts[0].try_borrow_mut_lamports().unwrap() += 1;
                            assert!(matches!(
                                loaded.authorize_owner_close(owner, executing, ids, accounts),
                                Err(OwnershipOperationError::Runtime(
                                    crate::RuntimeError::AccountRelationship
                                ))
                            ));
                            **accounts[0].try_borrow_mut_lamports().unwrap() -= 1;
                            assert_eq!(model.authorize_close(owner), Ok(()));
                            assert_eq!(model.offer(), None);
                        }
                        model.set_paused(owner, true).unwrap();
                        model.record_configuration_change(owner).unwrap();
                        loaded
                            .verify_current_accounts(executing, ids, accounts)
                            .unwrap();
                    }
                });
            }
        });
    }

    #[test]
    fn ownership_binding_requires_matching_authorities_lifecycle_and_no_legacy_renunciation() {
        use sovereign_protocol_abi::{
            accounts::{EnginePoolV2, EngineState},
            encode_account,
        };
        wallets(|creator, buyer, _| {
            for locked in [false, true] {
                ownership_accounts(
                    *creator.key,
                    if locked { *buyer.key } else { *creator.key },
                    locked,
                    |accounts, ids| {
                        let loaded =
                            load_ownership_accounts(&ids.coordinator, ids, accounts).unwrap();
                        let before: alloc::vec::Vec<_> = accounts
                            .iter()
                            .map(|account| account.try_borrow_data().unwrap().to_vec())
                            .collect();
                        for lifecycle in [Lifecycle::Open, Lifecycle::Paused, Lifecycle::Closed] {
                            for pool_state in [
                                EngineState::Trading,
                                EngineState::Paused,
                                EngineState::Unwound,
                            ] {
                                let mut sovereign = loaded.market().sovereign.clone();
                                let mut pool: EnginePoolV2 = loaded.market().pool.clone();
                                sovereign.lifecycle = lifecycle;
                                pool.pool_state = pool_state;
                                accounts[0]
                                    .try_borrow_mut_data()
                                    .unwrap()
                                    .copy_from_slice(&sovereign.encode().unwrap());
                                accounts[1]
                                    .try_borrow_mut_data()
                                    .unwrap()
                                    .copy_from_slice(&encode_account(&pool).unwrap());
                                let valid = matches!(
                                    (lifecycle, pool_state),
                                    (Lifecycle::Open, EngineState::Trading)
                                        | (Lifecycle::Paused, EngineState::Paused)
                                        | (Lifecycle::Closed, EngineState::Unwound)
                                ) && !(locked && lifecycle == Lifecycle::Closed);
                                assert_eq!(
                                    load_ownership_accounts(&ids.coordinator, ids, accounts)
                                        .is_ok(),
                                    valid
                                );
                            }
                        }
                        for (account, bytes) in accounts.iter().zip(&before) {
                            account
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(bytes);
                        }
                        let mut sovereign = loaded.market().sovereign.clone();
                        sovereign.creator_control_renounced = true;
                        accounts[0]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&sovereign.encode().unwrap());
                        assert!(load_ownership_accounts(&ids.coordinator, ids, accounts).is_err());
                        accounts[0]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&before[0]);
                        if locked {
                            for case in 0..5 {
                                let mut coordinator = loaded.coordinator().clone();
                                let mut engine = loaded.engine().clone();
                                match case {
                                    0 => {
                                        coordinator.authority.current_owner = creator.key.to_bytes()
                                    }
                                    1 => coordinator.authority.ownership_revision += 1,
                                    2 => {
                                        coordinator.authority.original_creator =
                                            buyer.key.to_bytes();
                                        engine.authority = coordinator.authority.clone();
                                    }
                                    3 => {
                                        coordinator.authority.sovereign = [77; 32];
                                        engine.authority = coordinator.authority.clone();
                                    }
                                    _ => {
                                        coordinator.authority.engine_pool = [78; 32];
                                        engine.authority = coordinator.authority.clone();
                                    }
                                }
                                accounts[2]
                                    .try_borrow_mut_data()
                                    .unwrap()
                                    .copy_from_slice(&encode_account(&coordinator).unwrap());
                                accounts[3]
                                    .try_borrow_mut_data()
                                    .unwrap()
                                    .copy_from_slice(&encode_account(&engine).unwrap());
                                assert!(
                                    load_ownership_accounts(&ids.coordinator, ids, accounts)
                                        .is_err(),
                                    "{case}"
                                );
                            }
                        }
                        for (account, bytes) in accounts.iter().zip(&before) {
                            account
                                .try_borrow_mut_data()
                                .unwrap()
                                .copy_from_slice(bytes);
                        }
                    },
                );
            }
        });
    }

    #[test]
    fn ownership_binding_rejects_bad_accounts_and_held_borrows_without_writes() {
        wallets(|creator, buyer, _| {
            ownership_accounts(*creator.key, *buyer.key, true, |accounts, ids| {
                const WRONG: Pubkey = Pubkey::new_from_array([88; 32]);
                assert!(load_ownership_accounts(&WRONG, ids, accounts).is_err());
                for invalid in [
                    crate::dispatch::ProgramIds {
                        coordinator: Pubkey::default(),
                        engine: ids.engine,
                    },
                    crate::dispatch::ProgramIds {
                        coordinator: ids.coordinator,
                        engine: Pubkey::default(),
                    },
                    crate::dispatch::ProgramIds {
                        coordinator: ids.coordinator,
                        engine: ids.coordinator,
                    },
                ] {
                    assert!(load_ownership_accounts(&ids.coordinator, &invalid, accounts).is_err());
                }
                for count in 0..4 {
                    assert!(
                        load_ownership_accounts(&ids.coordinator, ids, &accounts[..count]).is_err()
                    );
                }
                let mut extra = accounts.to_vec();
                extra.push(accounts[0].clone());
                assert!(load_ownership_accounts(&ids.coordinator, ids, &extra).is_err());
                for role in 0..4 {
                    for variant in 0..4 {
                        let mut changed = accounts.to_vec();
                        match variant {
                            0 => changed[role].key = &WRONG,
                            1 => changed[role].owner = &WRONG,
                            2 => changed[role].executable = true,
                            _ => changed[role] = accounts[(role + 1) % 4].clone(),
                        }
                        assert!(load_ownership_accounts(&ids.coordinator, ids, &changed).is_err());
                    }
                    let account = accounts[role].clone();
                    let held_data = account.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        load_ownership_accounts(&ids.coordinator, ids, accounts),
                        Err(crate::RuntimeError::Program(
                            solana_program_error::ProgramError::AccountBorrowFailed
                        ))
                    );
                    drop(held_data);
                    let held_lamports = account.try_borrow_mut_lamports().unwrap();
                    assert_eq!(
                        load_ownership_accounts(&ids.coordinator, ids, accounts),
                        Err(crate::RuntimeError::Program(
                            solana_program_error::ProgramError::AccountBorrowFailed
                        ))
                    );
                    drop(held_lamports);
                    let original = account.try_borrow_data().unwrap().to_vec();
                    for offset in [0, 8, 9] {
                        account.try_borrow_mut_data().unwrap()[offset] ^= 1;
                        assert!(load_ownership_accounts(&ids.coordinator, ids, accounts).is_err());
                        account
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&original);
                    }
                    for length in 0..original.len() {
                        let mut storage: alloc::vec::Vec<_> = accounts
                            .iter()
                            .map(|account| account.try_borrow_data().unwrap().to_vec())
                            .collect();
                        storage[role].truncate(length);
                        let mut balances = [100; 4];
                        let changed: alloc::vec::Vec<_> = accounts
                            .iter()
                            .zip(&mut storage)
                            .zip(&mut balances)
                            .map(|((account, bytes), balance)| {
                                AccountInfo::new(
                                    account.key,
                                    false,
                                    false,
                                    balance,
                                    bytes,
                                    account.owner,
                                    false,
                                    0,
                                )
                            })
                            .collect();
                        assert!(load_ownership_accounts(&ids.coordinator, ids, &changed).is_err());
                    }
                    let held_read = account.try_borrow_data().unwrap();
                    load_ownership_accounts(&ids.coordinator, ids, accounts)
                        .unwrap()
                        .verify_current_accounts(&ids.coordinator, ids, accounts)
                        .unwrap();
                    drop(held_read);
                }
            })
        });
    }

    #[test]
    fn ownership_binding_rechecks_all_state_before_owner_authentication_or_model_use() {
        use sovereign_protocol_abi::encode_account;
        wallets(|creator, buyer, _| {
            ownership_accounts(*creator.key, *buyer.key, true, |accounts, ids| {
                let loaded = load_ownership_accounts(&ids.coordinator, ids, accounts).unwrap();
                for role in 0..4 {
                    for variant in 0..3 {
                        match variant {
                            0 => **accounts[role].try_borrow_mut_lamports().unwrap() += 1,
                            1 => accounts[role].is_signer = true,
                            _ => accounts[role].is_writable = true,
                        }
                        assert!(loaded
                            .verify_current_accounts(&ids.coordinator, ids, accounts)
                            .is_err());
                        assert!(loaded
                            .authenticate_current_owner(buyer, &ids.coordinator, ids, accounts)
                            .is_err());
                        assert!(loaded
                            .detached_model_checked(&ids.coordinator, ids, accounts)
                            .is_err());
                        match variant {
                            0 => **accounts[role].try_borrow_mut_lamports().unwrap() -= 1,
                            1 => accounts[role].is_signer = false,
                            _ => accounts[role].is_writable = false,
                        }
                    }
                }
                let original = accounts[2].try_borrow_data().unwrap().to_vec();
                let mut coordinator = loaded.coordinator().clone();
                coordinator.sale_nonce += 1;
                accounts[2]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&encode_account(&coordinator).unwrap());
                assert!(load_ownership_accounts(&ids.coordinator, ids, accounts).is_ok());
                assert!(loaded
                    .detached_model_checked(&ids.coordinator, ids, accounts)
                    .is_err());
                accounts[2]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
                assert!(loaded
                    .verify_current_accounts(&ids.engine, ids, accounts)
                    .is_err());
                loaded
                    .verify_current_accounts(&ids.coordinator, ids, accounts)
                    .unwrap();
            })
        });
    }

    use super::*;

    fn wallets(
        test: impl for<'info> FnOnce(&AccountInfo<'info>, &AccountInfo<'info>, &AccountInfo<'info>),
    ) {
        let keys = [
            Pubkey::new_from_array([1; 32]),
            Pubkey::new_from_array([2; 32]),
            Pubkey::new_from_array([3; 32]),
        ];
        let mut balances = [0; 3];
        let mut storage = [[], [], []];
        let accounts: alloc::vec::Vec<_> = keys
            .iter()
            .zip(&mut balances)
            .zip(&mut storage)
            .map(|((key, balance), data)| {
                AccountInfo::new(
                    key,
                    true,
                    true,
                    balance,
                    data,
                    &solana_system_interface::program::ID,
                    false,
                    0,
                )
            })
            .collect();
        test(&accounts[0], &accounts[1], &accounts[2]);
    }

    fn state(creator: &AccountInfo<'_>) -> SovereignOwnership {
        SovereignOwnership::new(Pubkey::new_from_array([9; 32]), *creator.key).unwrap()
    }

    fn balances() -> SaleBalances {
        SaleBalances {
            buyer_lamports: 1000,
            seller_lamports: 20,
            sale_fee_recipient_lamports: 7,
            gor_vault_lamports: 650,
            gor_vault_rent: 100,
            principal_gor: 400,
            unclaimed_fees: 50,
            cumulative_fees_accrued: 80,
            cumulative_fees_claimed: 30,
            accounted_token_inventory: 999,
            unaccounted_token_surplus: 77,
        }
    }

    #[test]
    fn permanent_lock_preserves_management_but_not_closure() {
        wallets(|seller, buyer, _| {
            let mut ownership = state(seller);
            assert_eq!(ownership.authorize_close(seller), Ok(()));
            assert_eq!(
                ownership.offer_sale(seller, 100, 10, 0, None),
                Err(OwnershipError::NotLocked)
            );
            ownership.lock_closure(seller).unwrap();
            assert_eq!(
                ownership.lock_closure(seller),
                Err(OwnershipError::AlreadyLocked)
            );
            assert_eq!(
                ownership.authorize_close(seller),
                Err(OwnershipError::PermanentlyLocked)
            );
            ownership.set_paused(seller, true).unwrap();
            assert_eq!(ownership.lifecycle(), Lifecycle::Paused);
            ownership.record_configuration_change(seller).unwrap();
            ownership.authorize_swap_fee_claim(seller).unwrap();
            assert_eq!(
                ownership.set_paused(buyer, false),
                Err(OwnershipError::NotOwner)
            );
            ownership.set_paused(seller, false).unwrap();
            assert!(ownership.permanently_locked());
        });
    }

    #[test]
    fn sale_pays_seller_fees_and_preserves_reserves_surplus_and_lock() {
        wallets(|seller, buyer, next_buyer| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            ownership.set_paused(seller, true).unwrap();
            let offer = ownership
                .offer_sale(seller, 200, 100, 1, Some(*buyer.key))
                .unwrap();
            let before = ownership.clone();
            let plan = ownership
                .plan_sale(buyer, &offer, 2, balances(), &fee_config())
                .unwrap();
            assert_eq!(ownership, before);
            assert_eq!(plan.seller_fee_payout(), 50);
            assert_eq!(
                (
                    plan.after().seller_lamports,
                    plan.after().buyer_lamports,
                    plan.after().gor_vault_lamports
                ),
                (268, 800, 600)
            );
            assert_eq!(plan.sale_fee(), 2);
            assert_eq!(plan.seller_sale_proceeds(), 198);
            assert_eq!(plan.after().sale_fee_recipient_lamports, 9);
            assert_eq!(plan.sale_fee_recipient(), fee_config().recipient());
            assert_eq!(
                (
                    plan.after().unclaimed_fees,
                    plan.after().cumulative_fees_claimed
                ),
                (0, 80)
            );
            assert_eq!(
                (
                    plan.after().principal_gor,
                    plan.after().gor_vault_rent,
                    plan.after().accounted_token_inventory,
                    plan.after().unaccounted_token_surplus
                ),
                (400, 100, 999, 77)
            );
            let mut after = plan.ownership_after().clone();
            assert_eq!(
                (after.original_creator(), after.owner(), after.lifecycle()),
                (*seller.key, *buyer.key, Lifecycle::Paused)
            );
            assert!(after.permanently_locked());
            assert_eq!(
                after.authorize_swap_fee_claim(seller),
                Err(OwnershipError::NotOwner)
            );
            assert_eq!(
                after.authorize_close(buyer),
                Err(OwnershipError::PermanentlyLocked)
            );
            after.record_configuration_change(buyer).unwrap();
            after.record_reward_or_surplus_claim(buyer).unwrap();
            let resale = after.offer_sale(buyer, 300, 200, 3, None).unwrap();
            let sold_again = after
                .plan_sale(next_buyer, &resale, 4, balances(), &fee_config())
                .unwrap();
            assert_eq!(sold_again.sale_fee(), 3);
            assert_eq!(sold_again.ownership_after().original_creator(), *seller.key);
            assert_eq!(sold_again.ownership_after().owner(), *next_buyer.key);
            assert!(sold_again.ownership_after().permanently_locked());
        });
    }

    #[test]
    fn sale_requires_fresh_exact_terms_and_valid_buyer_signature() {
        wallets(|seller, buyer, stranger| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            let terms = ownership
                .offer_sale(seller, 200, 100, 1, Some(*buyer.key))
                .unwrap();
            let mut unsigned = buyer.clone();
            unsigned.is_signer = false;
            assert_eq!(
                ownership.plan_sale(&unsigned, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::MissingSignature)
            );
            assert_eq!(
                ownership.plan_sale(stranger, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::WrongBuyer)
            );
            assert_eq!(
                ownership.plan_sale(seller, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::WrongBuyer)
            );
            assert_eq!(
                ownership.plan_sale(buyer, &terms, 100, balances(), &fee_config()),
                Err(OwnershipError::Expired)
            );
            for field in 0..6 {
                let mut changed = terms;
                match field {
                    0 => changed.price_lamports += 1,
                    1 => changed.nonce += 1,
                    2 => changed.expires_at_slot += 1,
                    3 => changed.seller = *stranger.key,
                    4 => changed.sovereign = *stranger.key,
                    _ => changed.designated_buyer = None,
                }
                assert_eq!(
                    ownership.plan_sale(buyer, &changed, 2, balances(), &fee_config()),
                    Err(OwnershipError::StaleOffer)
                );
            }
            ownership.cancel_sale(seller).unwrap();
            assert_eq!(
                ownership.plan_sale(buyer, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::MissingOffer)
            );
            ownership
                .offer_sale(seller, 200, 100, 1, Some(*buyer.key))
                .unwrap();
            assert_eq!(
                ownership.plan_sale(buyer, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::StaleOffer)
            );
        });
    }

    #[test]
    fn owner_changes_invalidate_offers_but_swap_fee_claims_do_not() {
        wallets(|seller, buyer, _| {
            for action in 0..3 {
                let mut ownership = state(seller);
                ownership.lock_closure(seller).unwrap();
                let terms = ownership.offer_sale(seller, 200, 100, 1, None).unwrap();
                match action {
                    0 => ownership.set_paused(seller, true),
                    1 => ownership.record_configuration_change(seller),
                    _ => ownership.record_reward_or_surplus_claim(seller),
                }
                .unwrap();
                assert_eq!(
                    ownership.plan_sale(buyer, &terms, 2, balances(), &fee_config()),
                    Err(OwnershipError::MissingOffer)
                );
            }
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            let terms = ownership.offer_sale(seller, 200, 100, 1, None).unwrap();
            ownership.authorize_swap_fee_claim(seller).unwrap();
            let mut current = balances();
            current.unclaimed_fees = 0;
            current.cumulative_fees_claimed = 80;
            let plan = ownership
                .plan_sale(buyer, &terms, 2, current, &fee_config())
                .unwrap();
            assert_eq!(plan.seller_fee_payout(), 0);
        });
    }

    #[test]
    fn settlement_failures_and_nonce_exhaustion_do_not_mutate_state() {
        wallets(|seller, buyer, _| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            let terms = ownership.offer_sale(seller, 200, 100, 1, None).unwrap();
            let before = ownership.clone();
            for case in 0..6 {
                let mut current = balances();
                let expected = match case {
                    0 => {
                        current.buyer_lamports = 199;
                        OwnershipError::InsufficientPayment
                    }
                    1 => {
                        current.seller_lamports = u64::MAX;
                        OwnershipError::Overflow
                    }
                    2 => {
                        current.gor_vault_lamports = 549;
                        OwnershipError::InsolventVault
                    }
                    3 => {
                        current.cumulative_fees_claimed = 81;
                        OwnershipError::InvalidFeeAccounting
                    }
                    4 => {
                        current.sale_fee_recipient_lamports = u64::MAX;
                        OwnershipError::Overflow
                    }
                    _ => {
                        current.principal_gor = u64::MAX;
                        OwnershipError::Overflow
                    }
                };
                assert_eq!(
                    ownership.plan_sale(buyer, &terms, 2, current, &fee_config()),
                    Err(expected)
                );
                assert_eq!(ownership, before);
            }
            ownership.nonce = u64::MAX;
            let before = ownership.clone();
            assert_eq!(ownership.cancel_sale(seller), Err(OwnershipError::Overflow));
            assert_eq!(
                ownership.set_paused(seller, true),
                Err(OwnershipError::Overflow)
            );
            assert_eq!(
                ownership.plan_sale(buyer, &terms, 2, balances(), &fee_config()),
                Err(OwnershipError::Overflow)
            );
            assert_eq!(ownership, before);
        });
    }

    #[test]
    fn invalid_owner_actions_and_terms_preserve_existing_offer() {
        wallets(|seller, buyer, _| {
            assert_eq!(
                SovereignOwnership::new(Pubkey::default(), *seller.key),
                Err(OwnershipError::InvalidIdentity)
            );
            let mut ownership = state(seller);
            ownership.set_paused(seller, true).unwrap();
            assert_eq!(ownership.lock_closure(seller), Err(OwnershipError::NotOpen));
            ownership.set_paused(seller, false).unwrap();
            ownership.lock_closure(seller).unwrap();
            ownership.offer_sale(seller, 1, 100, 1, None).unwrap();
            let before = ownership.clone();
            let mut unsigned = seller.clone();
            unsigned.is_signer = false;
            assert_eq!(
                ownership.offer_sale(&unsigned, 1, 100, 1, None),
                Err(OwnershipError::MissingSignature)
            );
            assert_eq!(ownership.cancel_sale(buyer), Err(OwnershipError::NotOwner));
            assert_eq!(
                ownership.record_configuration_change(buyer),
                Err(OwnershipError::NotOwner)
            );
            assert_eq!(
                ownership.record_reward_or_surplus_claim(buyer),
                Err(OwnershipError::NotOwner)
            );
            for (price, expiry, recipient) in [
                (0, 100, None),
                (1, 1, None),
                (1, 100, Some(*seller.key)),
                (1, 100, Some(Pubkey::default())),
                (1, 100, Some(ownership.sovereign)),
            ] {
                assert_eq!(
                    ownership.offer_sale(seller, price, expiry, 1, recipient),
                    Err(OwnershipError::InvalidTerms)
                );
                assert_eq!(ownership, before);
            }
        });
    }

    #[test]
    fn settlement_conserves_lamports_and_uses_fees_at_purchase() {
        wallets(|seller, buyer, _| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            for price in [1, 2, 7, 99, 100, 101, 199, 200, 201, 999, 1000] {
                let terms = ownership.offer_sale(seller, price, 100, 0, None).unwrap();
                for fees in 0..8 {
                    for donation in 0..4 {
                        let mut current = balances();
                        current.unclaimed_fees = fees;
                        current.cumulative_fees_accrued = current.cumulative_fees_claimed + fees;
                        current.gor_vault_lamports =
                            current.principal_gor + current.gor_vault_rent + fees + donation;
                        let plan = ownership
                            .plan_sale(buyer, &terms, 1, current, &fee_config())
                            .unwrap();
                        let after = plan.after();
                        assert_eq!(
                            current.buyer_lamports
                                + current.seller_lamports
                                + current.gor_vault_lamports
                                + current.sale_fee_recipient_lamports,
                            after.buyer_lamports
                                + after.seller_lamports
                                + after.gor_vault_lamports
                                + after.sale_fee_recipient_lamports
                        );
                        assert_eq!(
                            after.seller_lamports - current.seller_lamports,
                            price - price.div_ceil(100) + fees
                        );
                        assert_eq!(plan.sale_fee(), price.div_ceil(100));
                        assert_eq!(current.buyer_lamports - after.buyer_lamports, price);
                        assert_eq!(
                            after.sale_fee_recipient_lamports - current.sale_fee_recipient_lamports,
                            plan.sale_fee()
                        );
                        assert_eq!(
                            after.gor_vault_lamports,
                            current.principal_gor + current.gor_vault_rent + donation
                        );
                        assert_eq!(after.unclaimed_fees, 0);
                        assert_eq!(after.cumulative_fees_claimed, after.cumulative_fees_accrued);
                        assert_eq!(
                            after.unaccounted_token_surplus,
                            current.unaccounted_token_surplus
                        );
                    }
                }
            }
        });
    }

    fn fee_config() -> OwnershipSaleFeeConfig {
        OwnershipSaleFeeConfig {
            authority: Pubkey::new_from_array([7; 32]),
            recipient: Pubkey::new_from_array([8; 32]),
        }
    }

    #[test]
    fn sale_fee_wallet_changes_require_configured_authority_signature() {
        wallets(|authority, stranger, recipient| {
            let mut config = OwnershipSaleFeeConfig::new(authority, *recipient.key).unwrap();
            let before = config;
            let mut unsigned = authority.clone();
            unsigned.is_signer = false;
            assert_eq!(
                OwnershipSaleFeeConfig::new(&unsigned, *recipient.key),
                Err(OwnershipError::MissingSignature)
            );
            assert_eq!(
                OwnershipSaleFeeConfig::new(authority, Pubkey::default()),
                Err(OwnershipError::InvalidIdentity)
            );
            for (actor, destination, expected) in [
                (stranger, *stranger.key, OwnershipError::InvalidIdentity),
                (&unsigned, *stranger.key, OwnershipError::MissingSignature),
                (
                    authority,
                    Pubkey::default(),
                    OwnershipError::InvalidIdentity,
                ),
            ] {
                assert_eq!(config.set_recipient(actor, destination), Err(expected));
                assert_eq!(config, before);
            }
            config.set_recipient(authority, *stranger.key).unwrap();
            assert_eq!(config.recipient(), *stranger.key);
            assert_eq!(OWNERSHIP_SALE_FEE_BPS, 100);
        });
    }

    #[test]
    fn sale_fee_handles_maximum_price_and_rejects_inconsistent_recipient_aliases() {
        wallets(|seller, buyer, authority| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            let terms = ownership
                .offer_sale(seller, u64::MAX, 100, 0, None)
                .unwrap();
            let before = ownership.clone();
            let mut current = balances();
            current.buyer_lamports = u64::MAX;
            current.seller_lamports = 0;
            let plan = ownership
                .plan_sale(buyer, &terms, 1, current, &fee_config())
                .unwrap();
            assert_eq!(plan.sale_fee(), 184_467_440_737_095_517);
            assert_eq!(plan.after().buyer_lamports, 0);
            assert_eq!(
                plan.after().seller_lamports,
                u64::MAX - plan.sale_fee() + current.unclaimed_fees
            );
            for recipient in [*seller.key, *buyer.key, ownership.sovereign] {
                let config = OwnershipSaleFeeConfig::new(authority, recipient).unwrap();
                assert_eq!(
                    ownership.plan_sale(buyer, &terms, 1, current, &config),
                    Err(OwnershipError::InvalidIdentity)
                );
                assert_eq!(ownership, before);
            }
            let mut config = fee_config();
            config.authority = *authority.key;
            config
                .set_recipient(authority, Pubkey::new_from_array([6; 32]))
                .unwrap();
            let redirected = ownership
                .plan_sale(buyer, &terms, 1, current, &config)
                .unwrap();
            assert_eq!(redirected.sale_fee(), plan.sale_fee());
            assert_eq!(redirected.sale_fee_recipient(), config.recipient());
            assert_eq!(redirected.after(), plan.after());
        });
    }

    #[test]
    fn sale_fee_aggregates_buyer_or_seller_recipient_balances() {
        wallets(|seller, buyer, authority| {
            let mut ownership = state(seller);
            ownership.lock_closure(seller).unwrap();
            let terms = ownership.offer_sale(seller, 200, 100, 0, None).unwrap();
            for recipient in [seller, buyer] {
                let config = OwnershipSaleFeeConfig::new(authority, *recipient.key).unwrap();
                let mut current = balances();
                current.sale_fee_recipient_lamports = if recipient.key == seller.key {
                    current.seller_lamports
                } else {
                    current.buyer_lamports
                };
                let plan = ownership
                    .plan_sale(buyer, &terms, 1, current, &config)
                    .unwrap();
                let after = plan.after();
                assert_eq!(plan.sale_fee(), 2);
                assert_eq!(plan.seller_fee_payout(), 50);
                assert_eq!(
                    current.buyer_lamports + current.seller_lamports + current.gor_vault_lamports,
                    after.buyer_lamports + after.seller_lamports + after.gor_vault_lamports
                );
                if recipient.key == seller.key {
                    assert_eq!(
                        (
                            after.buyer_lamports,
                            after.seller_lamports,
                            after.sale_fee_recipient_lamports
                        ),
                        (800, 270, 270)
                    );
                } else {
                    assert_eq!(
                        (
                            after.buyer_lamports,
                            after.seller_lamports,
                            after.sale_fee_recipient_lamports
                        ),
                        (802, 268, 802)
                    );
                    current.buyer_lamports = u64::MAX;
                    current.sale_fee_recipient_lamports = u64::MAX;
                    let maximum = ownership
                        .plan_sale(buyer, &terms, 1, current, &config)
                        .unwrap();
                    assert_eq!(maximum.after().buyer_lamports, u64::MAX - 198);
                }
            }
        });
    }
}
