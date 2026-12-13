use alloc::{boxed::Box, vec::Vec};
use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::account_metas::MetaError;
#[cfg(test)]
use sovereign_protocol_abi::accounts::SovereignV2;
use sovereign_protocol_abi::accounts::{
    EnginePoolV2, EngineState, GorVault, Lifecycle, ProtocolState, VaultState,
};
use sovereign_protocol_abi::events::{
    BuyInventoryFeePolicyExecutedV1, InventoryFeePolicyUpdatedV1, SellInventoryFeePolicyExecutedV1,
    SovereignEventHeader,
};
use sovereign_protocol_abi::fee_policy::InventoryFeePolicyV1;
use sovereign_protocol_abi::instructions::{
    CoordinatorFeePolicyBuyInstruction, CoordinatorFeePolicyInstruction,
    CoordinatorFeePolicySellInstruction, EngineFeePolicyBuyInstruction, EngineFeePolicyInstruction,
    EngineFeePolicySellInstruction,
};
use sovereign_protocol_abi::pda::{CoordinatorPda, EnginePda};
use sovereign_protocol_abi::return_data::{
    decode_engine_return, EngineStateSnapshot, ReturnError, RuntimeReturn, SetInventoryFeePolicyV1,
};
use sovereign_protocol_abi::AccountLayout;

use crate::sovereign_account::{load as load_financial_sovereign, FinancialSovereign};
use crate::{decode_runtime_account, RuntimeError};

#[cfg(all(
    test,
    any(
        feature = "production-lifecycle",
        all(feature = "eligibility-sbf-fixture", feature = "approval-sbf-fixture")
    )
))]
pub(crate) use tests::execute_validator_fee_policy;

#[cfg(all(
    test,
    feature = "eligibility-management-sbf-fixture",
    feature = "approval-sbf-fixture"
))]
pub(crate) use tests::execute_validator_policy_update;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeePolicyPricingError {
    Runtime(RuntimeError),
    Policy(sovereign_engine_math::fee_policy::FeePolicyError),
    RevisionMismatch,
    TradingUnavailable,
}

#[cfg(all(
    test,
    any(
        feature = "production-lifecycle",
        all(feature = "eligibility-sbf-fixture", feature = "approval-sbf-fixture")
    )
))]
pub(crate) fn validator_fee_policy_buy_expectation(
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    epoch: u64,
) -> Result<Vec<u8>, FeePolicyPricingError> {
    let decoded = CoordinatorFeePolicyBuyInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let prepared = prepare_coordinator_fee_policy_buy_with(
        coordinator_fee_policy_buy_accounts(accounts)?,
        &accounts[13..],
        ids,
        &FeePolicyBuyQuoteRequest::from(&decoded),
        || Ok(solana_sysvar::rent::Rent::default()),
        || Ok(epoch),
    )?;
    sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[2].key.to_bytes(),
        &accounts[3].key.to_bytes(),
        prepared.expected_return(),
    )
    .map_err(|error| RuntimeError::Return(error).into())
}

impl From<RuntimeError> for FeePolicyPricingError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<FeePolicyPricingError> for RuntimeError {
    fn from(error: FeePolicyPricingError) -> Self {
        match error {
            FeePolicyPricingError::Runtime(error) => error,
            FeePolicyPricingError::Policy(error) => Self::FeePolicy(error),
            FeePolicyPricingError::RevisionMismatch => Self::FeePolicyRevisionMismatch,
            FeePolicyPricingError::TradingUnavailable => Self::FeePolicyTradingUnavailable,
        }
    }
}

fn math_fee_policy(
    policy: &InventoryFeePolicyV1,
) -> Result<sovereign_engine_math::fee_policy::InventoryFeePolicy, FeePolicyPricingError> {
    policy.validate_encoding().map_err(RuntimeError::Abi)?;
    let tiers: Vec<_> = policy.buy_tiers[..usize::from(policy.buy_tier_count)]
        .iter()
        .map(|tier| sovereign_engine_math::fee_policy::BuyFeeTier {
            starts_at_outstanding: tier.starts_at_outstanding,
            fee_bps: tier.fee_bps,
        })
        .collect();
    sovereign_engine_math::fee_policy::InventoryFeePolicy::new(
        policy.initial_inventory,
        policy.sell_fee_bps,
        &tiers,
        sovereign_engine_math::MAX_SWAP_FEE_BPS,
    )
    .map_err(FeePolicyPricingError::Policy)
}

#[derive(Clone, Copy)]
pub struct FeePolicyPricingAccounts<'borrow, 'info> {
    pub protocol: &'borrow AccountInfo<'info>,
    pub sovereign: &'borrow AccountInfo<'info>,
    pub pool: &'borrow AccountInfo<'info>,
    pub gor_vault: &'borrow AccountInfo<'info>,
    pub token_vault: &'borrow AccountInfo<'info>,
    pub mint: &'borrow AccountInfo<'info>,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Pricing is a read-only snapshot, not settlement authorization; authenticate bin pages and reload current state before trading"]
pub struct FeePolicyPricing {
    policy: sovereign_engine_math::fee_policy::InventoryFeePolicy,
    revision: u64,
    protocol_cap_bps: u16,
    spendable_token_reserve: u64,
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    active_bin: u32,
    base_price: u64,
    token_decimals: u8,
}

impl FeePolicyPricing {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn protocol_cap_bps(&self) -> u16 {
        self.protocol_cap_bps
    }

    pub fn outstanding_settled_tokens(&self) -> u64 {
        self.policy.initial_inventory() - self.spendable_token_reserve
    }

    pub fn effective_sell_fee(&self, max_swap_fee_bps: u16) -> Result<u16, FeePolicyPricingError> {
        self.policy
            .effective_sell_fee(self.protocol_cap_bps, max_swap_fee_bps)
            .map_err(FeePolicyPricingError::Policy)
    }

    pub fn plan_sell(
        &self,
        bins: &[sovereign_engine_math::SellBin],
        max_net_input: u64,
        max_swap_fee_bps: u16,
    ) -> Result<sovereign_engine_math::SellPlan, FeePolicyPricingError> {
        if bins
            .first()
            .is_some_and(|bin| u32::from(bin.index) != self.active_bin)
        {
            return Err(FeePolicyPricingError::Policy(
                sovereign_engine_math::fee_policy::FeePolicyError::Math(
                    sovereign_engine_math::MathError::InvalidBinIndex,
                ),
            ));
        }
        let effective_fee_bps = self.effective_sell_fee(max_swap_fee_bps)?;
        sovereign_engine_math::plan_sell(
            bins,
            max_net_input,
            self.principal_gor_reserve,
            self.base_price,
            self.token_decimals,
            effective_fee_bps,
        )
        .map_err(|error| {
            FeePolicyPricingError::Policy(sovereign_engine_math::fee_policy::FeePolicyError::Math(
                error,
            ))
        })
    }

    pub fn plan_buy(
        &self,
        bins: &[sovereign_engine_math::BuyBin],
        gor_input: u64,
        max_swap_fee_bps: u16,
    ) -> Result<sovereign_engine_math::fee_policy::TieredBuyPlan, FeePolicyPricingError> {
        if bins
            .first()
            .is_some_and(|bin| u32::from(bin.index) != self.active_bin)
        {
            return Err(FeePolicyPricingError::Policy(
                sovereign_engine_math::fee_policy::FeePolicyError::Math(
                    sovereign_engine_math::MathError::InvalidBinIndex,
                ),
            ));
        }
        self.policy
            .plan_buy(bins, &self.buy_request(gor_input, max_swap_fee_bps))
            .map_err(FeePolicyPricingError::Policy)
    }

    fn buy_request(
        &self,
        gor_input: u64,
        max_swap_fee_bps: u16,
    ) -> sovereign_engine_math::fee_policy::TieredBuyRequest {
        sovereign_engine_math::fee_policy::TieredBuyRequest {
            gor_input,
            spendable_token_reserve: self.spendable_token_reserve,
            virtual_gor_offset: self.virtual_gor_offset,
            principal_gor_reserve: self.principal_gor_reserve,
            protocol_cap_bps: self.protocol_cap_bps,
            max_swap_fee_bps,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeePolicyBuyQuoteRequest {
    pub expected_revision: u64,
    pub gor_input: u64,
    pub min_tokens_out: u64,
    pub max_swap_fee_bps: u16,
    pub transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote,
}

impl From<&CoordinatorFeePolicyBuyInstruction> for FeePolicyBuyQuoteRequest {
    fn from(instruction: &CoordinatorFeePolicyBuyInstruction) -> Self {
        let CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
            expected_revision,
            gor_input,
            min_tokens_out,
            max_swap_fee_bps,
            transfer_fee_quote,
        } = instruction;
        Self {
            expected_revision: *expected_revision,
            gor_input: *gor_input,
            min_tokens_out: *min_tokens_out,
            max_swap_fee_bps: *max_swap_fee_bps,
            transfer_fee: *transfer_fee_quote,
        }
    }
}

impl From<&EngineFeePolicyBuyInstruction> for FeePolicyBuyQuoteRequest {
    fn from(instruction: &EngineFeePolicyBuyInstruction) -> Self {
        let EngineFeePolicyBuyInstruction::BuyInventoryFeePolicyV1 {
            expected_revision,
            gor_input,
            min_tokens_out,
            max_swap_fee_bps,
            transfer_fee_quote,
        } = instruction;
        Self {
            expected_revision: *expected_revision,
            gor_input: *gor_input,
            min_tokens_out: *min_tokens_out,
            max_swap_fee_bps: *max_swap_fee_bps,
            transfer_fee: *transfer_fee_quote,
        }
    }
}

impl FeePolicyBuyQuoteRequest {
    pub fn engine_instruction(&self) -> EngineFeePolicyBuyInstruction {
        EngineFeePolicyBuyInstruction::BuyInventoryFeePolicyV1 {
            expected_revision: self.expected_revision,
            gor_input: self.gor_input,
            min_tokens_out: self.min_tokens_out,
            max_swap_fee_bps: self.max_swap_fee_bps,
            transfer_fee_quote: self.transfer_fee,
        }
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "A quote is not a verified receipt or settlement authorization; reauthenticate accounts and fee schedule before execution"]
pub struct FeePolicyBuyQuote {
    plan: sovereign_engine_math::fee_policy::TieredBuyPlan,
    tokens: crate::transfer_fee::TokenTransferAmounts,
    policy_revision: u64,
    transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote,
}

impl FeePolicyBuyQuote {
    pub fn plan(&self) -> &sovereign_engine_math::fee_policy::TieredBuyPlan {
        &self.plan
    }
    pub fn tokens(&self) -> crate::transfer_fee::TokenTransferAmounts {
        self.tokens
    }
    pub fn policy_revision(&self) -> u64 {
        self.policy_revision
    }
    pub fn transfer_fee(&self) -> sovereign_protocol_abi::instructions::TransferFeeQuote {
        self.transfer_fee
    }
}

pub fn quote_fee_policy_buy(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<FeePolicyBuyQuote, FeePolicyPricingError> {
    quote_fee_policy_buy_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

#[derive(Clone, Copy)]
pub struct FeePolicyBuyParties<'borrow, 'trader, 'destination> {
    pub trader: &'borrow AccountInfo<'trader>,
    pub destination: &'borrow AccountInfo<'destination>,
}

#[derive(Debug, PartialEq)]
#[must_use = "Authorization is a current-state preflight, not permission to defer execution; recheck state, transfer and settle atomically"]
pub struct AuthorizedFeePolicyBuy {
    trader: Pubkey,
    tokens: PreparedFeePolicyBuyTokens,
}

impl AuthorizedFeePolicyBuy {
    pub fn trader(&self) -> &Pubkey {
        &self.trader
    }
    pub fn token_preflight(&self) -> &PreparedFeePolicyBuyTokens {
        &self.tokens
    }
}

pub fn prepare_authorized_fee_policy_buy(
    executing_program: &Pubkey,
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    parties: FeePolicyBuyParties<'_, '_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<AuthorizedFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    prepare_authorized_fee_policy_buy_with(
        accounts,
        pages,
        parties,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

#[inline(never)]
fn prepare_authorized_fee_policy_buy_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    parties: FeePolicyBuyParties<'_, '_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<AuthorizedFeePolicyBuy, FeePolicyPricingError> {
    use sovereign_protocol_abi::errors::CoordinatorError;
    if !parties.trader.is_signer {
        return Err(RuntimeError::Program(ProgramError::MissingRequiredSignature).into());
    }
    if !parties.trader.is_writable || parties.trader.executable {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let protocol = load_fee_policy_protocol(accounts.protocol, &ids.coordinator)?;
    let loaded = load_fee_policy_accounts(
        accounts.sovereign,
        accounts.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused).into());
    }
    match loaded.sovereign.lifecycle {
        Lifecycle::Open => (),
        Lifecycle::Paused => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignPaused).into())
        }
        Lifecycle::Closed => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignClosed).into())
        }
    }
    crate::coordinator_sell::validate_trader_access(
        &protocol,
        loaded.sovereign.trading_mode,
        parties.trader.key,
    )?;
    loaded
        .sovereign
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            CoordinatorError::EventSequenceOverflow,
        ))?;
    let tokens = prepare_fee_policy_buy_tokens_with(
        accounts,
        pages,
        FeePolicyBuyDestination {
            account: parties.destination,
            authority: *parties.trader.key,
        },
        ids,
        request,
        read_rent,
        read_epoch,
    )?;
    Ok(AuthorizedFeePolicyBuy {
        trader: *parties.trader.key,
        tokens,
    })
}

fn prepare_fee_policy_buy_pool(
    pool: &EnginePoolV2,
    plan: &sovereign_engine_math::fee_policy::TieredBuyPlan,
) -> Result<EnginePoolV2, RuntimeError> {
    let buy = &plan.buy;
    if pool.pool_state != EngineState::Trading
        || buy.gross_tokens == 0
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
    {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    let mut next = pool.clone();
    next.spendable_token_reserve = pool
        .spendable_token_reserve
        .checked_sub(buy.gross_tokens)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.outstanding_settled_tokens = pool
        .outstanding_settled_tokens
        .checked_add(buy.gross_tokens)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.principal_gor_reserve = pool
        .principal_gor_reserve
        .checked_add(buy.amounts.principal_gor_spent)
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    if next.spendable_token_reserve != buy.spendable_token_reserve
        || next.principal_gor_reserve != buy.principal_gor_reserve
    {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    next.unclaimed_creator_fees = pool
        .unclaimed_creator_fees
        .checked_add(buy.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    next.cumulative_creator_fees_accrued = pool
        .cumulative_creator_fees_accrued
        .checked_add(buy.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    if next
        .cumulative_creator_fees_accrued
        .checked_sub(next.cumulative_creator_fees_claimed)
        != Some(next.unclaimed_creator_fees)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    next.cumulative_gross_buy_token_debits = pool
        .cumulative_gross_buy_token_debits
        .saturating_add(buy.gross_tokens);
    next.active_bin = u32::from(buy.next_active_bin);
    Ok(next)
}

#[derive(Clone, Copy)]
pub struct FeePolicyBuySettlementAccounts<'borrow, 'info> {
    pub gor: FeePolicyBuyGorAccounts<'borrow, 'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

#[derive(Debug, PartialEq)]
#[must_use = "Engine accounting is committed; complete authenticated Coordinator reconciliation and event emission atomically or roll back"]
pub struct SettledFeePolicyBuy {
    movements: VerifiedFeePolicyBuyMovements,
    pre_fee_price: u64,
    effective_price: u64,
    returned: sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1,
    return_data: Vec<u8>,
}

impl SettledFeePolicyBuy {
    pub fn movements(&self) -> &VerifiedFeePolicyBuyMovements {
        &self.movements
    }
    pub fn pre_fee_price(&self) -> u64 {
        self.pre_fee_price
    }
    pub fn effective_price(&self) -> u64 {
        self.effective_price
    }
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1 {
        &self.returned
    }
    pub fn return_data(&self) -> &[u8] {
        &self.return_data
    }
}

#[must_use = "Preparation does not invoke the Engine; capture its runtime return and reconcile exact post-state before Coordinator completion"]
pub struct PreparedFeePolicyBuy {
    coordinator: Pubkey,
    engine: Pubkey,
    sovereign: Pubkey,
    pool: Pubkey,
    request: FeePolicyBuyQuoteRequest,
    expected_return: sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1,
    expected_accounts: Vec<ExpectedPolicyAccount>,
}

#[must_use = "Reconciliation is not a Coordinator commit; recheck current accounts and complete sequence/event updates atomically"]
pub struct VerifiedFeePolicyBuy {
    prepared: PreparedFeePolicyBuy,
}

impl PreparedFeePolicyBuy {
    pub fn expected_return(&self) -> &sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1 {
        &self.expected_return
    }

    pub fn reconcile<'info>(
        self,
        executing_program: &Pubkey,
        accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
        returned: Option<RuntimeReturn<'_>>,
    ) -> Result<VerifiedFeePolicyBuy, FeePolicyPricingError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        let actual =
            decode_engine_return::<sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1>(
                returned,
                &self.engine.to_bytes(),
                &self.sovereign.to_bytes(),
                &self.pool.to_bytes(),
            )
            .map_err(RuntimeError::Return)?;
        if actual != self.expected_return {
            return Err(RuntimeError::Return(ReturnError::SnapshotMismatch).into());
        }
        self.verify_accounts(executing_program, accounts, pages)?;
        Ok(VerifiedFeePolicyBuy { prepared: self })
    }

    fn verify_accounts<'info>(
        &self,
        executing_program: &Pubkey,
        accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<(), FeePolicyPricingError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        let roles = accounts.gor.roles();
        if self.expected_accounts.len() != roles.len() + 1 + pages.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        for (account, expected) in roles
            .iter()
            .copied()
            .chain(core::iter::once(accounts.token_program))
            .chain(pages.iter())
            .zip(&self.expected_accounts)
        {
            expected.verify(account)?;
        }
        Ok(())
    }
}

impl VerifiedFeePolicyBuy {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1 {
        self.prepared.expected_return()
    }

    pub fn verify_current_accounts<'info>(
        &self,
        executing_program: &Pubkey,
        accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<(), FeePolicyPricingError> {
        self.prepared
            .verify_accounts(executing_program, accounts, pages)
    }
}

#[must_use = "The Engine buy has executed; atomically complete Coordinator sequence/events or propagate failure"]
pub struct InvokedFeePolicyBuy {
    verified: VerifiedFeePolicyBuy,
    extra_accounts: [ExpectedPolicyAccount; 3],
}

impl InvokedFeePolicyBuy {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1 {
        self.verified.returned()
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyPricingError> {
        let named = coordinator_fee_policy_buy_accounts(accounts)?;
        self.verified
            .verify_current_accounts(executing_program, named, &accounts[13..])?;
        self.verify_extra_accounts(accounts)
    }

    fn verify_extra_accounts(
        &self,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyPricingError> {
        for (index, expected) in [9, 11, 12].into_iter().zip(&self.extra_accounts) {
            expected.verify(&accounts[index])?;
        }
        Ok(())
    }
}

fn coordinator_fee_policy_buy_accounts<'borrow, 'info>(
    accounts: &'borrow [AccountInfo<'info>],
) -> Result<FeePolicyBuySettlementAccounts<'borrow, 'info>, FeePolicyPricingError> {
    if !(13..=62).contains(&accounts.len()) {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    Ok(FeePolicyBuySettlementAccounts {
        gor: FeePolicyBuyGorAccounts {
            pricing: FeePolicyPricingAccounts {
                protocol: &accounts[1],
                sovereign: &accounts[2],
                pool: &accounts[3],
                gor_vault: &accounts[5],
                token_vault: &accounts[6],
                mint: &accounts[4],
            },
            parties: FeePolicyBuyParties {
                trader: &accounts[0],
                destination: &accounts[7],
            },
            system_program: &accounts[10],
        },
        token_program: &accounts[8],
    })
}

pub fn execute_coordinator_fee_policy_buy(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<BuyInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    execute_coordinator_fee_policy_buy_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

fn execute_coordinator_fee_policy_buy_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_sysvars: impl FnOnce() -> Result<
        (solana_sysvar::rent::Rent, solana_sysvar::clock::Clock),
        RuntimeError,
    >,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<BuyInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let (rent, clock) = read_sysvars()?;
    let invoked = invoke_and_reconcile_fee_policy_buy_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok(rent),
        || Ok(clock.epoch),
        backend,
    )?;
    complete_fee_policy_buy_event(
        executing_program,
        accounts,
        invoked,
        &clock,
        |instruction, infos, seeds| {
            backend
                .invoke_signed(instruction, infos, seeds)
                .map_err(RuntimeError::Program)
        },
    )
}

#[inline(never)]
fn complete_fee_policy_buy_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    mut invoked: InvokedFeePolicyBuy,
    clock: &solana_sysvar::clock::Clock,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), RuntimeError>,
) -> Result<BuyInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    invoked.verify_current_accounts(executing_program, accounts)?;
    let mut sovereign = load_financial_sovereign(&accounts[2], accounts[2].key, executing_program)?;
    sovereign.event_sequence =
        sovereign
            .event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
            ))?;
    let returned = invoked.returned();
    let buy = &returned.buy;
    let snapshot = &buy.snapshot;
    let request = &invoked.verified.prepared.request;
    let event = BuyInventoryFeePolicyExecutedV1 {
        header: SovereignEventHeader {
            event_version: BuyInventoryFeePolicyExecutedV1::VERSION,
            sovereign_id: sovereign.sovereign_id,
            sovereign: accounts[2].key.to_bytes(),
            engine_pool: sovereign.engine_pool,
            sequence: sovereign.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        trader: accounts[0].key.to_bytes(),
        token_mint: sovereign.token_mint,
        token_program: sovereign.token_program,
        trading_mode: sovereign.trading_mode,
        requested_gor_input: buy.requested_gor,
        min_tokens_out: request.min_tokens_out,
        max_swap_fee_bps: request.max_swap_fee_bps,
        gross_gor_transferred: buy.gross_gor_transferred,
        principal_gor_spent: buy.principal_spent,
        engine_fee: buy.engine_fee,
        gor_refunded: buy.gor_refunded,
        net_gor_consumed: buy.net_gor_consumed,
        gross_tokens_debited: buy.gross_tokens_debited,
        token_transfer_fee: buy.token_transfer_fee,
        net_tokens_received: buy.net_tokens_received,
        fee_epoch: buy.fee_epoch,
        fee_bps: buy.fee_bps,
        maximum_fee: buy.maximum_fee,
        policy: returned.policy.clone(),
        protocol_max_swap_fee_bps: returned.protocol_max_swap_fee_bps,
        pre_fee_price: buy.pre_fee_price,
        effective_price: buy.effective_price,
        start_bin: buy.start_bin,
        end_bin: buy.end_bin,
        start_page: buy.start_page,
        end_page: buy.end_page,
        principal_gor_reserve: snapshot.principal_gor_reserve,
        spendable_token_reserve: snapshot.spendable_token_reserve,
        unclaimed_creator_fees: snapshot.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: snapshot.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: snapshot.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: snapshot.outstanding_settled_tokens,
        actual_gor_vault_balance: snapshot.actual_gor_vault_balance,
        actual_spendable_token_vault_balance: snapshot.actual_spendable_token_vault_balance,
        token_vault_withheld_amount: snapshot.token_vault_withheld_amount,
        is_partial: buy.is_partial,
    };
    let next_bytes = sovereign.encode().map_err(RuntimeError::Abi)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&executing_program.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let instruction = solana_instruction::Instruction {
        program_id: *executing_program,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[11].key,
            true
        )],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    {
        let mut target = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if target.len() != next_bytes.len() {
            return Err(RuntimeError::AccountRelationship.into());
        }
        target.copy_from_slice(&next_bytes);
    }
    invoked.verified.prepared.expected_accounts[1].state.data = Some(next_bytes);
    invoke(
        &instruction,
        &[accounts[11].clone(), accounts[12].clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )?;
    invoked.verify_current_accounts(executing_program, accounts)?;
    Ok(event)
}

pub fn process_fee_policy_buy_event_cpi(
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
    BuyInventoryFeePolicyExecutedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

pub fn invoke_and_reconcile_fee_policy_buy(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InvokedFeePolicyBuy, FeePolicyPricingError> {
    invoke_and_reconcile_fee_policy_buy_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
fn invoke_and_reconcile_fee_policy_buy_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<InvokedFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let decoded = CoordinatorFeePolicyBuyInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let named = coordinator_fee_policy_buy_accounts(accounts)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let mut expected: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    expected[9] = ids.engine.to_bytes();
    expected[11] = event.address;
    expected[12] = ids.coordinator.to_bytes();
    crate::validate_runtime_metas(decoded.account_schema(), accounts, &expected)?;
    let request = FeePolicyBuyQuoteRequest::from(&decoded);
    let prepared = prepare_coordinator_fee_policy_buy_with(
        named,
        &accounts[13..],
        ids,
        &request,
        read_rent,
        read_epoch,
    )?;
    let extra_accounts = [
        ExpectedPolicyAccount::capture(&accounts[9])?,
        ExpectedPolicyAccount::capture(&accounts[11])?,
        ExpectedPolicyAccount::capture(&accounts[12])?,
    ];
    let sovereign = load_financial_sovereign(&accounts[2], accounts[2].key, &ids.coordinator)?;
    let sovereign_id = sovereign.sovereign_id.to_le_bytes();
    let bump = [sovereign.bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    let engine = request.engine_instruction();
    let schema = engine.account_schema();
    let mut inner: Vec<_> = [2, 3, 0, 4, 5, 6, 7, 8, 10, 1]
        .iter()
        .map(|index| accounts[*index].clone())
        .chain(accounts[13..].iter().cloned())
        .collect();
    let metas = inner
        .iter()
        .enumerate()
        .map(|(index, account)| {
            let privileges = schema.declared.get(index).map_or(
                sovereign_protocol_abi::privileges::Privileges {
                    signer: false,
                    writable: true,
                },
                |spec| spec.privileges,
            );
            solana_instruction::AccountMeta {
                pubkey: *account.key,
                is_signer: privileges.signer,
                is_writable: privileges.writable,
            }
        })
        .collect();
    let instruction = solana_instruction::Instruction {
        program_id: ids.engine,
        accounts: metas,
        data: engine.encode().map_err(RuntimeError::Abi)?,
    };
    inner.push(accounts[9].clone());
    let returned = crate::cpi::invoke_fee_policy_buy_with(
        backend,
        &instruction,
        &inner,
        &[&seeds],
        &ids.engine,
    )?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let invoked = InvokedFeePolicyBuy {
        verified: prepared.reconcile(executing_program, named, &accounts[13..], view)?,
        extra_accounts,
    };
    invoked.verify_extra_accounts(accounts)?;
    Ok(invoked)
}

pub fn prepare_coordinator_fee_policy_buy<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<PreparedFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    prepare_coordinator_fee_policy_buy_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

fn prepare_coordinator_fee_policy_buy_with<'info>(
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<PreparedFeePolicyBuy, FeePolicyPricingError> {
    if !accounts.gor.pricing.sovereign.is_writable || accounts.gor.pricing.sovereign.is_signer {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let prepared = prepare_fee_policy_buy_execution_with(
        accounts, pages, ids, request, read_rent, read_epoch,
    )?;
    let mut expected_accounts = prepared.expected;
    advance_fee_policy_buy_gor_expectations(
        &mut expected_accounts,
        prepared
            .buy
            .tokens
            .quote
            .plan
            .buy
            .amounts
            .consumed_gor_input,
    )?;
    update_fee_policy_buy_token_expectations(
        &mut expected_accounts,
        accounts.token_program.key,
        &prepared.buy,
        prepared.has_transfer_fee,
    )?;
    for (index, data) in prepared.writes {
        expected_accounts[index].state.data = Some(data);
    }
    Ok(PreparedFeePolicyBuy {
        coordinator: ids.coordinator,
        engine: ids.engine,
        sovereign: *accounts.gor.pricing.sovereign.key,
        pool: *accounts.gor.pricing.pool.key,
        request: *request,
        expected_return: prepared.returned,
        expected_accounts,
    })
}

fn engine_fee_policy_buy_accounts<'borrow, 'info>(
    accounts: &'borrow [AccountInfo<'info>],
) -> Result<FeePolicyBuySettlementAccounts<'borrow, 'info>, FeePolicyPricingError> {
    if !(10..=59).contains(&accounts.len()) {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    Ok(FeePolicyBuySettlementAccounts {
        gor: FeePolicyBuyGorAccounts {
            pricing: FeePolicyPricingAccounts {
                protocol: &accounts[9],
                sovereign: &accounts[0],
                pool: &accounts[1],
                gor_vault: &accounts[4],
                token_vault: &accounts[5],
                mint: &accounts[3],
            },
            parties: FeePolicyBuyParties {
                trader: &accounts[2],
                destination: &accounts[6],
            },
            system_program: &accounts[8],
        },
        token_program: &accounts[7],
    })
}

pub fn execute_engine_fee_policy_buy(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    execute_engine_fee_policy_buy_with(
        executing_program,
        ids,
        accounts,
        data,
        (crate::sysvars::read_rent, || {
            crate::sysvars::read_clock().map(|clock| clock.epoch)
        }),
        solana_cpi::invoke_signed,
        solana_cpi::set_return_data,
    )
}

fn execute_engine_fee_policy_buy_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    (read_rent, read_epoch): (
        impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
        impl FnOnce() -> Result<u64, RuntimeError>,
    ),
    invoke: impl FnMut(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
    publish: impl FnOnce(&[u8]),
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    let instruction = EngineFeePolicyBuyInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let named = engine_fee_policy_buy_accounts(accounts)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    let request = FeePolicyBuyQuoteRequest::from(&instruction);
    publish_fee_policy_buy_with(
        settle_fee_policy_buy_with(
            named,
            &accounts[10..],
            ids,
            &request,
            read_rent,
            read_epoch,
            invoke,
        ),
        publish,
    )
}

pub fn execute_fee_policy_buy<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    publish_fee_policy_buy_with(
        settle_fee_policy_buy(executing_program, accounts, pages, ids, request),
        solana_cpi::set_return_data,
    )
}

fn publish_fee_policy_buy_with(
    settled: Result<SettledFeePolicyBuy, FeePolicyPricingError>,
    publish: impl FnOnce(&[u8]),
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    let settled = settled?;
    publish(settled.return_data());
    Ok(settled)
}

pub fn settle_fee_policy_buy<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    settle_fee_policy_buy_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        solana_cpi::invoke_signed,
    )
}

struct FeePolicyVaultRemainders {
    gor_surplus: u64,
    token_surplus: u64,
    withheld_tokens: u64,
}

impl From<&LoadedFeePolicyVaults> for FeePolicyVaultRemainders {
    fn from(vaults: &LoadedFeePolicyVaults) -> Self {
        Self {
            gor_surplus: vaults.gor_surplus,
            token_surplus: vaults.token_surplus,
            withheld_tokens: vaults.token_balances.withheld_tokens,
        }
    }
}

struct FeePolicySwapVaults {
    pool: EnginePoolV2,
    gor_vault: GorVault,
    remainders: FeePolicyVaultRemainders,
}

#[inline(never)]
fn prepare_fee_policy_swap_vaults(
    pricing: FeePolicyPricingAccounts<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    rent: &solana_sysvar::rent::Rent,
    prepare_pool: impl FnOnce(&EnginePoolV2) -> Result<EnginePoolV2, RuntimeError>,
) -> Result<(FeePolicySwapVaults, u32), RuntimeError> {
    let vaults = load_fee_policy_vaults_with_rent(
        pricing.sovereign,
        pricing.pool,
        pricing.gor_vault,
        pricing.token_vault,
        pricing.mint,
        ids,
        || Ok(rent.clone()),
    )?;
    let remainders = FeePolicyVaultRemainders::from(&vaults);
    let start_bin = vaults.accounts.pool.active_bin;
    let pool = prepare_pool(&vaults.accounts.pool)?;
    let mut gor_vault = vaults.gor_vault;
    gor_vault.accounted_principal_gor = pool.principal_gor_reserve;
    gor_vault.accounted_creator_fees = pool.unclaimed_creator_fees;
    Ok((
        FeePolicySwapVaults {
            pool,
            gor_vault,
            remainders,
        },
        start_bin,
    ))
}

#[inline(never)]
fn verify_fee_policy_vault_remainders(
    pricing: FeePolicyPricingAccounts<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    rent: solana_sysvar::rent::Rent,
    expected: &FeePolicyVaultRemainders,
    added_withheld: u64,
) -> Result<(), RuntimeError> {
    let current = load_fee_policy_vaults_with_rent(
        pricing.sovereign,
        pricing.pool,
        pricing.gor_vault,
        pricing.token_vault,
        pricing.mint,
        ids,
        || Ok(rent),
    )?;
    if current.gor_surplus != expected.gor_surplus
        || current.token_surplus != expected.token_surplus
        || current.token_balances.withheld_tokens
            != expected
                .withheld_tokens
                .checked_add(added_withheld)
                .ok_or(RuntimeError::VaultAccountingMismatch)?
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    Ok(())
}

#[inline(never)]
fn validate_fee_policy_swap_program(
    pricing: FeePolicyPricingAccounts<'_, '_>,
    program: &AccountInfo<'_>,
    ids: &crate::dispatch::ProgramIds,
) -> Result<(), RuntimeError> {
    let loaded = load_fee_policy_accounts(
        pricing.sovereign,
        pricing.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    if program.key.to_bytes() != loaded.pool.token_program
        || !program.executable
        || program.is_signer
        || program.is_writable
    {
        return Err(RuntimeError::WrongProgram);
    }
    Ok(())
}

struct PreparedFeePolicyBuyExecution {
    buy: AuthorizedFeePolicyBuy,
    remainders: FeePolicyVaultRemainders,
    expected: Vec<ExpectedPolicyAccount>,
    writes: Vec<(usize, Vec<u8>)>,
    returned: sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1,
    return_data: Vec<u8>,
    rent: solana_sysvar::rent::Rent,
    has_transfer_fee: bool,
}

#[inline(never)]
fn prepare_fee_policy_buy_execution_with<'info>(
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<PreparedFeePolicyBuyExecution, FeePolicyPricingError> {
    let pricing = accounts.gor.pricing;
    let program = accounts.token_program;
    validate_fee_policy_swap_program(pricing, program, ids)?;
    let mut roles = accounts.gor.roles().to_vec();
    roles.push(program);
    for (index, account) in roles.iter().enumerate() {
        if roles[..index].iter().any(|other| other.key == account.key)
            || pages.iter().any(|page| page.key == account.key)
        {
            return Err(RuntimeError::AccountRelationship.into());
        }
    }
    let gor_accounts = accounts.gor.gor_accounts();
    crate::gor_transfer::validate_buy_gor_roles(
        &gor_accounts,
        &ids.engine,
        accounts.gor.parties.trader.key,
    )?;
    if accounts.gor.system_program.is_signer || accounts.gor.system_program.is_writable {
        return Err(RuntimeError::WrongProgram.into());
    }
    accounts
        .gor
        .parties
        .trader
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(request.gor_input)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    pricing
        .gor_vault
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_add(request.gor_input)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let mint = crate::mint::load_mint(pricing.mint, pricing.mint.key, program.key)?;
    let rent = read_rent()?;
    let epoch = if mint.transfer_fee_config.is_some() {
        read_epoch()?
    } else {
        0
    };
    let buy = prepare_authorized_fee_policy_buy_with(
        pricing,
        pages,
        accounts.gor.parties,
        ids,
        request,
        || Ok(rent.clone()),
        || Ok(epoch),
    )?;
    let plan = buy.tokens.quote.plan();
    let (vaults, start_bin) = prepare_fee_policy_swap_vaults(pricing, ids, &rent, |pool| {
        prepare_fee_policy_buy_pool(pool, plan)
    })?;
    let next = &vaults.pool;
    let next_vault = &vaults.gor_vault;
    let gor_after = pricing
        .gor_vault
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_add(plan.buy.amounts.consumed_gor_input)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let covered_gor = rent
        .minimum_balance(GorVault::LEN)
        .checked_add(next.principal_gor_reserve)
        .and_then(|balance| balance.checked_add(next.unclaimed_creator_fees))
        .and_then(|balance| balance.checked_add(vaults.remainders.gor_surplus))
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    if gor_after != covered_gor {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let pre_fee_price = sovereign_engine_math::price(
        u128::from(plan.buy.amounts.principal_gor_spent),
        plan.buy.gross_tokens,
        next.token_decimals,
    )
    .map_err(RuntimeError::Math)?;
    let effective_price = sovereign_engine_math::price(
        u128::from(plan.buy.amounts.consumed_gor_input),
        buy.tokens.quote.tokens.net,
        next.token_decimals,
    )
    .map_err(RuntimeError::Math)?;
    let expected = ExpectedPolicyAccount::capture_many(&roles, pages, pricing.mint.key)?;
    let [source, _] = buy.tokens.transfer.expected_accounts();
    let mut writes = alloc::vec![
        (
            2,
            sovereign_protocol_abi::encode_account(next).map_err(RuntimeError::Abi)?
        ),
        (
            3,
            sovereign_protocol_abi::encode_account(next_vault).map_err(RuntimeError::Abi)?
        ),
    ];
    let mut changes = plan.buy.changes.iter().peekable();
    for (index, account) in pages.iter().enumerate() {
        let mut page = crate::decode_runtime_bin_array_buffer(account, account.key, &ids.engine)?;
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
                return Err(RuntimeError::BinAccountingMismatch.into());
            }
            bin.tokens_remaining = change.after.tokens_remaining;
            bin.gor_locked = change.after.gor_locked;
            page.set_bin(bin_index, &bin).map_err(RuntimeError::Abi)?;
            changes.next();
        }
        writes.push((roles.len() + index, page.into_bytes()));
    }
    if changes.next().is_some() {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let returned = sovereign_protocol_abi::return_data::BuyInventoryFeePolicyV1 {
        policy: next.fee_policy.clone(),
        protocol_max_swap_fee_bps: load_fee_policy_protocol(pricing.protocol, &ids.coordinator)?
            .max_swap_fee_bps,
        buy: sovereign_protocol_abi::return_data::Buy {
            requested_gor: request.gor_input,
            gross_gor_transferred: request.gor_input,
            principal_spent: plan.buy.amounts.principal_gor_spent,
            engine_fee: plan.buy.amounts.engine_fee,
            gor_refunded: plan.buy.amounts.refunded_gor_input,
            net_gor_consumed: plan.buy.amounts.consumed_gor_input,
            gross_tokens_debited: buy.tokens.quote.tokens.gross,
            token_transfer_fee: buy.tokens.quote.tokens.withheld,
            net_tokens_received: buy.tokens.quote.tokens.net,
            fee_epoch: buy.tokens.quote.transfer_fee.epoch,
            fee_bps: buy.tokens.quote.transfer_fee.basis_points,
            maximum_fee: buy.tokens.quote.transfer_fee.maximum_fee,
            pre_fee_price,
            effective_price,
            start_bin,
            end_bin: next.active_bin,
            start_page: start_bin / 128,
            end_page: next.active_bin / 128,
            is_partial: plan.buy.amounts.consumed_gor_input < request.gor_input,
            snapshot: EngineStateSnapshot {
                principal_gor_reserve: next.principal_gor_reserve,
                spendable_token_reserve: next.spendable_token_reserve,
                unclaimed_creator_fees: next.unclaimed_creator_fees,
                cumulative_creator_fees_accrued: next.cumulative_creator_fees_accrued,
                cumulative_creator_fees_claimed: next.cumulative_creator_fees_claimed,
                outstanding_settled_tokens: next.outstanding_settled_tokens,
                actual_gor_vault_balance: gor_after
                    .checked_sub(rent.minimum_balance(GorVault::LEN))
                    .ok_or(RuntimeError::GorVaultInsolvent)?,
                actual_spendable_token_vault_balance: source.balances.spendable_tokens,
                token_vault_withheld_amount: source.balances.withheld_tokens,
                active_bin: next.active_bin,
                active_page: next.active_bin / 128,
                open_bin_array_count: next.open_bin_array_count,
                open_vault_count: next.open_vault_count,
                pool_state: next.pool_state,
            },
        },
    };
    let return_data = sovereign_protocol_abi::return_data::encode_engine_return(
        &pricing.sovereign.key.to_bytes(),
        &pricing.pool.key.to_bytes(),
        &returned,
    )
    .map_err(RuntimeError::Return)?;
    Ok(PreparedFeePolicyBuyExecution {
        buy,
        remainders: vaults.remainders,
        expected,
        writes,
        returned,
        return_data,
        rent,
        has_transfer_fee: mint.transfer_fee_config.is_some(),
    })
}

fn advance_fee_policy_buy_gor_expectations(
    expected: &mut [ExpectedPolicyAccount],
    amount: u64,
) -> Result<(), RuntimeError> {
    expected[3].state.lamports = expected[3]
        .state
        .lamports
        .checked_add(amount)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    expected[6].state.lamports = expected[6]
        .state
        .lamports
        .checked_sub(amount)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    Ok(())
}

fn update_fee_policy_buy_token_expectations(
    expected: &mut [ExpectedPolicyAccount],
    program: &Pubkey,
    buy: &AuthorizedFeePolicyBuy,
    has_transfer_fee: bool,
) -> Result<(), RuntimeError> {
    let [source, destination] = buy.tokens.transfer.expected_accounts();
    crate::coordinator_sell::update_expected_token(
        &mut expected[4].state,
        program,
        source.balances.spendable_tokens,
        source.balances.withheld_tokens,
        false,
    )?;
    crate::coordinator_sell::update_expected_token(
        &mut expected[7].state,
        program,
        destination.balances.spendable_tokens,
        destination.balances.withheld_tokens,
        has_transfer_fee,
    )
}

#[inline(never)]
fn move_prepared_fee_policy_buy_with<'info>(
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    all: &[&AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    prepared: &mut PreparedFeePolicyBuyExecution,
    mut invoke: impl FnMut(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<crate::gor_transfer::BuyGorTransfer, FeePolicyPricingError> {
    let buy = &prepared.buy;
    let expected = &mut prepared.expected;
    if all.len() != expected.len() {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    advance_fee_policy_buy_gor_expectations(expected, request.gor_input)?;
    let gor_accounts = accounts.gor.gor_accounts();
    let funding = crate::gor_transfer::deposit_buy_gor_amounts_with(
        &gor_accounts,
        &ids.engine,
        request.gor_input,
        buy.tokens.quote.plan.buy.amounts,
        |instruction, infos| invoke(instruction, infos, &[]),
    )?;
    // Reuse the authorized plan only while every dependency matches its staged snapshot.
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    update_fee_policy_buy_token_expectations(
        expected,
        accounts.token_program.key,
        buy,
        prepared.has_transfer_fee,
    )?;
    invoke_prepared_fee_policy_buy_tokens_with(
        FeePolicyBuyTransferAccounts {
            pricing: accounts.gor.pricing,
            parties: accounts.gor.parties,
            token_program: accounts.token_program,
        },
        ids,
        request,
        buy,
        &mut invoke,
    )?;
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    let gor = funding.refund(&ids.engine, &gor_accounts)?;
    expected[3].state.lamports = gor.vault_lamports_after;
    expected[6].state.lamports = gor.trader_lamports_after;
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    Ok(gor)
}

fn settle_fee_policy_buy_with<'info>(
    accounts: FeePolicyBuySettlementAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    mut invoke: impl FnMut(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
    let pricing = accounts.gor.pricing;
    if !pricing.sovereign.is_signer {
        return Err(RuntimeError::Program(ProgramError::MissingRequiredSignature).into());
    }
    let mut prepared = prepare_fee_policy_buy_execution_with(
        accounts, pages, ids, request, read_rent, read_epoch,
    )?;
    let program = accounts.token_program;
    let roles = accounts.gor.roles();
    let all: Vec<_> = roles
        .iter()
        .copied()
        .chain(core::iter::once(program))
        .chain(pages.iter())
        .collect();
    let gor = move_prepared_fee_policy_buy_with(
        accounts,
        &all,
        ids,
        request,
        &mut prepared,
        &mut invoke,
    )?;
    let PreparedFeePolicyBuyExecution {
        buy,
        remainders,
        mut expected,
        writes,
        returned,
        return_data,
        rent,
        ..
    } = prepared;
    let pre_fee_price = returned.buy.pre_fee_price;
    let effective_price = returned.buy.effective_price;
    let movements = VerifiedFeePolicyBuyMovements {
        transfer: VerifiedFeePolicyBuyTransfer { buy },
        gor,
    };
    for (account, state) in all.iter().zip(&expected) {
        state.verify(account)?;
    }
    {
        let mut data = writes
            .iter()
            .map(|(index, _)| {
                all[*index]
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (data, (index, after)) in data.iter().zip(&writes) {
            if expected[*index].state.data.as_deref() != Some(&***data) || data.len() != after.len()
            {
                return Err(RuntimeError::AccountRelationship.into());
            }
        }
        for (data, (_, after)) in data.iter_mut().zip(&writes) {
            data.copy_from_slice(after);
        }
    }
    for (index, after) in writes {
        expected[index].state.data = Some(after);
    }
    for (account, state) in all.iter().zip(&expected) {
        state.verify(account)?;
    }
    verify_fee_policy_vault_remainders(pricing, ids, rent, &remainders, 0)?;
    Ok(SettledFeePolicyBuy {
        movements,
        pre_fee_price,
        effective_price,
        returned,
        return_data,
    })
}

#[derive(Clone, Copy)]
pub struct FeePolicyBuyGorAccounts<'borrow, 'info> {
    pub pricing: FeePolicyPricingAccounts<'borrow, 'info>,
    pub parties: FeePolicyBuyParties<'borrow, 'info, 'info>,
    pub system_program: &'borrow AccountInfo<'info>,
}

impl<'borrow, 'info> FeePolicyBuyGorAccounts<'borrow, 'info> {
    fn roles(&self) -> [&'borrow AccountInfo<'info>; 9] {
        [
            self.pricing.protocol,
            self.pricing.sovereign,
            self.pricing.pool,
            self.pricing.gor_vault,
            self.pricing.token_vault,
            self.pricing.mint,
            self.parties.trader,
            self.parties.destination,
            self.system_program,
        ]
    }

    fn gor_accounts(&self) -> crate::gor_transfer::BuyGorAccounts<'borrow, 'info> {
        crate::gor_transfer::BuyGorAccounts {
            pool: self.pricing.pool,
            vault: self.pricing.gor_vault,
            trader: self.parties.trader,
            system_program: self.system_program,
        }
    }
}

#[must_use = "GOR is deposited but not settled; transfer tokens, reconcile/refund, and commit accounting atomically or roll back"]
pub struct FundedFeePolicyBuy {
    engine: Pubkey,
    buy: AuthorizedFeePolicyBuy,
    funding: crate::gor_transfer::FundedBuyGor,
    expected_accounts: Vec<ExpectedPolicyAccount>,
    has_transfer_fee: bool,
}

#[derive(Debug, PartialEq)]
#[must_use = "Asset movements are verified, but pool/page accounting and Coordinator completion must still commit atomically or roll back"]
pub struct VerifiedFeePolicyBuyMovements {
    transfer: VerifiedFeePolicyBuyTransfer,
    gor: crate::gor_transfer::BuyGorTransfer,
}

impl VerifiedFeePolicyBuyMovements {
    pub fn token_transfer(&self) -> &VerifiedFeePolicyBuyTransfer {
        &self.transfer
    }
    pub fn gor_transfer(&self) -> &crate::gor_transfer::BuyGorTransfer {
        &self.gor
    }
}

impl FundedFeePolicyBuy {
    pub fn quote(&self) -> &FeePolicyBuyQuote {
        self.buy.token_preflight().quote()
    }
    pub fn amounts(&self) -> &sovereign_engine_math::BuyAmounts {
        self.funding.amounts()
    }

    pub fn refund_after_tokens<'info>(
        mut self,
        executing_program: &Pubkey,
        accounts: &FeePolicyBuyGorAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
        transfer: VerifiedFeePolicyBuyTransfer,
    ) -> Result<VerifiedFeePolicyBuyMovements, FeePolicyPricingError> {
        if executing_program != &self.engine {
            return Err(RuntimeError::WrongProgram.into());
        }
        if transfer.buy != self.buy {
            return Err(RuntimeError::TokenSettlementMismatch.into());
        }
        let roles = accounts.roles();
        if self.expected_accounts.len() != roles.len() + pages.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        let [source, destination] = self.buy.tokens.transfer.expected_accounts();
        let token_program = self.expected_accounts[4].state.owner;
        crate::coordinator_sell::update_expected_token(
            &mut self.expected_accounts[4].state,
            &token_program,
            source.balances.spendable_tokens,
            source.balances.withheld_tokens,
            false,
        )?;
        crate::coordinator_sell::update_expected_token(
            &mut self.expected_accounts[7].state,
            &token_program,
            destination.balances.spendable_tokens,
            destination.balances.withheld_tokens,
            self.has_transfer_fee,
        )?;
        for (account, expected) in roles
            .iter()
            .copied()
            .chain(pages.iter())
            .zip(&self.expected_accounts)
        {
            expected.verify(account)?;
        }
        let gor = self
            .funding
            .refund(executing_program, &accounts.gor_accounts())?;
        self.expected_accounts[3].state.lamports = gor.vault_lamports_after;
        self.expected_accounts[6].state.lamports = gor.trader_lamports_after;
        for (account, expected) in roles
            .iter()
            .copied()
            .chain(pages.iter())
            .zip(&self.expected_accounts)
        {
            expected.verify(account)?;
        }
        Ok(VerifiedFeePolicyBuyMovements { transfer, gor })
    }
}

pub fn fund_fee_policy_buy<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicyBuyGorAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<FundedFeePolicyBuy, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    fund_fee_policy_buy_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

#[inline(never)]
fn fund_fee_policy_buy_with<'info>(
    accounts: FeePolicyBuyGorAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
    ) -> Result<(), ProgramError>,
) -> Result<FundedFeePolicyBuy, FeePolicyPricingError> {
    let loaded = load_fee_policy_authority(
        accounts.pricing.sovereign,
        accounts.pricing.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    let roles = accounts.roles();
    if roles[8].key != &solana_system_interface::program::ID
        || !roles[8].executable
        || roles[8].is_signer
        || roles[8].is_writable
    {
        return Err(RuntimeError::WrongProgram.into());
    }
    if roles[..8].iter().any(|account| account.key == roles[8].key)
        || pages.iter().any(|page| page.key == roles[8].key)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let gor_accounts = accounts.gor_accounts();
    let has_transfer_fee = crate::mint::load_mint(roles[5], roles[5].key, roles[5].owner)?
        .transfer_fee_config
        .is_some();
    let buy = prepare_authorized_fee_policy_buy_with(
        accounts.pricing,
        pages,
        accounts.parties,
        ids,
        request,
        read_rent,
        read_epoch,
    )?;
    let amounts = buy.tokens.quote.plan.buy.amounts;
    loaded
        .pool
        .principal_gor_reserve
        .checked_add(amounts.principal_gor_spent)
        .and_then(|principal| {
            loaded
                .pool
                .unclaimed_creator_fees
                .checked_add(amounts.engine_fee)
                .and_then(|fees| principal.checked_add(fees))
        })
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let mut expected_accounts = roles
        .iter()
        .copied()
        .chain(pages.iter())
        .map(|account| ExpectedPolicyAccount::capture_with_mint(account, accounts.pricing.mint.key))
        .collect::<Result<Vec<_>, _>>()?;
    expected_accounts[3].state.lamports = expected_accounts[3]
        .state
        .lamports
        .checked_add(request.gor_input)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    expected_accounts[6].state.lamports = expected_accounts[6]
        .state
        .lamports
        .checked_sub(request.gor_input)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let funding = crate::gor_transfer::deposit_buy_gor_amounts_with(
        &gor_accounts,
        &ids.engine,
        request.gor_input,
        amounts,
        invoke,
    )?;
    for (account, expected) in roles
        .iter()
        .copied()
        .chain(pages.iter())
        .zip(&expected_accounts)
    {
        expected.verify(account)?;
    }
    Ok(FundedFeePolicyBuy {
        engine: ids.engine,
        buy,
        funding,
        expected_accounts,
        has_transfer_fee,
    })
}

pub struct FeePolicyBuyTransferAccounts<'borrow, 'info> {
    pub pricing: FeePolicyPricingAccounts<'borrow, 'info>,
    pub parties: FeePolicyBuyParties<'borrow, 'info, 'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

#[derive(Debug, PartialEq)]
#[must_use = "Complete GOR/bin/pool settlement atomically or propagate an error to roll back this token transfer"]
pub struct VerifiedFeePolicyBuyTransfer {
    buy: AuthorizedFeePolicyBuy,
}

impl VerifiedFeePolicyBuyTransfer {
    pub fn trader(&self) -> &Pubkey {
        self.buy.trader()
    }

    pub fn quote(&self) -> &FeePolicyBuyQuote {
        self.buy.token_preflight().quote()
    }
}

pub fn transfer_fee_policy_buy_tokens<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicyBuyTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<VerifiedFeePolicyBuyTransfer, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    transfer_fee_policy_buy_tokens_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        solana_cpi::invoke_signed,
    )
}

#[inline(never)]
fn transfer_fee_policy_buy_tokens_with<'info>(
    accounts: FeePolicyBuyTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<VerifiedFeePolicyBuyTransfer, FeePolicyPricingError> {
    let pricing = &accounts.pricing;
    let loaded = load_fee_policy_authority(
        pricing.sovereign,
        pricing.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    let program = accounts.token_program;
    if program.key.to_bytes() != loaded.pool.token_program
        || !program.executable
        || program.is_signer
        || program.is_writable
    {
        return Err(RuntimeError::WrongProgram.into());
    }
    let roles = [
        pricing.protocol,
        pricing.sovereign,
        pricing.pool,
        pricing.gor_vault,
        pricing.token_vault,
        pricing.mint,
        accounts.parties.trader,
        accounts.parties.destination,
        program,
    ];
    if roles[..8].iter().any(|account| account.key == program.key)
        || pages.iter().any(|page| page.key == program.key)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let mint = crate::mint::load_mint(pricing.mint, pricing.mint.key, program.key)?;
    let buy = prepare_authorized_fee_policy_buy_with(
        accounts.pricing,
        pages,
        accounts.parties,
        ids,
        request,
        read_rent,
        read_epoch,
    )?;
    let mut expected = roles
        .iter()
        .copied()
        .chain(pages.iter())
        .map(|account| ExpectedPolicyAccount::capture_with_mint(account, pricing.mint.key))
        .collect::<Result<Vec<_>, _>>()?;
    update_fee_policy_buy_token_expectations(
        &mut expected,
        program.key,
        &buy,
        mint.transfer_fee_config.is_some(),
    )?;
    invoke_prepared_fee_policy_buy_tokens_with(accounts, ids, request, &buy, invoke)?;
    for (account, expected) in roles.iter().copied().chain(pages.iter()).zip(expected) {
        expected.verify(account)?;
    }
    Ok(VerifiedFeePolicyBuyTransfer { buy })
}

#[inline(never)]
fn invoke_prepared_fee_policy_buy_tokens_with(
    accounts: FeePolicyBuyTransferAccounts<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    buy: &AuthorizedFeePolicyBuy,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<(), FeePolicyPricingError> {
    let pricing = accounts.pricing;
    let program = accounts.token_program;
    let loaded = load_fee_policy_authority(
        pricing.sovereign,
        pricing.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    let mint = crate::mint::load_mint(pricing.mint, pricing.mint.key, program.key)?;
    let amounts = buy.tokens.transfer.amounts();
    let instruction = crate::token_transfer::build_transfer(
        &crate::token_transfer::WalletTransferRequest {
            source: crate::token_vault::ExpectedWalletTokenAccount {
                address: *pricing.token_vault.key,
                mint: *pricing.mint.key,
                authority: *pricing.pool.key,
                token_program: *program.key,
                kind: crate::token_vault::WalletTokenAccountKind::Trader,
            },
            destination: crate::token_vault::ExpectedWalletTokenAccount {
                address: *accounts.parties.destination.key,
                mint: *pricing.mint.key,
                authority: *buy.trader(),
                token_program: *program.key,
                kind: crate::token_vault::WalletTokenAccountKind::Trader,
            },
            gross: amounts.gross,
            minimum_net: request.min_tokens_out,
            quote: request.transfer_fee,
        },
        mint.base.decimals,
        mint.transfer_fee_config.is_some(),
        amounts.withheld,
    )?;
    let bump = [loaded.pool.bump];
    let seeds: &[&[u8]] = &[b"engine_pool", &loaded.pool.sovereign, &bump];
    invoke(
        &instruction,
        &[
            pricing.token_vault.clone(),
            pricing.mint.clone(),
            accounts.parties.destination.clone(),
            pricing.pool.clone(),
            program.clone(),
        ],
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    Ok(())
}

pub struct FeePolicyBuyDestination<'borrow, 'info> {
    pub account: &'borrow AccountInfo<'info>,
    pub authority: Pubkey,
}

#[derive(Debug, PartialEq)]
#[must_use = "Token preflight is not a transfer receipt; reauthenticate current accounts, authorize the trader and verify the actual transfer before settlement"]
pub struct PreparedFeePolicyBuyTokens {
    quote: FeePolicyBuyQuote,
    transfer: crate::transfer_fee::TokenTransferPlan,
}

impl PreparedFeePolicyBuyTokens {
    pub fn quote(&self) -> &FeePolicyBuyQuote {
        &self.quote
    }
    pub fn transfer_plan(&self) -> &crate::transfer_fee::TokenTransferPlan {
        &self.transfer
    }
}

pub fn prepare_fee_policy_buy_tokens(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    destination: FeePolicyBuyDestination<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
) -> Result<PreparedFeePolicyBuyTokens, FeePolicyPricingError> {
    prepare_fee_policy_buy_tokens_with(
        accounts,
        pages,
        destination,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

fn prepare_fee_policy_buy_tokens_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    destination: FeePolicyBuyDestination<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<PreparedFeePolicyBuyTokens, FeePolicyPricingError> {
    if request.min_tokens_out == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument).into());
    }
    if !destination.account.is_writable
        || destination.account.is_signer
        || !accounts.token_vault.is_writable
        || accounts.token_vault.is_signer
    {
        return Err(RuntimeError::TokenAccountPolicy.into());
    }
    let keys = [
        accounts.protocol.key,
        accounts.sovereign.key,
        accounts.pool.key,
        accounts.gor_vault.key,
        accounts.token_vault.key,
        accounts.mint.key,
    ];
    if destination.account.key == &destination.authority
        || keys.contains(&destination.account.key)
        || keys.contains(&&destination.authority)
        || pages
            .iter()
            .any(|page| page.key == destination.account.key || page.key == &destination.authority)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let rent = read_rent()?;
    let (source_before, destination_before) =
        load_fee_policy_buy_token_snapshots(accounts, destination, ids, &rent)?;
    let (quote, active) =
        quote_fee_policy_buy_and_fee_with(accounts, pages, ids, request, || Ok(rent), read_epoch)?;
    let transfer = active.plan_transfer(quote.tokens.gross, source_before, destination_before)?;
    Ok(PreparedFeePolicyBuyTokens { quote, transfer })
}

#[inline(never)]
fn load_fee_policy_buy_token_snapshots(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    destination: FeePolicyBuyDestination<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    rent: &solana_sysvar::rent::Rent,
) -> Result<
    (
        crate::transfer_fee::TokenAccountSnapshot,
        crate::transfer_fee::TokenAccountSnapshot,
    ),
    FeePolicyPricingError,
> {
    let vaults = load_fee_policy_vaults_with_rent(
        accounts.sovereign,
        accounts.pool,
        accounts.gor_vault,
        accounts.token_vault,
        accounts.mint,
        ids,
        || Ok(rent.clone()),
    )?;
    let pool = &vaults.accounts.pool;
    let destination_before = crate::token_vault::load_wallet_token_snapshot(
        destination.account,
        accounts.mint,
        &crate::token_vault::ExpectedWalletTokenAccount {
            address: *destination.account.key,
            mint: Pubkey::new_from_array(pool.token_mint),
            authority: destination.authority,
            token_program: Pubkey::new_from_array(pool.token_program),
            kind: crate::token_vault::WalletTokenAccountKind::Trader,
        },
    )?;
    let source_before = crate::transfer_fee::TokenAccountSnapshot {
        address: *accounts.token_vault.key,
        balances: vaults.token_balances,
    };
    Ok((source_before, destination_before))
}

fn quote_fee_policy_buy_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<FeePolicyBuyQuote, FeePolicyPricingError> {
    quote_fee_policy_buy_and_fee_with(accounts, pages, ids, request, read_rent, read_epoch)
        .map(|(quote, _)| quote)
}

#[inline(never)]
fn quote_fee_policy_buy_and_fee_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicyBuyQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<(FeePolicyBuyQuote, crate::transfer_fee::ActiveTransferFee), FeePolicyPricingError> {
    if request.min_tokens_out == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument).into());
    }
    let mint = accounts.mint;
    let plan = plan_fee_policy_buy_with_rent(
        accounts,
        pages,
        ids,
        request.expected_revision,
        request.gor_input,
        request.max_swap_fee_bps,
        read_rent,
    )?;
    let active =
        crate::transfer_fee::load_transfer_fee_with_epoch(mint, mint.key, mint.owner, read_epoch)?;
    active.validate_quote(&request.transfer_fee)?;
    let tokens = active.for_gross(plan.buy.gross_tokens)?;
    if tokens.net == 0 {
        return Err(RuntimeError::Math(sovereign_engine_math::MathError::BuyNoFill).into());
    }
    if tokens.net < request.min_tokens_out {
        return Err(RuntimeError::BuySlippageExceeded.into());
    }
    Ok((
        FeePolicyBuyQuote {
            plan,
            tokens,
            policy_revision: request.expected_revision,
            transfer_fee: active.quote(),
        },
        active,
    ))
}

pub fn plan_fee_policy_buy(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
    gor_input: u64,
    max_swap_fee_bps: u16,
) -> Result<sovereign_engine_math::fee_policy::TieredBuyPlan, FeePolicyPricingError> {
    plan_fee_policy_buy_with_rent(
        accounts,
        pages,
        ids,
        expected_revision,
        gor_input,
        max_swap_fee_bps,
        crate::sysvars::read_rent,
    )
}

fn plan_fee_policy_buy_with_rent(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
    gor_input: u64,
    max_swap_fee_bps: u16,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<sovereign_engine_math::fee_policy::TieredBuyPlan, FeePolicyPricingError> {
    let pool = accounts.pool;
    let sovereign = accounts.sovereign;
    let pricing = load_fee_policy_pricing_with_rent(accounts, ids, expected_revision, read_rent)?;
    let bins = crate::bin_pages::validate_buy_pages_v2(
        pool,
        pages,
        &ids.engine,
        &ids.coordinator,
        sovereign.key,
    )?;
    if bins.active_bin != pricing.active_bin {
        return Err(FeePolicyPricingError::Policy(
            sovereign_engine_math::fee_policy::FeePolicyError::Math(
                sovereign_engine_math::MathError::InvalidBinIndex,
            ),
        ));
    }
    bins.plan(
        pages,
        &pricing.policy,
        &pricing.buy_request(gor_input, max_swap_fee_bps),
    )
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeePolicySellQuoteRequest {
    pub expected_revision: u64,
    pub token_input: u64,
    pub min_gor_out: u64,
    pub max_swap_fee_bps: u16,
    pub transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote,
}

impl From<&CoordinatorFeePolicySellInstruction> for FeePolicySellQuoteRequest {
    fn from(instruction: &CoordinatorFeePolicySellInstruction) -> Self {
        let CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
            expected_revision,
            token_input,
            min_gor_out,
            max_swap_fee_bps,
            transfer_fee_quote,
        } = instruction;
        Self {
            expected_revision: *expected_revision,
            token_input: *token_input,
            min_gor_out: *min_gor_out,
            max_swap_fee_bps: *max_swap_fee_bps,
            transfer_fee: *transfer_fee_quote,
        }
    }
}

impl From<&EngineFeePolicySellInstruction> for FeePolicySellQuoteRequest {
    fn from(instruction: &EngineFeePolicySellInstruction) -> Self {
        let EngineFeePolicySellInstruction::SellInventoryFeePolicyV1 {
            expected_revision,
            token_input,
            min_gor_out,
            max_swap_fee_bps,
            transfer_fee_quote,
        } = instruction;
        Self {
            expected_revision: *expected_revision,
            token_input: *token_input,
            min_gor_out: *min_gor_out,
            max_swap_fee_bps: *max_swap_fee_bps,
            transfer_fee: *transfer_fee_quote,
        }
    }
}

impl FeePolicySellQuoteRequest {
    pub fn engine_instruction(&self) -> EngineFeePolicySellInstruction {
        EngineFeePolicySellInstruction::SellInventoryFeePolicyV1 {
            expected_revision: self.expected_revision,
            token_input: self.token_input,
            min_gor_out: self.min_gor_out,
            max_swap_fee_bps: self.max_swap_fee_bps,
            transfer_fee_quote: self.transfer_fee,
        }
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "A sell quote is not authorization or a transfer receipt; reauthenticate the trader, source, state and fee schedule before settlement"]
pub struct FeePolicySellQuote {
    plan: sovereign_engine_math::SellPlan,
    tokens: crate::transfer_fee::TokenTransferAmounts,
    gross_tokens_untransferred: u64,
    policy_revision: u64,
    effective_swap_fee_bps: u16,
    transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote,
}

impl FeePolicySellQuote {
    pub fn plan(&self) -> &sovereign_engine_math::SellPlan {
        &self.plan
    }
    pub fn tokens(&self) -> crate::transfer_fee::TokenTransferAmounts {
        self.tokens
    }
    pub fn gross_tokens_untransferred(&self) -> u64 {
        self.gross_tokens_untransferred
    }
    pub fn policy_revision(&self) -> u64 {
        self.policy_revision
    }
    pub fn effective_swap_fee_bps(&self) -> u16 {
        self.effective_swap_fee_bps
    }
    pub fn transfer_fee(&self) -> sovereign_protocol_abi::instructions::TransferFeeQuote {
        self.transfer_fee
    }
}

#[derive(Clone, Copy)]
pub struct FeePolicySellParties<'borrow, 'trader, 'source> {
    pub trader: &'borrow AccountInfo<'trader>,
    pub source: &'borrow AccountInfo<'source>,
}

#[derive(Debug, PartialEq)]
#[must_use = "Sell preflight is not a transfer receipt; reauthenticate current state and verify actual asset movements before settlement"]
pub struct AuthorizedFeePolicySell {
    trader: Pubkey,
    quote: FeePolicySellQuote,
    transfer: crate::transfer_fee::TokenTransferPlan,
}

impl AuthorizedFeePolicySell {
    pub fn trader(&self) -> &Pubkey {
        &self.trader
    }
    pub fn quote(&self) -> &FeePolicySellQuote {
        &self.quote
    }
    pub fn transfer_plan(&self) -> &crate::transfer_fee::TokenTransferPlan {
        &self.transfer
    }
}

pub fn prepare_authorized_fee_policy_sell(
    executing_program: &Pubkey,
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    parties: FeePolicySellParties<'_, '_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<AuthorizedFeePolicySell, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    prepare_authorized_fee_policy_sell_with(
        accounts,
        pages,
        parties,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

#[inline(never)]
fn prepare_authorized_fee_policy_sell_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    parties: FeePolicySellParties<'_, '_, '_>,
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<AuthorizedFeePolicySell, FeePolicyPricingError> {
    use sovereign_protocol_abi::errors::CoordinatorError;
    if !parties.trader.is_signer {
        return Err(RuntimeError::Program(ProgramError::MissingRequiredSignature).into());
    }
    if !parties.trader.is_writable || parties.trader.executable {
        return Err(RuntimeError::AccountRelationship.into());
    }
    if !parties.source.is_writable
        || parties.source.is_signer
        || !accounts.token_vault.is_writable
        || accounts.token_vault.is_signer
    {
        return Err(RuntimeError::TokenAccountPolicy.into());
    }
    let keys = [
        accounts.protocol.key,
        accounts.sovereign.key,
        accounts.pool.key,
        accounts.gor_vault.key,
        accounts.token_vault.key,
        accounts.mint.key,
    ];
    if parties.trader.key == parties.source.key
        || keys.contains(&parties.trader.key)
        || keys.contains(&parties.source.key)
        || pages
            .iter()
            .any(|page| page.key == parties.trader.key || page.key == parties.source.key)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let protocol = load_fee_policy_protocol(accounts.protocol, &ids.coordinator)?;
    let rent = read_rent()?;
    let vaults = load_fee_policy_vaults_with_rent(
        accounts.sovereign,
        accounts.pool,
        accounts.gor_vault,
        accounts.token_vault,
        accounts.mint,
        ids,
        || Ok(rent.clone()),
    )?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused).into());
    }
    match vaults.accounts.sovereign.lifecycle {
        Lifecycle::Open => (),
        Lifecycle::Paused => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignPaused).into())
        }
        Lifecycle::Closed => {
            return Err(RuntimeError::Coordinator(CoordinatorError::SovereignClosed).into())
        }
    }
    crate::coordinator_sell::validate_trader_access(
        &protocol,
        vaults.accounts.sovereign.trading_mode,
        parties.trader.key,
    )?;
    vaults
        .accounts
        .sovereign
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            CoordinatorError::EventSequenceOverflow,
        ))?;
    let pool = &vaults.accounts.pool;
    let source = crate::token_vault::load_wallet_token_snapshot(
        parties.source,
        accounts.mint,
        &crate::token_vault::ExpectedWalletTokenAccount {
            address: *parties.source.key,
            mint: Pubkey::new_from_array(pool.token_mint),
            authority: *parties.trader.key,
            token_program: Pubkey::new_from_array(pool.token_program),
            kind: crate::token_vault::WalletTokenAccountKind::Trader,
        },
    )?;
    let destination = crate::transfer_fee::TokenAccountSnapshot {
        address: *accounts.token_vault.key,
        balances: vaults.token_balances,
    };
    let (quote, active) =
        quote_fee_policy_sell_and_fee_with(accounts, pages, ids, request, || Ok(rent), read_epoch)?;
    let transfer = active
        .plan_exact_net_transfer(
            quote.plan.net_tokens,
            request.token_input,
            source,
            destination,
        )
        .map_err(|error| {
            if error == RuntimeError::TokenCreditOverflow {
                RuntimeError::TokenSurplusRequiresSweep
            } else {
                error
            }
        })?;
    Ok(AuthorizedFeePolicySell {
        trader: *parties.trader.key,
        quote,
        transfer,
    })
}

#[derive(Clone, Copy)]
pub struct FeePolicySellTransferAccounts<'borrow, 'info> {
    pub pricing: FeePolicyPricingAccounts<'borrow, 'info>,
    pub parties: FeePolicySellParties<'borrow, 'info, 'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

impl<'borrow, 'info> FeePolicySellTransferAccounts<'borrow, 'info> {
    fn roles(&self) -> [&'borrow AccountInfo<'info>; 9] {
        [
            self.pricing.protocol,
            self.pricing.sovereign,
            self.pricing.pool,
            self.pricing.gor_vault,
            self.pricing.token_vault,
            self.pricing.mint,
            self.parties.trader,
            self.parties.source,
            self.token_program,
        ]
    }
}

#[derive(Debug, PartialEq)]
#[must_use = "Complete GOR/bin/pool settlement atomically or propagate an error to roll back this token transfer"]
pub struct VerifiedFeePolicySellTransfer {
    engine: Pubkey,
    sell: AuthorizedFeePolicySell,
    expected_accounts: Vec<ExpectedPolicyAccount>,
    gor_vault_lamports_after: u64,
    trader_lamports_after: u64,
}

#[derive(Debug, PartialEq)]
#[must_use = "Token movement and GOR payout are verified; commit pool/page accounting and Coordinator completion atomically or roll back"]
pub struct VerifiedFeePolicySellMovements {
    transfer: VerifiedFeePolicySellTransfer,
}

impl VerifiedFeePolicySellMovements {
    pub fn token_transfer(&self) -> &VerifiedFeePolicySellTransfer {
        &self.transfer
    }

    pub fn net_gor_paid(&self) -> u64 {
        self.transfer.quote().plan().amounts.net_gor_output
    }

    pub fn gor_vault_lamports_after(&self) -> u64 {
        self.transfer.gor_vault_lamports_after
    }

    pub fn trader_lamports_after(&self) -> u64 {
        self.transfer.trader_lamports_after
    }
}

impl VerifiedFeePolicySellTransfer {
    pub fn trader(&self) -> &Pubkey {
        self.sell.trader()
    }

    pub fn quote(&self) -> &FeePolicySellQuote {
        self.sell.quote()
    }

    fn verify_accounts<'info>(
        &self,
        accounts: &FeePolicySellTransferAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<(), FeePolicyPricingError> {
        let roles = accounts.roles();
        if self.expected_accounts.len() != roles.len() + pages.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        for (account, expected) in roles
            .iter()
            .copied()
            .chain(pages.iter())
            .zip(&self.expected_accounts)
        {
            expected.verify(account)?;
        }
        Ok(())
    }

    pub fn pay_gor<'info>(
        mut self,
        executing_program: &Pubkey,
        accounts: &FeePolicySellTransferAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<VerifiedFeePolicySellMovements, FeePolicyPricingError> {
        if executing_program != &self.engine {
            return Err(RuntimeError::WrongProgram.into());
        }
        self.verify_accounts(accounts, pages)?;
        let mut vault_balance = accounts
            .pricing
            .gor_vault
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        let mut trader_balance = accounts
            .parties
            .trader
            .try_borrow_mut_lamports()
            .map_err(RuntimeError::Program)?;
        if **vault_balance != self.expected_accounts[3].state.lamports
            || **trader_balance != self.expected_accounts[6].state.lamports
        {
            return Err(RuntimeError::AccountRelationship.into());
        }
        **vault_balance = self.gor_vault_lamports_after;
        **trader_balance = self.trader_lamports_after;
        drop(trader_balance);
        drop(vault_balance);
        self.expected_accounts[3].state.lamports = self.gor_vault_lamports_after;
        self.expected_accounts[6].state.lamports = self.trader_lamports_after;
        self.verify_accounts(accounts, pages)?;
        Ok(VerifiedFeePolicySellMovements { transfer: self })
    }
}

pub fn transfer_fee_policy_sell_tokens<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<VerifiedFeePolicySellTransfer, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    transfer_fee_policy_sell_tokens_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        solana_cpi::invoke_signed,
    )
}

#[inline(never)]
fn transfer_fee_policy_sell_tokens_with<'info>(
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<VerifiedFeePolicySellTransfer, FeePolicyPricingError> {
    let pricing = &accounts.pricing;
    let loaded = load_fee_policy_authority(
        pricing.sovereign,
        pricing.pool,
        &ids.engine,
        &ids.coordinator,
    )?;
    let program = accounts.token_program;
    if program.key.to_bytes() != loaded.pool.token_program
        || !program.executable
        || program.is_signer
        || program.is_writable
    {
        return Err(RuntimeError::WrongProgram.into());
    }
    let roles = accounts.roles();
    if roles[..8].iter().any(|account| account.key == program.key)
        || pages.iter().any(|page| page.key == program.key)
    {
        return Err(RuntimeError::AccountRelationship.into());
    }
    if !pricing.gor_vault.is_writable || pricing.gor_vault.is_signer {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData).into());
    }
    let mint = crate::mint::load_mint(pricing.mint, pricing.mint.key, program.key)?;
    let rent = read_rent()?;
    let sell = prepare_authorized_fee_policy_sell_with(
        accounts.pricing,
        pages,
        accounts.parties,
        ids,
        request,
        || Ok(rent.clone()),
        read_epoch,
    )?;
    let plan = sell.quote().plan();
    let principal_after = loaded
        .pool
        .principal_gor_reserve
        .checked_sub(plan.gross_gor_payout)
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    let fees_after = loaded
        .pool
        .unclaimed_creator_fees
        .checked_add(plan.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    loaded
        .pool
        .cumulative_creator_fees_accrued
        .checked_add(plan.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    if plan
        .amounts
        .net_gor_output
        .checked_add(plan.amounts.engine_fee)
        != Some(plan.gross_gor_payout)
    {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let gor_before = pricing
        .gor_vault
        .try_lamports()
        .map_err(RuntimeError::Program)?;
    let rent_minimum = rent.minimum_balance(GorVault::LEN);
    let surplus = gor_before
        .checked_sub(rent_minimum)
        .and_then(|balance| balance.checked_sub(loaded.pool.principal_gor_reserve))
        .and_then(|balance| balance.checked_sub(loaded.pool.unclaimed_creator_fees))
        .ok_or(RuntimeError::VaultAccountingMismatch)?;
    let gor_vault_lamports_after = gor_before
        .checked_sub(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let trader_lamports_after = accounts
        .parties
        .trader
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_add(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let expected_gor = rent_minimum
        .checked_add(principal_after)
        .and_then(|balance| balance.checked_add(fees_after))
        .and_then(|balance| balance.checked_add(surplus))
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    if gor_vault_lamports_after != expected_gor {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let mut expected = ExpectedPolicyAccount::capture_many(&roles, pages, pricing.mint.key)?;
    update_fee_policy_sell_token_expectations(
        &mut expected,
        program.key,
        &sell,
        mint.transfer_fee_config.is_some(),
    )?;
    invoke_prepared_fee_policy_sell_tokens_with(accounts, request, &sell, invoke)?;
    for (account, expected) in roles.iter().copied().chain(pages.iter()).zip(&expected) {
        expected.verify(account)?;
    }
    Ok(VerifiedFeePolicySellTransfer {
        engine: ids.engine,
        sell,
        expected_accounts: expected,
        gor_vault_lamports_after,
        trader_lamports_after,
    })
}

fn update_fee_policy_sell_token_expectations(
    expected: &mut [ExpectedPolicyAccount],
    program: &Pubkey,
    sell: &AuthorizedFeePolicySell,
    has_transfer_fee: bool,
) -> Result<(), RuntimeError> {
    let [source_after, destination_after] = sell.transfer_plan().expected_accounts();
    crate::coordinator_sell::update_expected_token(
        &mut expected[7].state,
        program,
        source_after.balances.spendable_tokens,
        source_after.balances.withheld_tokens,
        false,
    )?;
    crate::coordinator_sell::update_expected_token(
        &mut expected[4].state,
        program,
        destination_after.balances.spendable_tokens,
        destination_after.balances.withheld_tokens,
        has_transfer_fee,
    )
}

#[inline(never)]
fn invoke_prepared_fee_policy_sell_tokens_with(
    accounts: FeePolicySellTransferAccounts<'_, '_>,
    request: &FeePolicySellQuoteRequest,
    sell: &AuthorizedFeePolicySell,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<(), FeePolicyPricingError> {
    let roles = accounts.roles();
    let program = accounts.token_program;
    let mint = crate::mint::load_mint(roles[5], roles[5].key, program.key)?;
    let amounts = sell.transfer_plan().amounts();
    let instruction = crate::token_transfer::build_transfer(
        &crate::token_transfer::WalletTransferRequest {
            source: crate::token_vault::ExpectedWalletTokenAccount {
                address: *roles[7].key,
                mint: *roles[5].key,
                authority: *sell.trader(),
                token_program: *program.key,
                kind: crate::token_vault::WalletTokenAccountKind::Trader,
            },
            destination: crate::token_vault::ExpectedWalletTokenAccount {
                address: *roles[4].key,
                mint: *roles[5].key,
                authority: *roles[2].key,
                token_program: *program.key,
                kind: crate::token_vault::WalletTokenAccountKind::Trader,
            },
            gross: amounts.gross,
            minimum_net: amounts.net,
            quote: request.transfer_fee,
        },
        mint.base.decimals,
        mint.transfer_fee_config.is_some(),
        amounts.withheld,
    )?;
    invoke(
        &instruction,
        &[
            roles[7].clone(),
            roles[5].clone(),
            roles[4].clone(),
            roles[6].clone(),
            program.clone(),
        ],
        &[],
    )
    .map_err(RuntimeError::Program)?;
    Ok(())
}

fn prepare_fee_policy_sell_pool(
    pool: &EnginePoolV2,
    plan: &sovereign_engine_math::SellPlan,
) -> Result<EnginePoolV2, RuntimeError> {
    if pool.pool_state != EngineState::Trading
        || plan.net_tokens == 0
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
    {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    let mut next = pool.clone();
    next.spendable_token_reserve = pool
        .spendable_token_reserve
        .checked_add(plan.net_tokens)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.outstanding_settled_tokens = pool
        .outstanding_settled_tokens
        .checked_sub(plan.net_tokens)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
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
        .checked_add(plan.amounts.engine_fee)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    if next
        .cumulative_creator_fees_accrued
        .checked_sub(next.cumulative_creator_fees_claimed)
        != Some(next.unclaimed_creator_fees)
    {
        return Err(RuntimeError::AccountRelationship);
    }
    next.cumulative_net_sell_token_credits = pool
        .cumulative_net_sell_token_credits
        .saturating_add(plan.net_tokens);
    next.active_bin = u32::from(
        plan.next_active_bin
            .ok_or(RuntimeError::SellCursorUnresolved)?,
    );
    Ok(next)
}

struct PreparedFeePolicySellExecution {
    sell: AuthorizedFeePolicySell,
    remainders: FeePolicyVaultRemainders,
    expected: Vec<ExpectedPolicyAccount>,
    writes: Vec<(usize, Vec<u8>)>,
    rent: solana_sysvar::rent::Rent,
    has_transfer_fee: bool,
    pre_fee_price: u64,
    effective_price: u64,
    returned: sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1,
    return_data: Vec<u8>,
}

#[derive(Debug, PartialEq)]
#[must_use = "Engine accounting is committed; complete authenticated Coordinator reconciliation and event emission atomically or roll back"]
pub struct SettledFeePolicySell {
    movements: VerifiedFeePolicySellMovements,
    pre_fee_price: u64,
    effective_price: u64,
    returned: sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1,
    return_data: Vec<u8>,
}

impl SettledFeePolicySell {
    pub fn movements(&self) -> &VerifiedFeePolicySellMovements {
        &self.movements
    }
    pub fn pre_fee_price(&self) -> u64 {
        self.pre_fee_price
    }
    pub fn effective_price(&self) -> u64 {
        self.effective_price
    }
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1 {
        &self.returned
    }
    pub fn return_data(&self) -> &[u8] {
        &self.return_data
    }
}

#[must_use = "Preparation does not invoke the Engine; capture its runtime return and reconcile exact post-state before Coordinator completion"]
pub struct PreparedFeePolicySell {
    coordinator: Pubkey,
    engine: Pubkey,
    sovereign: Pubkey,
    pool: Pubkey,
    request: FeePolicySellQuoteRequest,
    expected_return: sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1,
    expected_accounts: Vec<ExpectedPolicyAccount>,
}

#[must_use = "Reconciliation is not a Coordinator commit; recheck current accounts and complete sequence/event updates atomically"]
pub struct VerifiedFeePolicySell {
    prepared: PreparedFeePolicySell,
}

impl PreparedFeePolicySell {
    pub fn expected_return(
        &self,
    ) -> &sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1 {
        &self.expected_return
    }

    pub fn reconcile<'info>(
        self,
        executing_program: &Pubkey,
        accounts: FeePolicySellTransferAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
        returned: Option<RuntimeReturn<'_>>,
    ) -> Result<VerifiedFeePolicySell, FeePolicyPricingError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        let actual =
            decode_engine_return::<sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1>(
                returned,
                &self.engine.to_bytes(),
                &self.sovereign.to_bytes(),
                &self.pool.to_bytes(),
            )
            .map_err(RuntimeError::Return)?;
        if actual != self.expected_return {
            return Err(RuntimeError::Return(ReturnError::SnapshotMismatch).into());
        }
        self.verify_accounts(executing_program, accounts, pages)?;
        Ok(VerifiedFeePolicySell { prepared: self })
    }

    fn verify_accounts<'info>(
        &self,
        executing_program: &Pubkey,
        accounts: FeePolicySellTransferAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<(), FeePolicyPricingError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        let roles = accounts.roles();
        if self.expected_accounts.len() != roles.len() + pages.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        for (account, expected) in roles
            .iter()
            .copied()
            .chain(pages.iter())
            .zip(&self.expected_accounts)
        {
            expected.verify(account)?;
        }
        Ok(())
    }
}

impl VerifiedFeePolicySell {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1 {
        self.prepared.expected_return()
    }

    pub fn verify_current_accounts<'info>(
        &self,
        executing_program: &Pubkey,
        accounts: FeePolicySellTransferAccounts<'_, 'info>,
        pages: &[AccountInfo<'info>],
    ) -> Result<(), FeePolicyPricingError> {
        self.prepared
            .verify_accounts(executing_program, accounts, pages)
    }
}

#[must_use = "The Engine sell has executed; atomically complete Coordinator sequence/events or propagate failure"]
pub struct InvokedFeePolicySell {
    verified: VerifiedFeePolicySell,
    extra_accounts: [ExpectedPolicyAccount; 3],
}

impl InvokedFeePolicySell {
    pub fn returned(&self) -> &sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1 {
        self.verified.returned()
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyPricingError> {
        let named = coordinator_fee_policy_sell_accounts(accounts)?;
        self.verified
            .verify_current_accounts(executing_program, named, &accounts[12..])?;
        self.verify_extra_accounts(accounts)
    }

    fn verify_extra_accounts(
        &self,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyPricingError> {
        for (index, expected) in [9, 10, 11].into_iter().zip(&self.extra_accounts) {
            expected.verify(&accounts[index])?;
        }
        Ok(())
    }
}

fn coordinator_fee_policy_sell_accounts<'borrow, 'info>(
    accounts: &'borrow [AccountInfo<'info>],
) -> Result<FeePolicySellTransferAccounts<'borrow, 'info>, FeePolicyPricingError> {
    if !(12..=61).contains(&accounts.len()) {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    Ok(FeePolicySellTransferAccounts {
        pricing: FeePolicyPricingAccounts {
            protocol: &accounts[1],
            sovereign: &accounts[2],
            pool: &accounts[3],
            gor_vault: &accounts[5],
            token_vault: &accounts[6],
            mint: &accounts[4],
        },
        parties: FeePolicySellParties {
            trader: &accounts[0],
            source: &accounts[7],
        },
        token_program: &accounts[8],
    })
}

pub fn execute_coordinator_fee_policy_sell(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SellInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    execute_coordinator_fee_policy_sell_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

fn execute_coordinator_fee_policy_sell_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_sysvars: impl FnOnce() -> Result<
        (solana_sysvar::rent::Rent, solana_sysvar::clock::Clock),
        RuntimeError,
    >,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<SellInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let (rent, clock) = read_sysvars()?;
    let invoked = invoke_and_reconcile_fee_policy_sell_with(
        executing_program,
        ids,
        accounts,
        data,
        || Ok(rent),
        || Ok(clock.epoch),
        backend,
    )?;
    complete_fee_policy_sell_event(
        executing_program,
        accounts,
        invoked,
        &clock,
        |instruction, infos, seeds| {
            backend
                .invoke_signed(instruction, infos, seeds)
                .map_err(RuntimeError::Program)
        },
    )
}

#[inline(never)]
fn complete_fee_policy_sell_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    mut invoked: InvokedFeePolicySell,
    clock: &solana_sysvar::clock::Clock,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), RuntimeError>,
) -> Result<SellInventoryFeePolicyExecutedV1, FeePolicyPricingError> {
    invoked.verify_current_accounts(executing_program, accounts)?;
    let mut sovereign = load_financial_sovereign(&accounts[2], accounts[2].key, executing_program)?;
    sovereign.event_sequence =
        sovereign
            .event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
            ))?;
    let returned = invoked.returned();
    let sell = &returned.sell;
    let snapshot = &sell.snapshot;
    let request = &invoked.verified.prepared.request;
    let event = SellInventoryFeePolicyExecutedV1 {
        header: SovereignEventHeader {
            event_version: SellInventoryFeePolicyExecutedV1::VERSION,
            sovereign_id: sovereign.sovereign_id,
            sovereign: accounts[2].key.to_bytes(),
            engine_pool: sovereign.engine_pool,
            sequence: sovereign.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        trader: accounts[0].key.to_bytes(),
        token_mint: sovereign.token_mint,
        token_program: sovereign.token_program,
        trading_mode: sovereign.trading_mode,
        requested_gross_tokens: sell.requested_gross_tokens,
        min_gor_out: request.min_gor_out,
        max_swap_fee_bps: request.max_swap_fee_bps,
        gross_tokens_debited: sell.gross_tokens_debited,
        token_transfer_fee: sell.token_transfer_fee,
        net_tokens_credited: sell.net_tokens_credited,
        gross_tokens_untransferred: sell.gross_tokens_untransferred,
        fee_epoch: sell.fee_epoch,
        fee_bps: sell.fee_bps,
        maximum_fee: sell.maximum_fee,
        gross_gor_payout: sell.gross_gor_payout,
        engine_fee: sell.engine_fee,
        net_gor_received: sell.net_gor_received,
        policy: returned.policy.clone(),
        protocol_max_swap_fee_bps: returned.protocol_max_swap_fee_bps,
        pre_fee_price: sell.pre_fee_price,
        effective_price: sell.effective_price,
        start_bin: sell.start_bin,
        end_bin: sell.end_bin,
        start_page: sell.start_page,
        end_page: sell.end_page,
        principal_gor_reserve: snapshot.principal_gor_reserve,
        spendable_token_reserve: snapshot.spendable_token_reserve,
        unclaimed_creator_fees: snapshot.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: snapshot.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: snapshot.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: snapshot.outstanding_settled_tokens,
        actual_gor_vault_balance: snapshot.actual_gor_vault_balance,
        actual_spendable_token_vault_balance: snapshot.actual_spendable_token_vault_balance,
        token_vault_withheld_amount: snapshot.token_vault_withheld_amount,
        is_partial: sell.is_partial,
    };
    let next_bytes = sovereign.encode().map_err(RuntimeError::Abi)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&executing_program.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let instruction = solana_instruction::Instruction {
        program_id: *executing_program,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[10].key,
            true
        )],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    {
        let mut target = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if target.len() != next_bytes.len() {
            return Err(RuntimeError::AccountRelationship.into());
        }
        target.copy_from_slice(&next_bytes);
    }
    invoked.verified.prepared.expected_accounts[1].state.data = Some(next_bytes);
    invoke(
        &instruction,
        &[accounts[10].clone(), accounts[11].clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )?;
    invoked.verify_current_accounts(executing_program, accounts)?;
    Ok(event)
}

pub fn process_fee_policy_sell_event_cpi(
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
    SellInventoryFeePolicyExecutedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

pub fn invoke_and_reconcile_fee_policy_sell(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InvokedFeePolicySell, FeePolicyPricingError> {
    invoke_and_reconcile_fee_policy_sell_with(
        executing_program,
        ids,
        accounts,
        data,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
fn invoke_and_reconcile_fee_policy_sell_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<InvokedFeePolicySell, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let decoded = CoordinatorFeePolicySellInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let named = coordinator_fee_policy_sell_accounts(accounts)?;
    let event = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let mut expected: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    expected[9] = ids.engine.to_bytes();
    expected[10] = event.address;
    expected[11] = ids.coordinator.to_bytes();
    crate::validate_runtime_metas(decoded.account_schema(), accounts, &expected)?;
    let request = FeePolicySellQuoteRequest::from(&decoded);
    let prepared = prepare_coordinator_fee_policy_sell_with(
        named,
        &accounts[12..],
        ids,
        &request,
        read_rent,
        read_epoch,
    )?;
    let extra_accounts = [
        ExpectedPolicyAccount::capture(&accounts[9])?,
        ExpectedPolicyAccount::capture(&accounts[10])?,
        ExpectedPolicyAccount::capture(&accounts[11])?,
    ];
    let sovereign = load_financial_sovereign(&accounts[2], accounts[2].key, &ids.coordinator)?;
    let sovereign_id = sovereign.sovereign_id.to_le_bytes();
    let bump = [sovereign.bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    let engine = request.engine_instruction();
    let schema = engine.account_schema();
    let mut inner: Vec<_> = [2, 3, 0, 4, 5, 6, 7, 8, 1]
        .iter()
        .map(|index| accounts[*index].clone())
        .chain(accounts[12..].iter().cloned())
        .collect();
    let metas = inner
        .iter()
        .enumerate()
        .map(|(index, account)| {
            let privileges = schema.declared.get(index).map_or(
                sovereign_protocol_abi::privileges::Privileges {
                    signer: false,
                    writable: true,
                },
                |spec| spec.privileges,
            );
            solana_instruction::AccountMeta {
                pubkey: *account.key,
                is_signer: privileges.signer,
                is_writable: privileges.writable,
            }
        })
        .collect();
    let instruction = solana_instruction::Instruction {
        program_id: ids.engine,
        accounts: metas,
        data: engine.encode().map_err(RuntimeError::Abi)?,
    };
    inner.push(accounts[9].clone());
    let returned = crate::cpi::invoke_fee_policy_sell_with(
        backend,
        &instruction,
        &inner,
        &[&seeds],
        &ids.engine,
    )?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    let invoked = InvokedFeePolicySell {
        verified: prepared.reconcile(executing_program, named, &accounts[12..], view)?,
        extra_accounts,
    };
    invoked.verify_extra_accounts(accounts)?;
    Ok(invoked)
}

pub fn prepare_coordinator_fee_policy_sell<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<PreparedFeePolicySell, FeePolicyPricingError> {
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    prepare_coordinator_fee_policy_sell_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

fn prepare_coordinator_fee_policy_sell_with<'info>(
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<PreparedFeePolicySell, FeePolicyPricingError> {
    if !accounts.pricing.sovereign.is_writable || accounts.pricing.sovereign.is_signer {
        return Err(RuntimeError::AccountRelationship.into());
    }
    let mut prepared = prepare_fee_policy_sell_execution_with(
        accounts, pages, ids, request, read_rent, read_epoch,
    )?;
    update_fee_policy_sell_token_expectations(
        &mut prepared.expected,
        accounts.token_program.key,
        &prepared.sell,
        prepared.has_transfer_fee,
    )?;
    advance_fee_policy_sell_gor_expectations(
        &mut prepared.expected,
        prepared.sell.quote().plan().amounts.net_gor_output,
    )?;
    let mut expected_accounts = prepared.expected;
    for (index, data) in prepared.writes {
        expected_accounts[index].state.data = Some(data);
    }
    Ok(PreparedFeePolicySell {
        coordinator: ids.coordinator,
        engine: ids.engine,
        sovereign: *accounts.pricing.sovereign.key,
        pool: *accounts.pricing.pool.key,
        request: *request,
        expected_return: prepared.returned,
        expected_accounts,
    })
}

#[inline(never)]
fn prepare_fee_policy_sell_execution_with<'info>(
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<PreparedFeePolicySellExecution, FeePolicyPricingError> {
    let pricing = accounts.pricing;
    let program = accounts.token_program;
    validate_fee_policy_swap_program(pricing, program, ids)?;
    let roles = accounts.roles();
    for (index, account) in roles.iter().enumerate() {
        if roles[..index].iter().any(|other| other.key == account.key)
            || pages.iter().any(|page| page.key == account.key)
        {
            return Err(RuntimeError::AccountRelationship.into());
        }
    }
    if !pricing.pool.is_writable
        || pricing.pool.is_signer
        || !pricing.gor_vault.is_writable
        || pricing.gor_vault.is_signer
    {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData).into());
    }
    let mint = crate::mint::load_mint(pricing.mint, pricing.mint.key, program.key)?;
    let rent = read_rent()?;
    let epoch = if mint.transfer_fee_config.is_some() {
        read_epoch()?
    } else {
        0
    };
    let sell = prepare_authorized_fee_policy_sell_with(
        pricing,
        pages,
        accounts.parties,
        ids,
        request,
        || Ok(rent.clone()),
        || Ok(epoch),
    )?;
    let plan = sell.quote().plan();
    let (vaults, start_bin) = prepare_fee_policy_swap_vaults(pricing, ids, &rent, |pool| {
        prepare_fee_policy_sell_pool(pool, plan)
    })?;
    let next = &vaults.pool;
    let next_vault = &vaults.gor_vault;
    let expected = ExpectedPolicyAccount::capture_many(&roles, pages, pricing.mint.key)?;
    let gor_vault_lamports_after = expected[3]
        .state
        .lamports
        .checked_sub(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    expected[6]
        .state
        .lamports
        .checked_add(plan.amounts.net_gor_output)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let covered_gor = rent
        .minimum_balance(GorVault::LEN)
        .checked_add(next.principal_gor_reserve)
        .and_then(|balance| balance.checked_add(next.unclaimed_creator_fees))
        .and_then(|balance| balance.checked_add(vaults.remainders.gor_surplus))
        .ok_or(RuntimeError::BinAccountingMismatch)?;
    if covered_gor != gor_vault_lamports_after {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let [_, destination] = sell.transfer_plan().expected_accounts();
    let pre_fee_price = sovereign_engine_math::price(
        u128::from(plan.gross_gor_payout),
        plan.net_tokens,
        next.token_decimals,
    )
    .map_err(RuntimeError::Math)?;
    let effective_price = sovereign_engine_math::price(
        u128::from(plan.amounts.net_gor_output),
        sell.quote().tokens().gross,
        next.token_decimals,
    )
    .map_err(RuntimeError::Math)?;
    let mut writes = alloc::vec![
        (
            2,
            sovereign_protocol_abi::encode_account(next).map_err(RuntimeError::Abi)?
        ),
        (
            3,
            sovereign_protocol_abi::encode_account(next_vault).map_err(RuntimeError::Abi)?
        ),
    ];
    let mut changes = plan.changes.iter().peekable();
    for (index, account) in pages.iter().enumerate() {
        let mut page = crate::decode_runtime_bin_array_buffer(account, account.key, &ids.engine)?;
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
                return Err(RuntimeError::BinAccountingMismatch.into());
            }
            bin.tokens_remaining = change.after.tokens_remaining;
            bin.gor_locked = change.after.gor_locked;
            page.set_bin(bin_index, &bin).map_err(RuntimeError::Abi)?;
            changes.next();
        }
        writes.push((roles.len() + index, page.into_bytes()));
    }
    if changes.next().is_some() {
        return Err(RuntimeError::BinAccountingMismatch.into());
    }
    let tokens = sell.quote().tokens();
    let returned = sovereign_protocol_abi::return_data::SellInventoryFeePolicyV1 {
        policy: next.fee_policy.clone(),
        protocol_max_swap_fee_bps: load_fee_policy_protocol(pricing.protocol, &ids.coordinator)?
            .max_swap_fee_bps,
        sell: sovereign_protocol_abi::return_data::Sell {
            requested_gross_tokens: request.token_input,
            gross_tokens_debited: tokens.gross,
            token_transfer_fee: tokens.withheld,
            net_tokens_credited: tokens.net,
            gross_tokens_untransferred: sell.quote().gross_tokens_untransferred(),
            fee_epoch: request.transfer_fee.epoch,
            fee_bps: request.transfer_fee.basis_points,
            maximum_fee: request.transfer_fee.maximum_fee,
            gross_gor_payout: plan.gross_gor_payout,
            engine_fee: plan.amounts.engine_fee,
            net_gor_received: plan.amounts.net_gor_output,
            pre_fee_price,
            effective_price,
            start_bin,
            end_bin: next.active_bin,
            start_page: start_bin / 128,
            end_page: next.active_bin / 128,
            is_partial: tokens.gross < request.token_input,
            snapshot: EngineStateSnapshot {
                principal_gor_reserve: next.principal_gor_reserve,
                spendable_token_reserve: next.spendable_token_reserve,
                unclaimed_creator_fees: next.unclaimed_creator_fees,
                cumulative_creator_fees_accrued: next.cumulative_creator_fees_accrued,
                cumulative_creator_fees_claimed: next.cumulative_creator_fees_claimed,
                outstanding_settled_tokens: next.outstanding_settled_tokens,
                actual_gor_vault_balance: gor_vault_lamports_after
                    .checked_sub(rent.minimum_balance(GorVault::LEN))
                    .ok_or(RuntimeError::GorVaultInsolvent)?,
                actual_spendable_token_vault_balance: destination.balances.spendable_tokens,
                token_vault_withheld_amount: destination.balances.withheld_tokens,
                active_bin: next.active_bin,
                active_page: next.active_bin / 128,
                open_bin_array_count: next.open_bin_array_count,
                open_vault_count: next.open_vault_count,
                pool_state: next.pool_state,
            },
        },
    };
    let return_data = sovereign_protocol_abi::return_data::encode_engine_return(
        &pricing.sovereign.key.to_bytes(),
        &pricing.pool.key.to_bytes(),
        &returned,
    )
    .map_err(RuntimeError::Return)?;
    Ok(PreparedFeePolicySellExecution {
        sell,
        remainders: vaults.remainders,
        expected,
        writes,
        rent,
        has_transfer_fee: mint.transfer_fee_config.is_some(),
        pre_fee_price,
        effective_price,
        returned,
        return_data,
    })
}

fn engine_fee_policy_sell_accounts<'borrow, 'info>(
    accounts: &'borrow [AccountInfo<'info>],
) -> Result<FeePolicySellTransferAccounts<'borrow, 'info>, FeePolicyPricingError> {
    if !(9..=58).contains(&accounts.len()) {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    Ok(FeePolicySellTransferAccounts {
        pricing: FeePolicyPricingAccounts {
            protocol: &accounts[8],
            sovereign: &accounts[0],
            pool: &accounts[1],
            gor_vault: &accounts[4],
            token_vault: &accounts[5],
            mint: &accounts[3],
        },
        parties: FeePolicySellParties {
            trader: &accounts[2],
            source: &accounts[6],
        },
        token_program: &accounts[7],
    })
}

pub fn execute_engine_fee_policy_sell(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    execute_engine_fee_policy_sell_with(
        executing_program,
        ids,
        accounts,
        data,
        (crate::sysvars::read_rent, || {
            crate::sysvars::read_clock().map(|clock| clock.epoch)
        }),
        solana_cpi::invoke_signed,
        solana_cpi::set_return_data,
    )
}

fn execute_engine_fee_policy_sell_with(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    (read_rent, read_epoch): (
        impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
        impl FnOnce() -> Result<u64, RuntimeError>,
    ),
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
    publish: impl FnOnce(&[u8]),
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    let instruction = EngineFeePolicySellInstruction::decode(data).map_err(RuntimeError::Abi)?;
    let named = engine_fee_policy_sell_accounts(accounts)?;
    let addresses: Vec<_> = accounts
        .iter()
        .map(|account| account.key.to_bytes())
        .collect();
    crate::validate_runtime_metas(instruction.account_schema(), accounts, &addresses)?;
    let request = FeePolicySellQuoteRequest::from(&instruction);
    publish_fee_policy_sell_with(
        settle_fee_policy_sell_with(
            named,
            &accounts[9..],
            ids,
            &request,
            read_rent,
            read_epoch,
            invoke,
        ),
        publish,
    )
}

pub fn execute_fee_policy_sell<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    publish_fee_policy_sell_with(
        settle_fee_policy_sell(executing_program, accounts, pages, ids, request),
        solana_cpi::set_return_data,
    )
}

fn publish_fee_policy_sell_with(
    settled: Result<SettledFeePolicySell, FeePolicyPricingError>,
    publish: impl FnOnce(&[u8]),
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    let settled = settled?;
    publish(settled.return_data());
    Ok(settled)
}

pub fn settle_fee_policy_sell<'info>(
    executing_program: &Pubkey,
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    settle_fee_policy_sell_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
        solana_cpi::invoke_signed,
    )
}

fn advance_fee_policy_sell_gor_expectations(
    expected: &mut [ExpectedPolicyAccount],
    amount: u64,
) -> Result<(), RuntimeError> {
    expected[3].state.lamports = expected[3]
        .state
        .lamports
        .checked_sub(amount)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    expected[6].state.lamports = expected[6]
        .state
        .lamports
        .checked_add(amount)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    Ok(())
}

#[inline(never)]
fn transfer_prepared_fee_policy_sell_with<'info>(
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    all: &[&AccountInfo<'info>],
    request: &FeePolicySellQuoteRequest,
    prepared: &mut PreparedFeePolicySellExecution,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<(), FeePolicyPricingError> {
    if all.len() != prepared.expected.len() {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    // The single authorized plan is reusable only while all dependencies match.
    for (account, state) in all.iter().zip(&prepared.expected) {
        state.verify(account)?;
    }
    update_fee_policy_sell_token_expectations(
        &mut prepared.expected,
        accounts.token_program.key,
        &prepared.sell,
        prepared.has_transfer_fee,
    )?;
    invoke_prepared_fee_policy_sell_tokens_with(accounts, request, &prepared.sell, invoke)?;
    for (account, state) in all.iter().zip(&prepared.expected) {
        state.verify(account)?;
    }
    Ok(())
}

fn settle_fee_policy_sell_with<'info>(
    accounts: FeePolicySellTransferAccounts<'_, 'info>,
    pages: &[AccountInfo<'info>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), ProgramError>,
) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
    let pricing = accounts.pricing;
    if !pricing.sovereign.is_signer {
        return Err(RuntimeError::Program(ProgramError::MissingRequiredSignature).into());
    }
    let mut prepared = prepare_fee_policy_sell_execution_with(
        accounts, pages, ids, request, read_rent, read_epoch,
    )?;
    let roles = accounts.roles();
    let all: Vec<_> = roles.iter().copied().chain(pages.iter()).collect();
    transfer_prepared_fee_policy_sell_with(accounts, &all, request, &mut prepared, invoke)?;
    let PreparedFeePolicySellExecution {
        sell,
        remainders,
        expected,
        writes,
        rent,
        pre_fee_price,
        effective_price,
        returned,
        return_data,
        ..
    } = prepared;
    let amount = sell.quote().plan().amounts.net_gor_output;
    let gor_vault_lamports_after = expected[3]
        .state
        .lamports
        .checked_sub(amount)
        .ok_or(RuntimeError::Program(ProgramError::InsufficientFunds))?;
    let trader_lamports_after = expected[6]
        .state
        .lamports
        .checked_add(amount)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let withheld = sell.quote().tokens().withheld;
    let transfer = VerifiedFeePolicySellTransfer {
        engine: ids.engine,
        sell,
        expected_accounts: expected,
        gor_vault_lamports_after,
        trader_lamports_after,
    };
    let mut movements = transfer.pay_gor(&ids.engine, &accounts, pages)?;
    let expected = &mut movements.transfer.expected_accounts;
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    {
        let mut data = writes
            .iter()
            .map(|(index, _)| {
                all[*index]
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (data, (index, after)) in data.iter().zip(&writes) {
            if expected[*index].state.data.as_deref() != Some(&***data) || data.len() != after.len()
            {
                return Err(RuntimeError::AccountRelationship.into());
            }
        }
        for (data, (_, after)) in data.iter_mut().zip(&writes) {
            data.copy_from_slice(after);
        }
    }
    for (index, after) in writes {
        expected[index].state.data = Some(after);
    }
    for (account, state) in all.iter().zip(expected.iter()) {
        state.verify(account)?;
    }
    verify_fee_policy_vault_remainders(pricing, ids, rent, &remainders, withheld)?;
    Ok(SettledFeePolicySell {
        movements,
        pre_fee_price,
        effective_price,
        returned,
        return_data,
    })
}

pub fn quote_fee_policy_sell(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
) -> Result<FeePolicySellQuote, FeePolicyPricingError> {
    quote_fee_policy_sell_with(
        accounts,
        pages,
        ids,
        request,
        crate::sysvars::read_rent,
        || crate::sysvars::read_clock().map(|clock| clock.epoch),
    )
}

fn quote_fee_policy_sell_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<FeePolicySellQuote, FeePolicyPricingError> {
    quote_fee_policy_sell_and_fee_with(accounts, pages, ids, request, read_rent, read_epoch)
        .map(|(quote, _)| quote)
}

fn quote_fee_policy_sell_and_fee_with(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    request: &FeePolicySellQuoteRequest,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    read_epoch: impl FnOnce() -> Result<u64, RuntimeError>,
) -> Result<(FeePolicySellQuote, crate::transfer_fee::ActiveTransferFee), FeePolicyPricingError> {
    if request.min_gor_out == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument).into());
    }
    let pricing =
        load_fee_policy_pricing_with_rent(accounts, ids, request.expected_revision, read_rent)?;
    let active = crate::transfer_fee::load_transfer_fee_with_epoch(
        accounts.mint,
        accounts.mint.key,
        accounts.mint.owner,
        read_epoch,
    )?;
    active.validate_quote(&request.transfer_fee)?;
    let plan = plan_fee_policy_sell_pages(
        accounts,
        pages,
        ids,
        &pricing,
        active
            .for_gross(request.token_input)
            .map(|amounts| amounts.net),
        request.max_swap_fee_bps,
    )?;
    let effective_swap_fee_bps = pricing.effective_sell_fee(request.max_swap_fee_bps)?;
    if plan.amounts.net_gor_output < request.min_gor_out {
        return Err(RuntimeError::SellSlippageExceeded.into());
    }
    if plan.next_active_bin.is_none() {
        return Err(RuntimeError::SellCursorUnresolved.into());
    }
    let tokens = active.for_exact_net(plan.net_tokens, request.token_input)?;
    let gross_tokens_untransferred = request
        .token_input
        .checked_sub(tokens.gross)
        .ok_or(RuntimeError::InverseTransferFeeFailed)?;
    Ok((
        FeePolicySellQuote {
            plan,
            tokens,
            gross_tokens_untransferred,
            policy_revision: pricing.revision(),
            effective_swap_fee_bps,
            transfer_fee: active.quote(),
        },
        active,
    ))
}

pub fn plan_fee_policy_sell(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
    max_net_input: u64,
    max_swap_fee_bps: u16,
) -> Result<sovereign_engine_math::SellPlan, FeePolicyPricingError> {
    plan_fee_policy_sell_with_rent(
        accounts,
        pages,
        ids,
        expected_revision,
        max_net_input,
        max_swap_fee_bps,
        crate::sysvars::read_rent,
    )
}

fn plan_fee_policy_sell_with_rent(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
    max_net_input: u64,
    max_swap_fee_bps: u16,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<sovereign_engine_math::SellPlan, FeePolicyPricingError> {
    let pricing = load_fee_policy_pricing_with_rent(accounts, ids, expected_revision, read_rent)?;
    plan_fee_policy_sell_pages(
        accounts,
        pages,
        ids,
        &pricing,
        Ok(max_net_input),
        max_swap_fee_bps,
    )
}

fn plan_fee_policy_sell_pages(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    ids: &crate::dispatch::ProgramIds,
    pricing: &FeePolicyPricing,
    max_net_input: Result<u64, RuntimeError>,
    max_swap_fee_bps: u16,
) -> Result<sovereign_engine_math::SellPlan, FeePolicyPricingError> {
    let validated = crate::bin_pages::validate_sell_pages_v2(
        accounts.pool,
        pages,
        &ids.engine,
        &ids.coordinator,
        accounts.sovereign.key,
    )?;
    if validated.active_bin != pricing.active_bin {
        return Err(FeePolicyPricingError::Policy(
            sovereign_engine_math::fee_policy::FeePolicyError::Math(
                sovereign_engine_math::MathError::InvalidBinIndex,
            ),
        ));
    }
    let effective_fee = pricing.effective_sell_fee(max_swap_fee_bps)?;
    validated.plan(
        pages,
        max_net_input?,
        pricing.principal_gor_reserve,
        pricing.base_price,
        pricing.token_decimals,
        effective_fee,
    )
}

pub fn load_fee_policy_pricing(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
) -> Result<FeePolicyPricing, FeePolicyPricingError> {
    load_fee_policy_pricing_with_rent(accounts, ids, expected_revision, crate::sysvars::read_rent)
}

fn load_fee_policy_pricing_with_rent(
    accounts: FeePolicyPricingAccounts<'_, '_>,
    ids: &crate::dispatch::ProgramIds,
    expected_revision: u64,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<FeePolicyPricing, FeePolicyPricingError> {
    let protocol = load_fee_policy_protocol(accounts.protocol, &ids.coordinator)?;
    let vaults = load_fee_policy_vaults_with_rent(
        accounts.sovereign,
        accounts.pool,
        accounts.gor_vault,
        accounts.token_vault,
        accounts.mint,
        ids,
        read_rent,
    )?;
    let pool = vaults.accounts.pool;
    if pool.fee_policy.revision != expected_revision {
        return Err(FeePolicyPricingError::RevisionMismatch);
    }
    if protocol.globally_paused
        || vaults.accounts.sovereign.lifecycle != Lifecycle::Open
        || pool.pool_state != EngineState::Trading
    {
        return Err(FeePolicyPricingError::TradingUnavailable);
    }
    if pool.active_bin >= u32::from(sovereign_engine_math::TOTAL_BINS) {
        return Err(FeePolicyPricingError::Policy(
            sovereign_engine_math::fee_policy::FeePolicyError::Math(
                sovereign_engine_math::MathError::InvalidBinIndex,
            ),
        ));
    }
    let policy = math_fee_policy(&pool.fee_policy)?;
    policy
        .effective_sell_fee(protocol.max_swap_fee_bps, u16::MAX)
        .map_err(FeePolicyPricingError::Policy)?;
    Ok(FeePolicyPricing {
        policy,
        revision: pool.fee_policy.revision,
        protocol_cap_bps: protocol.max_swap_fee_bps,
        spendable_token_reserve: pool.spendable_token_reserve,
        virtual_gor_offset: pool.virtual_gor_offset,
        principal_gor_reserve: pool.principal_gor_reserve,
        active_bin: pool.active_bin,
        base_price: pool.base_price,
        token_decimals: pool.token_decimals,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFeePolicyAccounts {
    pub sovereign: FinancialSovereign,
    pub pool: EnginePoolV2,
}

pub fn load_fee_policy_authority(
    authority: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
) -> Result<LoadedFeePolicyAccounts, RuntimeError> {
    if !authority.is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    load_fee_policy_accounts(authority, pool_account, engine_program, coordinator_program)
}

#[inline(never)]
pub fn load_fee_policy_accounts(
    sovereign_account: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
) -> Result<LoadedFeePolicyAccounts, RuntimeError> {
    let sovereign = load_financial_sovereign(
        sovereign_account,
        sovereign_account.key,
        coordinator_program,
    )?;
    let canonical = CoordinatorPda::Sovereign {
        sovereign_id: sovereign.sovereign_id,
    }
    .derive(&coordinator_program.to_bytes())
    .map_err(RuntimeError::Pda)?;
    canonical
        .validate(&sovereign_account.key.to_bytes(), sovereign.bump)
        .map_err(RuntimeError::Pda)?;
    let pool = load_engine_pool_v2(
        pool_account,
        engine_program,
        coordinator_program,
        sovereign_account.key,
    )?;
    if sovereign.engine_pool != pool_account.key.to_bytes()
        || sovereign.engine_gor_vault != pool.gor_vault
        || sovereign.engine_token_vault != pool.token_vault
        || sovereign.creator != pool.creator
        || sovereign.token_mint != pool.token_mint
        || sovereign.token_program != pool.token_program
        || sovereign.token_decimals != pool.token_decimals
        || sovereign.base_price != pool.base_price
        || sovereign.initial_spendable_inventory != pool.initial_spendable_inventory
        || sovereign.fee_policy != pool.fee_policy
    {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(LoadedFeePolicyAccounts { sovereign, pool })
}

pub fn load_engine_pool_v2(
    account: &AccountInfo<'_>,
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<EnginePoolV2, RuntimeError> {
    let sovereign_bytes = sovereign.to_bytes();
    let engine_bytes = engine_program.to_bytes();
    let canonical = EnginePda::EnginePool {
        sovereign: &sovereign_bytes,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    let pool: EnginePoolV2 = decode_runtime_account(
        account,
        &Pubkey::new_from_array(canonical.address),
        engine_program,
    )?;
    canonical
        .validate(&account.key.to_bytes(), pool.bump)
        .map_err(RuntimeError::Pda)?;
    if pool.sovereign != sovereign_bytes
        || pool.coordinator_program != coordinator_program.to_bytes()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let gor_vault = EnginePda::GorVault {
        engine_pool: &canonical.address,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    gor_vault
        .validate(&pool.gor_vault, pool.gor_vault_bump)
        .map_err(RuntimeError::Pda)?;
    let token_vault = EnginePda::TokenVault {
        engine_pool: &canonical.address,
    }
    .derive(&engine_bytes)
    .map_err(RuntimeError::Pda)?;
    if pool.token_vault != token_vault.address {
        return Err(RuntimeError::AccountRelationship);
    }
    Ok(pool)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFeePolicyVaults {
    pub accounts: LoadedFeePolicyAccounts,
    pub gor_vault: GorVault,
    pub gor_surplus: u64,
    pub token_balances: crate::token_vault::TokenVaultBalances,
    pub token_surplus: u64,
}

pub fn load_fee_policy_vaults(
    sovereign_account: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    gor_account: &AccountInfo<'_>,
    token_account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    ids: &crate::dispatch::ProgramIds,
) -> Result<LoadedFeePolicyVaults, RuntimeError> {
    load_fee_policy_vaults_with_rent(
        sovereign_account,
        pool_account,
        gor_account,
        token_account,
        mint_account,
        ids,
        crate::sysvars::read_rent,
    )
}

#[inline(never)]
pub(crate) fn load_fee_policy_vaults_with_rent(
    sovereign_account: &AccountInfo<'_>,
    pool_account: &AccountInfo<'_>,
    gor_account: &AccountInfo<'_>,
    token_account: &AccountInfo<'_>,
    mint_account: &AccountInfo<'_>,
    ids: &crate::dispatch::ProgramIds,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<LoadedFeePolicyVaults, RuntimeError> {
    let accounts = load_fee_policy_accounts(
        sovereign_account,
        pool_account,
        &ids.engine,
        &ids.coordinator,
    )?;
    let pool = &accounts.pool;
    if pool
        .initial_spendable_inventory
        .checked_sub(pool.spendable_token_reserve)
        != Some(pool.outstanding_settled_tokens)
        || pool
            .cumulative_creator_fees_accrued
            .checked_sub(pool.cumulative_creator_fees_claimed)
            != Some(pool.unclaimed_creator_fees)
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    let gor_vault: GorVault = decode_runtime_account(
        gor_account,
        &Pubkey::new_from_array(pool.gor_vault),
        &ids.engine,
    )?;
    if gor_vault.bump != pool.gor_vault_bump
        || gor_vault.sovereign != sovereign_account.key.to_bytes()
        || gor_vault.engine_pool != pool_account.key.to_bytes()
        || gor_vault.vault_state != VaultState::Active
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if gor_vault.accounted_principal_gor != pool.principal_gor_reserve
        || gor_vault.accounted_creator_fees != pool.unclaimed_creator_fees
    {
        return Err(RuntimeError::VaultAccountingMismatch);
    }
    let accounted_gor = pool
        .principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or(RuntimeError::Math(
            sovereign_engine_math::MathError::ArithmeticOverflow,
        ))?;
    let token_program = Pubkey::new_from_array(pool.token_program);
    if token_program != sovereign_protocol_abi::pda::LEGACY_TOKEN_PROGRAM
        && token_program != sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM
    {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    if token_account.key.to_bytes() != pool.token_vault {
        return Err(RuntimeError::Abi(
            sovereign_protocol_abi::AbiError::AddressMismatch,
        ));
    }
    if token_account.owner != &token_program {
        return Err(RuntimeError::Abi(
            sovereign_protocol_abi::AbiError::OwnerMismatch,
        ));
    }
    if token_account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    let mint = crate::mint::load_mint(
        mint_account,
        &Pubkey::new_from_array(pool.token_mint),
        &token_program,
    )?;
    if mint.base.decimals != pool.token_decimals {
        return Err(RuntimeError::AccountRelationship);
    }
    let (token_balances, token_length) = {
        let data = token_account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?;
        (
            crate::token_vault::decode_vault(
                &data,
                &token_program,
                &Pubkey::new_from_array(pool.token_mint),
                pool_account.key,
                mint.transfer_fee_config.is_some(),
            )?,
            data.len(),
        )
    };
    let token_surplus = token_balances
        .spendable_tokens
        .checked_sub(pool.spendable_token_reserve)
        .ok_or(RuntimeError::TokenVaultInsolvent)?;
    let rent = read_rent()?;
    let gor_surplus = gor_account
        .try_lamports()
        .map_err(RuntimeError::Program)?
        .checked_sub(rent.minimum_balance(GorVault::LEN))
        .and_then(|available| available.checked_sub(accounted_gor))
        .ok_or(RuntimeError::GorVaultInsolvent)?;
    if token_account
        .try_lamports()
        .map_err(RuntimeError::Program)?
        < rent.minimum_balance(token_length)
    {
        return Err(RuntimeError::TokenVaultInsolvent);
    }
    Ok(LoadedFeePolicyVaults {
        accounts,
        gor_vault,
        gor_surplus,
        token_balances,
        token_surplus,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeePolicyUpdateError {
    Runtime(RuntimeError),
    UnauthorizedCreator,
    UnauthorizedOwner,
    OwnershipNonceExhausted,
    ControlRenounced,
    SovereignClosed,
    LifecycleMismatch,
    RevisionMismatch,
    RevisionExhausted,
    InventoryMismatch,
    UnchangedPolicy,
    InvalidProtocolCap,
    RateExceedsProtocolCap,
}

impl From<RuntimeError> for FeePolicyUpdateError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<FeePolicyUpdateError> for RuntimeError {
    fn from(error: FeePolicyUpdateError) -> Self {
        use sovereign_protocol_abi::errors::CoordinatorError;
        match error {
            FeePolicyUpdateError::Runtime(error) => error,
            FeePolicyUpdateError::UnauthorizedCreator => {
                Self::Coordinator(CoordinatorError::UnauthorizedCreator)
            }
            FeePolicyUpdateError::UnauthorizedOwner => {
                Self::Coordinator(CoordinatorError::UnauthorizedAuthority)
            }
            FeePolicyUpdateError::OwnershipNonceExhausted
            | FeePolicyUpdateError::RevisionExhausted => {
                Self::Program(ProgramError::ArithmeticOverflow)
            }
            FeePolicyUpdateError::ControlRenounced => {
                Self::Coordinator(CoordinatorError::CreatorControlRenounced)
            }
            FeePolicyUpdateError::SovereignClosed => {
                Self::Coordinator(CoordinatorError::SovereignClosed)
            }
            FeePolicyUpdateError::RevisionMismatch => Self::FeePolicyRevisionMismatch,
            FeePolicyUpdateError::RateExceedsProtocolCap => Self::FeePolicy(
                sovereign_engine_math::fee_policy::FeePolicyError::FeeExceedsProtocolCap,
            ),
            FeePolicyUpdateError::LifecycleMismatch | FeePolicyUpdateError::InventoryMismatch => {
                Self::AccountRelationship
            }
            FeePolicyUpdateError::UnchangedPolicy | FeePolicyUpdateError::InvalidProtocolCap => {
                Self::Program(ProgramError::InvalidArgument)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Validation is not execution; reauthenticate current accounts and commit both policies atomically"]
pub struct ValidatedFeePolicyUpdate {
    previous: InventoryFeePolicyV1,
    replacement: InventoryFeePolicyV1,
    protocol_cap_bps: u16,
    engine_program: Pubkey,
    engine_accounts: [Pubkey; 8],
}

impl ValidatedFeePolicyUpdate {
    pub fn previous(&self) -> &InventoryFeePolicyV1 {
        &self.previous
    }

    pub fn replacement(&self) -> &InventoryFeePolicyV1 {
        &self.replacement
    }

    pub fn protocol_cap_bps(&self) -> u16 {
        self.protocol_cap_bps
    }

    pub fn engine_instruction(&self) -> EngineFeePolicyInstruction {
        EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
            expected_revision: self.previous.revision,
            policy: self.replacement.clone(),
        }
    }

    pub fn engine_cpi_instruction(
        &self,
    ) -> Result<solana_instruction::Instruction, FeePolicyUpdateError> {
        let instruction = self.engine_instruction();
        let schema = instruction.account_schema();
        if schema.declared.len() != self.engine_accounts.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        let accounts = self
            .engine_accounts
            .iter()
            .zip(schema.declared)
            .map(|(address, spec)| solana_instruction::AccountMeta {
                pubkey: *address,
                is_signer: spec.privileges.signer,
                is_writable: spec.privileges.writable,
            })
            .collect();
        Ok(solana_instruction::Instruction {
            program_id: self.engine_program,
            accounts,
            data: instruction.encode().map_err(RuntimeError::Abi)?,
        })
    }
}

#[derive(Debug, PartialEq)]
struct ExpectedPolicyAccount {
    address: Pubkey,
    signer: bool,
    writable: bool,
    data_digest: Option<crate::creation_funding::CreationDataDigest>,
    state: crate::coordinator_sell::ExpectedAccount,
}

impl ExpectedPolicyAccount {
    fn capture_many<'info>(
        roles: &[&AccountInfo<'info>],
        pages: &[AccountInfo<'info>],
        mint: &Pubkey,
    ) -> Result<Vec<Self>, RuntimeError> {
        let mut expected = Vec::with_capacity(roles.len() + pages.len());
        for account in roles.iter().copied().chain(pages.iter()) {
            expected.push(Self::capture_with_mint(account, mint)?);
        }
        Ok(expected)
    }

    fn capture(account: &AccountInfo<'_>) -> Result<Self, RuntimeError> {
        Self::capture_data(account, false)
    }

    fn capture_with_mint(account: &AccountInfo<'_>, mint: &Pubkey) -> Result<Self, RuntimeError> {
        Self::capture_data(account, account.key == mint)
    }

    fn capture_data(account: &AccountInfo<'_>, digest: bool) -> Result<Self, RuntimeError> {
        Ok(Self {
            address: *account.key,
            signer: account.is_signer,
            writable: account.is_writable,
            data_digest: if digest && !account.executable {
                Some(crate::creation_funding::CreationDataDigest::read(account)?)
            } else {
                None
            },
            state: crate::coordinator_sell::ExpectedAccount {
                data: if account.executable || digest {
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
        })
    }

    fn verify(&self, account: &AccountInfo<'_>) -> Result<(), RuntimeError> {
        if account.key != &self.address
            || account.owner != &self.state.owner
            || account.is_signer != self.signer
            || account.is_writable != self.writable
            || account.executable != self.state.executable
            || account.try_lamports().map_err(RuntimeError::Program)? != self.state.lamports
        {
            return Err(RuntimeError::AccountRelationship);
        }
        if let Some(digest) = &self.data_digest {
            if !digest.matches(&account.try_borrow_data().map_err(RuntimeError::Program)?) {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        if let Some(data) = &self.state.data {
            if &**account.try_borrow_data().map_err(RuntimeError::Program)? != data.as_slice() {
                return Err(RuntimeError::AccountRelationship);
            }
        }
        Ok(())
    }
}

#[must_use = "Preparation does not invoke the Engine; reconcile its return and exact post-state before committing"]
pub struct PreparedFeePolicyUpdate {
    coordinator: Pubkey,
    validated: ValidatedFeePolicyUpdate,
    expected_accounts: Vec<ExpectedPolicyAccount>,
    expected_return: SetInventoryFeePolicyV1,
    ownership_after: Vec<u8>,
}

#[must_use = "Verification is not a commit; recheck current accounts and atomically commit the Coordinator policy and event"]
pub struct VerifiedFeePolicyUpdate {
    prepared: PreparedFeePolicyUpdate,
    returned: SetInventoryFeePolicyV1,
}

impl VerifiedFeePolicyUpdate {
    pub fn returned(&self) -> &SetInventoryFeePolicyV1 {
        &self.returned
    }

    pub fn verify_current_accounts(
        &self,
        executing_program: &Pubkey,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyUpdateError> {
        self.prepared
            .verify_expected_accounts(executing_program, accounts)
    }
}

impl PreparedFeePolicyUpdate {
    pub fn engine_cpi_instruction(
        &self,
    ) -> Result<solana_instruction::Instruction, FeePolicyUpdateError> {
        self.validated.engine_cpi_instruction()
    }

    pub fn reconcile(
        self,
        executing_program: &Pubkey,
        accounts: &[AccountInfo<'_>],
        returned: Option<RuntimeReturn<'_>>,
    ) -> Result<VerifiedFeePolicyUpdate, FeePolicyUpdateError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        let returned = decode_engine_return::<SetInventoryFeePolicyV1>(
            returned,
            &self.validated.engine_program.to_bytes(),
            &self.validated.engine_accounts[0].to_bytes(),
            &self.validated.engine_accounts[1].to_bytes(),
        )
        .map_err(RuntimeError::Return)?;
        if returned != self.expected_return {
            return Err(RuntimeError::Return(ReturnError::SnapshotMismatch).into());
        }
        self.verify_expected_accounts(executing_program, accounts)?;
        Ok(VerifiedFeePolicyUpdate {
            prepared: self,
            returned,
        })
    }

    fn verify_expected_accounts(
        &self,
        executing_program: &Pubkey,
        accounts: &[AccountInfo<'_>],
    ) -> Result<(), FeePolicyUpdateError> {
        if executing_program != &self.coordinator {
            return Err(RuntimeError::WrongProgram.into());
        }
        if accounts.len() != self.expected_accounts.len() {
            return Err(RuntimeError::Metas(MetaError::AccountCount).into());
        }
        for (account, expected) in accounts.iter().zip(&self.expected_accounts) {
            expected.verify(account)?;
        }
        Ok(())
    }
}

pub fn execute_coordinator_fee_policy_update(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<InventoryFeePolicyUpdatedV1, FeePolicyUpdateError> {
    execute_coordinator_fee_policy_update_with(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        || Ok((crate::sysvars::read_rent()?, crate::sysvars::read_clock()?)),
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
fn execute_coordinator_fee_policy_update_with(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_sysvars: impl FnOnce() -> Result<
        (solana_sysvar::rent::Rent, solana_sysvar::clock::Clock),
        RuntimeError,
    >,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<InventoryFeePolicyUpdatedV1, FeePolicyUpdateError> {
    if executing_program != expected_coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let (rent, clock) = read_sysvars()?;
    let verified = invoke_and_reconcile_fee_policy_update_with(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        || Ok(rent),
        backend,
    )?;
    complete_fee_policy_event(
        executing_program,
        accounts,
        verified,
        &clock,
        |instruction, infos, seeds| {
            backend
                .invoke_signed(instruction, infos, seeds)
                .map_err(RuntimeError::Program)
        },
    )
}

#[inline(never)]
fn complete_fee_policy_event(
    executing_program: &Pubkey,
    accounts: &[AccountInfo<'_>],
    mut verified: VerifiedFeePolicyUpdate,
    clock: &solana_sysvar::clock::Clock,
    invoke: impl FnOnce(
        &solana_instruction::Instruction,
        &[AccountInfo<'_>],
        &[&[&[u8]]],
    ) -> Result<(), RuntimeError>,
) -> Result<InventoryFeePolicyUpdatedV1, FeePolicyUpdateError> {
    verified.verify_current_accounts(executing_program, accounts)?;
    let mut sovereign = load_financial_sovereign(
        &accounts[2],
        accounts[2].key,
        &verified.prepared.coordinator,
    )?;
    sovereign.event_sequence =
        sovereign
            .event_sequence
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
            ))?;
    sovereign.fee_policy = verified.returned.new_policy.clone();
    let ownership: sovereign_protocol_abi::accounts::SovereignOwnershipV1 = decode_runtime_account(
        &accounts[10],
        accounts[10].key,
        &verified.prepared.coordinator,
    )?;
    let event = InventoryFeePolicyUpdatedV1 {
        header: SovereignEventHeader {
            event_version: InventoryFeePolicyUpdatedV1::VERSION,
            sovereign_id: sovereign.sovereign_id,
            sovereign: accounts[2].key.to_bytes(),
            engine_pool: sovereign.engine_pool,
            sequence: sovereign.event_sequence,
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
        },
        creator: sovereign.creator,
        token_mint: sovereign.token_mint,
        token_program: sovereign.token_program,
        protocol_max_swap_fee_bps: verified.returned.protocol_max_swap_fee_bps,
        previous_policy: verified.returned.previous_policy.clone(),
        new_policy: verified.returned.new_policy.clone(),
        current_owner: ownership.authority.current_owner,
        ownership_revision: ownership.authority.ownership_revision,
        sale_nonce: ownership
            .sale_nonce
            .checked_add(1)
            .ok_or(FeePolicyUpdateError::OwnershipNonceExhausted)?,
    };
    let next_bytes = sovereign.encode().map_err(RuntimeError::Abi)?;
    let authority = CoordinatorPda::EventAuthority
        .derive(&verified.prepared.coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let instruction = solana_instruction::Instruction {
        program_id: verified.prepared.coordinator,
        accounts: alloc::vec![solana_instruction::AccountMeta::new_readonly(
            *accounts[7].key,
            true
        )],
        data: event.encode_cpi().map_err(RuntimeError::Abi)?,
    };
    {
        let mut target = accounts[2]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        let mut ownership = accounts[10]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if target.len() != next_bytes.len()
            || ownership.len() != verified.prepared.ownership_after.len()
        {
            return Err(RuntimeError::AccountRelationship.into());
        }
        target.copy_from_slice(&next_bytes);
        ownership.copy_from_slice(&verified.prepared.ownership_after);
    }
    verified.prepared.expected_accounts[2].state.data = Some(next_bytes);
    verified.prepared.expected_accounts[10].state.data =
        Some(verified.prepared.ownership_after.clone());
    invoke(
        &instruction,
        &[accounts[7].clone(), accounts[8].clone()],
        &[&[b"__event_authority", &[authority.bump]]],
    )?;
    verified.verify_current_accounts(executing_program, accounts)?;
    Ok(event)
}

pub fn process_fee_policy_event_cpi(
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
    InventoryFeePolicyUpdatedV1::decode_cpi(data).map_err(RuntimeError::Abi)?;
    Ok(())
}

#[must_use = "The Engine policy is updated; the caller must atomically commit the Coordinator policy and event or propagate failure"]
pub fn invoke_and_reconcile_fee_policy_update(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<VerifiedFeePolicyUpdate, FeePolicyUpdateError> {
    invoke_and_reconcile_fee_policy_update_with(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        crate::sysvars::read_rent,
        &mut crate::cpi::SolanaCpi,
    )
}

#[inline(never)]
fn invoke_and_reconcile_fee_policy_update_with(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    backend: &mut impl crate::cpi::CpiBackend,
) -> Result<VerifiedFeePolicyUpdate, FeePolicyUpdateError> {
    let prepared = prepare_coordinator_fee_policy_update_with_rent(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        read_rent,
    )?;
    let sovereign = load_financial_sovereign(&accounts[2], accounts[2].key, expected_coordinator)?;
    let sovereign_id = sovereign.sovereign_id.to_le_bytes();
    let bump = [sovereign.bump];
    let seeds: [&[u8]; 3] = [b"sovereign", &sovereign_id, &bump];
    let instruction = prepared.engine_cpi_instruction()?;
    let inner: Vec<_> = [2, 3, 4, 5, 1, 9, 10, 11, 6]
        .iter()
        .map(|index| accounts[*index].clone())
        .collect();
    let returned = crate::cpi::invoke_fee_policy_with(
        backend,
        &instruction,
        &inner,
        &[&seeds],
        expected_engine,
    )?;
    let producer = returned.as_ref().map(|(program, _)| program.to_bytes());
    let view = returned
        .as_ref()
        .zip(producer.as_ref())
        .map(|((_, data), program)| RuntimeReturn { program, data });
    prepared.reconcile(executing_program, accounts, view)
}

pub fn prepare_coordinator_fee_policy_update(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<PreparedFeePolicyUpdate, FeePolicyUpdateError> {
    prepare_coordinator_fee_policy_update_with_rent(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        crate::sysvars::read_rent,
    )
}

#[inline(never)]
pub(crate) fn load_boxed_fee_policy_accounts(
    sovereign: &AccountInfo<'_>,
    pool: &AccountInfo<'_>,
    engine: &Pubkey,
    coordinator: &Pubkey,
    require_authority: bool,
) -> Result<Box<LoadedFeePolicyAccounts>, RuntimeError> {
    let loaded = if require_authority {
        load_fee_policy_authority(sovereign, pool, engine, coordinator)?
    } else {
        load_fee_policy_accounts(sovereign, pool, engine, coordinator)?
    };
    Ok(Box::new(loaded))
}

#[inline(never)]
fn load_boxed_fee_policy_vaults(
    sovereign: &AccountInfo<'_>,
    pool: &AccountInfo<'_>,
    gor: &AccountInfo<'_>,
    token: &AccountInfo<'_>,
    mint: &AccountInfo<'_>,
    ids: &crate::dispatch::ProgramIds,
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<Box<LoadedFeePolicyVaults>, RuntimeError> {
    Ok(Box::new(load_fee_policy_vaults_with_rent(
        sovereign, pool, gor, token, mint, ids, read_rent,
    )?))
}

#[inline(never)]
pub(crate) fn load_boxed_ownership_accounts(
    executing_program: &Pubkey,
    ids: &crate::dispatch::ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<Box<crate::ownership::LoadedOwnershipAccounts>, RuntimeError> {
    Ok(Box::new(crate::ownership::load_ownership_accounts(
        executing_program,
        ids,
        accounts,
    )?))
}

#[inline(never)]
fn prepare_coordinator_fee_policy_update_with_rent(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<PreparedFeePolicyUpdate, FeePolicyUpdateError> {
    if executing_program != expected_coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let rent = read_rent()?;
    let validated = validate_coordinator_fee_policy_update_with_rent(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        || Ok(rent.clone()),
    )?;
    let mut vaults = load_boxed_fee_policy_vaults(
        &accounts[2],
        &accounts[3],
        &accounts[4],
        &accounts[5],
        &accounts[9],
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        || Ok(rent),
    )?;
    vaults
        .accounts
        .sovereign
        .event_sequence
        .checked_add(1)
        .ok_or(RuntimeError::Coordinator(
            sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
        ))?;
    let expected_return = policy_update_return(&validated, &vaults)?;
    let pool = &mut vaults.accounts.pool;
    let mut expected_accounts: Vec<_> = accounts
        .iter()
        .map(|account| ExpectedPolicyAccount::capture_with_mint(account, accounts[9].key))
        .collect::<Result<_, RuntimeError>>()?;
    pool.fee_policy = validated.replacement.clone();
    expected_accounts[3].state.data =
        Some(sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?);
    let mut ownership: sovereign_protocol_abi::accounts::SovereignOwnershipV1 =
        decode_runtime_account(&accounts[10], accounts[10].key, expected_coordinator)?;
    ownership.sale_nonce = ownership
        .sale_nonce
        .checked_add(1)
        .ok_or(FeePolicyUpdateError::OwnershipNonceExhausted)?;
    ownership.offer = sovereign_protocol_abi::accounts::OwnershipOfferV1 {
        active: false,
        price_lamports: 0,
        expires_at_slot: 0,
        designated_buyer: sovereign_protocol_abi::primitives::OptionalPubkey {
            present: false,
            key: [0; 32],
        },
    };
    let ownership_after =
        sovereign_protocol_abi::encode_account(&ownership).map_err(RuntimeError::Abi)?;
    Ok(PreparedFeePolicyUpdate {
        coordinator: *expected_coordinator,
        validated,
        expected_accounts,
        expected_return,
        ownership_after,
    })
}

pub fn validate_coordinator_fee_policy_update(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError> {
    validate_coordinator_fee_policy_update_with_rent(
        executing_program,
        expected_coordinator,
        expected_engine,
        accounts,
        data,
        crate::sysvars::read_rent,
    )
}

#[inline(never)]
fn validate_coordinator_fee_policy_update_with_rent(
    executing_program: &Pubkey,
    expected_coordinator: &Pubkey,
    expected_engine: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError> {
    if executing_program != expected_coordinator {
        return Err(RuntimeError::WrongProgram.into());
    }
    let instruction = CoordinatorFeePolicyInstruction::decode(data).map_err(RuntimeError::Abi)?;
    if accounts.len() != 12 {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    let protocol = load_fee_policy_protocol(&accounts[1], expected_coordinator)?;
    let loaded = load_boxed_fee_policy_accounts(
        &accounts[2],
        &accounts[3],
        expected_engine,
        expected_coordinator,
        false,
    )?;
    let event = CoordinatorPda::EventAuthority
        .derive(&expected_coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    crate::validate_runtime_metas(
        instruction.account_schema(),
        accounts,
        &[
            accounts[0].key.to_bytes(),
            accounts[1].key.to_bytes(),
            accounts[2].key.to_bytes(),
            loaded.sovereign.engine_pool,
            loaded.pool.gor_vault,
            loaded.pool.token_vault,
            expected_engine.to_bytes(),
            event.address,
            expected_coordinator.to_bytes(),
            loaded.pool.token_mint,
            accounts[10].key.to_bytes(),
            accounts[11].key.to_bytes(),
        ],
    )?;
    let CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
        expected_revision,
        policy,
    } = instruction;
    let validated = validate_replacement(
        &loaded,
        &protocol,
        expected_revision,
        policy,
        expected_engine,
        accounts[1].key,
    )?;
    let ownership = load_boxed_ownership_accounts(
        executing_program,
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        &[
            accounts[2].clone(),
            accounts[3].clone(),
            accounts[10].clone(),
            accounts[11].clone(),
        ],
    )?;
    if accounts[0].key.to_bytes() != ownership.coordinator().authority.current_owner {
        return Err(FeePolicyUpdateError::UnauthorizedOwner);
    }
    ownership
        .coordinator()
        .sale_nonce
        .checked_add(1)
        .ok_or(FeePolicyUpdateError::OwnershipNonceExhausted)?;
    load_boxed_fee_policy_vaults(
        &accounts[2],
        &accounts[3],
        &accounts[4],
        &accounts[5],
        &accounts[9],
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        read_rent,
    )?;
    Ok(validated)
}

#[inline(never)]
fn policy_update_return(
    validated: &ValidatedFeePolicyUpdate,
    vaults: &LoadedFeePolicyVaults,
) -> Result<SetInventoryFeePolicyV1, FeePolicyUpdateError> {
    let pool = &vaults.accounts.pool;
    Ok(SetInventoryFeePolicyV1 {
        previous_policy: validated.previous.clone(),
        new_policy: validated.replacement.clone(),
        protocol_max_swap_fee_bps: validated.protocol_cap_bps,
        snapshot: EngineStateSnapshot {
            principal_gor_reserve: pool.principal_gor_reserve,
            spendable_token_reserve: pool.spendable_token_reserve,
            unclaimed_creator_fees: pool.unclaimed_creator_fees,
            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
            outstanding_settled_tokens: pool.outstanding_settled_tokens,
            actual_gor_vault_balance: pool
                .principal_gor_reserve
                .checked_add(pool.unclaimed_creator_fees)
                .and_then(|accounted| accounted.checked_add(vaults.gor_surplus))
                .ok_or(RuntimeError::GorVaultInsolvent)?,
            actual_spendable_token_vault_balance: vaults.token_balances.spendable_tokens,
            token_vault_withheld_amount: vaults.token_balances.withheld_tokens,
            active_bin: pool.active_bin,
            active_page: pool.active_bin / 128,
            open_bin_array_count: pool.open_bin_array_count,
            open_vault_count: pool.open_vault_count,
            pool_state: pool.pool_state,
        },
    })
}

pub fn execute_engine_fee_policy_update(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<SetInventoryFeePolicyV1, FeePolicyUpdateError> {
    execute_engine_fee_policy_update_with(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
        crate::sysvars::read_rent,
        solana_cpi::set_return_data,
    )
}

#[inline(never)]
fn execute_engine_fee_policy_update_with(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
    publish: impl FnOnce(&[u8]),
) -> Result<SetInventoryFeePolicyV1, FeePolicyUpdateError> {
    if executing_program != expected_engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    let rent = read_rent()?;
    let validated = validate_engine_fee_policy_update_with_rent(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
        || Ok(rent.clone()),
    )?;
    let mut vaults = load_boxed_fee_policy_vaults(
        &accounts[0],
        &accounts[1],
        &accounts[2],
        &accounts[3],
        &accounts[5],
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        || Ok(rent),
    )?;
    let returned = policy_update_return(&validated, &vaults)?;
    let return_bytes = sovereign_protocol_abi::return_data::encode_engine_return(
        &accounts[0].key.to_bytes(),
        &accounts[1].key.to_bytes(),
        &returned,
    )
    .map_err(RuntimeError::Return)?;
    let pool = &mut vaults.accounts.pool;
    let before = sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?;
    pool.fee_policy = validated.replacement;
    let after = sovereign_protocol_abi::encode_account(pool).map_err(RuntimeError::Abi)?;
    {
        let mut target = accounts[1]
            .try_borrow_mut_data()
            .map_err(RuntimeError::Program)?;
        if &**target != before.as_slice() || target.len() != after.len() {
            return Err(RuntimeError::AccountRelationship.into());
        }
        target.copy_from_slice(&after);
    }
    publish(&return_bytes);
    Ok(returned)
}

pub fn validate_engine_fee_policy_update(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError> {
    validate_engine_fee_policy_update_with_rent(
        executing_program,
        expected_engine,
        expected_coordinator,
        accounts,
        data,
        crate::sysvars::read_rent,
    )
}

#[inline(never)]
fn validate_engine_fee_policy_update_with_rent(
    executing_program: &Pubkey,
    expected_engine: &Pubkey,
    expected_coordinator: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<solana_sysvar::rent::Rent, RuntimeError>,
) -> Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError> {
    if executing_program != expected_engine {
        return Err(RuntimeError::WrongProgram.into());
    }
    let instruction = EngineFeePolicyInstruction::decode(data).map_err(RuntimeError::Abi)?;
    if accounts.len() != 8 {
        return Err(RuntimeError::Metas(MetaError::AccountCount).into());
    }
    let protocol = load_fee_policy_protocol(&accounts[4], expected_coordinator)?;
    let loaded = load_boxed_fee_policy_accounts(
        &accounts[0],
        &accounts[1],
        expected_engine,
        expected_coordinator,
        true,
    )?;
    crate::validate_runtime_metas(
        instruction.account_schema(),
        accounts,
        &[
            accounts[0].key.to_bytes(),
            loaded.sovereign.engine_pool,
            loaded.pool.gor_vault,
            loaded.pool.token_vault,
            accounts[4].key.to_bytes(),
            loaded.pool.token_mint,
            accounts[6].key.to_bytes(),
            accounts[7].key.to_bytes(),
        ],
    )?;
    let EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
        expected_revision,
        policy,
    } = instruction;
    let validated = validate_replacement(
        &loaded,
        &protocol,
        expected_revision,
        policy,
        expected_engine,
        accounts[4].key,
    )?;
    let ownership = load_boxed_ownership_accounts(
        executing_program,
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        &[
            accounts[0].clone(),
            accounts[1].clone(),
            accounts[6].clone(),
            accounts[7].clone(),
        ],
    )?;
    ownership
        .coordinator()
        .sale_nonce
        .checked_add(1)
        .ok_or(FeePolicyUpdateError::OwnershipNonceExhausted)?;
    load_boxed_fee_policy_vaults(
        &accounts[0],
        &accounts[1],
        &accounts[2],
        &accounts[3],
        &accounts[5],
        &crate::dispatch::ProgramIds {
            coordinator: *expected_coordinator,
            engine: *expected_engine,
        },
        read_rent,
    )?;
    Ok(validated)
}

fn load_fee_policy_protocol(
    account: &AccountInfo<'_>,
    coordinator: &Pubkey,
) -> Result<ProtocolState, RuntimeError> {
    let canonical = CoordinatorPda::ProtocolState
        .derive(&coordinator.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState = decode_runtime_account(
        account,
        &Pubkey::new_from_array(canonical.address),
        coordinator,
    )?;
    canonical
        .validate(&account.key.to_bytes(), protocol.bump)
        .map_err(RuntimeError::Pda)?;
    Ok(protocol)
}

#[inline(never)]
fn validate_replacement(
    loaded: &LoadedFeePolicyAccounts,
    protocol: &ProtocolState,
    expected_revision: u64,
    replacement: InventoryFeePolicyV1,
    engine_program: &Pubkey,
    protocol_address: &Pubkey,
) -> Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError> {
    if loaded.sovereign.creator_control_renounced {
        return Err(FeePolicyUpdateError::ControlRenounced);
    }
    match (loaded.sovereign.lifecycle, loaded.pool.pool_state) {
        (Lifecycle::Open, EngineState::Trading) | (Lifecycle::Paused, EngineState::Paused) => (),
        (Lifecycle::Closed, _) => return Err(FeePolicyUpdateError::SovereignClosed),
        _ => return Err(FeePolicyUpdateError::LifecycleMismatch),
    }
    let previous = &loaded.sovereign.fee_policy;
    if expected_revision != previous.revision {
        return Err(FeePolicyUpdateError::RevisionMismatch);
    }
    let next_revision = previous
        .revision
        .checked_add(1)
        .ok_or(FeePolicyUpdateError::RevisionExhausted)?;
    if replacement.revision != next_revision {
        return Err(FeePolicyUpdateError::RevisionMismatch);
    }
    if replacement.initial_inventory != previous.initial_inventory {
        return Err(FeePolicyUpdateError::InventoryMismatch);
    }
    let cap = protocol.max_swap_fee_bps;
    if !(10..=2_000).contains(&cap) || !cap.is_multiple_of(10) {
        return Err(FeePolicyUpdateError::InvalidProtocolCap);
    }
    if replacement.sell_fee_bps > cap
        || replacement.buy_tiers[..usize::from(replacement.buy_tier_count)]
            .iter()
            .any(|tier| tier.fee_bps > cap)
    {
        return Err(FeePolicyUpdateError::RateExceedsProtocolCap);
    }
    if replacement.sell_fee_bps == previous.sell_fee_bps
        && replacement.buy_tier_count == previous.buy_tier_count
        && replacement.buy_tiers == previous.buy_tiers
    {
        return Err(FeePolicyUpdateError::UnchangedPolicy);
    }
    Ok(ValidatedFeePolicyUpdate {
        previous: previous.clone(),
        replacement,
        protocol_cap_bps: cap,
        engine_program: *engine_program,
        engine_accounts: [
            Pubkey::new_from_array(loaded.pool.sovereign),
            Pubkey::new_from_array(loaded.sovereign.engine_pool),
            Pubkey::new_from_array(loaded.pool.gor_vault),
            Pubkey::new_from_array(loaded.pool.token_vault),
            *protocol_address,
            Pubkey::new_from_array(loaded.pool.token_mint),
            Pubkey::new_from_array(
                sovereign_protocol_abi::pda::OwnershipPda::Coordinator {
                    sovereign: &loaded.pool.sovereign,
                }
                .derive(&loaded.pool.coordinator_program)
                .map_err(RuntimeError::Pda)?
                .address,
            ),
            Pubkey::new_from_array(
                sovereign_protocol_abi::pda::OwnershipPda::Engine {
                    engine_pool: &loaded.sovereign.engine_pool,
                }
                .derive(&engine_program.to_bytes())
                .map_err(RuntimeError::Pda)?
                .address,
            ),
        ],
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "creation-eligibility")]
    mod v3;
    use super::*;

    #[test]
    fn fee_policy_sell_wire_requests_preserve_all_limits_and_revision() {
        for (revision, amount, minimum, ceiling, epoch, basis_points, maximum_fee) in [
            (0, 0, 0, 0, 0, 0, 0),
            (7, 123_456, 789, 2_000, 41, 250, 7),
            (
                u64::MAX,
                u64::MAX - 1,
                u64::MAX - 2,
                u16::MAX,
                u64::MAX - 3,
                u16::MAX - 1,
                u64::MAX - 4,
            ),
        ] {
            let transfer_fee = sovereign_protocol_abi::instructions::TransferFeeQuote {
                epoch,
                basis_points,
                maximum_fee,
            };
            let coordinator = CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
                expected_revision: revision,
                token_input: amount,
                min_gor_out: minimum,
                max_swap_fee_bps: ceiling,
                transfer_fee_quote: transfer_fee,
            };
            let coordinator_data = coordinator.encode().unwrap();
            let decoded = CoordinatorFeePolicySellInstruction::decode(&coordinator_data).unwrap();
            let request = FeePolicySellQuoteRequest::from(&decoded);
            assert_eq!(
                request,
                FeePolicySellQuoteRequest {
                    expected_revision: revision,
                    token_input: amount,
                    min_gor_out: minimum,
                    max_swap_fee_bps: ceiling,
                    transfer_fee,
                }
            );
            let engine_data = request.engine_instruction().encode().unwrap();
            assert_eq!(coordinator_data[8..], engine_data[8..]);
            let engine = EngineFeePolicySellInstruction::decode(&engine_data).unwrap();
            assert_eq!(FeePolicySellQuoteRequest::from(&engine), request);
        }
    }

    #[test]
    fn fee_policy_buy_wire_requests_preserve_all_limits_and_revision() {
        for (revision, amount, minimum, ceiling, epoch, basis_points, maximum_fee) in [
            (0, 0, 0, 0, 0, 0, 0),
            (7, 123_456, 789, 2_000, 41, 250, 7),
            (
                u64::MAX,
                u64::MAX - 1,
                u64::MAX - 2,
                u16::MAX,
                u64::MAX - 3,
                u16::MAX - 1,
                u64::MAX - 4,
            ),
        ] {
            let transfer_fee = sovereign_protocol_abi::instructions::TransferFeeQuote {
                epoch,
                basis_points,
                maximum_fee,
            };
            let coordinator = CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
                expected_revision: revision,
                gor_input: amount,
                min_tokens_out: minimum,
                max_swap_fee_bps: ceiling,
                transfer_fee_quote: transfer_fee,
            };
            let coordinator_data = coordinator.encode().unwrap();
            let decoded = CoordinatorFeePolicyBuyInstruction::decode(&coordinator_data).unwrap();
            let request = FeePolicyBuyQuoteRequest::from(&decoded);
            assert_eq!(
                request,
                FeePolicyBuyQuoteRequest {
                    expected_revision: revision,
                    gor_input: amount,
                    min_tokens_out: minimum,
                    max_swap_fee_bps: ceiling,
                    transfer_fee,
                }
            );
            let engine_data = request.engine_instruction().encode().unwrap();
            assert_eq!(coordinator_data[8..], engine_data[8..]);
            let engine = EngineFeePolicyBuyInstruction::decode(&engine_data).unwrap();
            assert_eq!(FeePolicyBuyQuoteRequest::from(&engine), request);
        }
    }
    use alloc::{vec, vec::Vec};
    use sovereign_protocol_abi::accounts::{EnginePool, EngineState, Lifecycle, Sovereign};
    use sovereign_protocol_abi::fee_policy::{BuyFeeTierV1, InventoryFeePolicyV1};
    use sovereign_protocol_abi::pda::PdaError;
    use sovereign_protocol_abi::{
        decode_account, discriminator, encode_account, AbiError, AccountLayout, AccountView,
    };

    const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);

    fn initial<Account: AccountLayout>(inventory_offset: usize, policy_offset: usize) -> Account {
        let mut tiers = [BuyFeeTierV1::default(); 8];
        tiers[0].fee_bps = 10;
        tiers[1] = BuyFeeTierV1 {
            starts_at_outstanding: 500,
            fee_bps: 100,
        };
        let policy = InventoryFeePolicyV1 {
            format_version: 1,
            buy_tier_count: 2,
            sell_fee_bps: 20,
            revision: 7,
            initial_inventory: 1_000,
            buy_tiers: tiers,
        };
        let mut bytes = vec![0; Account::LEN];
        bytes[..8].copy_from_slice(&discriminator("account", Account::NAME));
        bytes[8] = Account::VERSION;
        bytes[inventory_offset..inventory_offset + 8]
            .copy_from_slice(&policy.initial_inventory.to_le_bytes());
        bytes[policy_offset..policy_offset + 100].copy_from_slice(&policy.encode().unwrap());
        decode_account(
            AccountView {
                address: &[0; 32],
                owner: &[0; 32],
                data: &bytes,
            },
            &[0; 32],
            &[0; 32],
        )
        .unwrap()
    }

    fn with_accounts(
        run: impl for<'info> FnOnce(&AccountInfo<'info>, &AccountInfo<'info>, &Pubkey, &Pubkey),
    ) {
        let engine = Pubkey::new_from_array([1; 32]);
        let coordinator = Pubkey::new_from_array([2; 32]);
        let sovereign_pda = CoordinatorPda::Sovereign { sovereign_id: 7 }
            .derive(&coordinator.to_bytes())
            .unwrap();
        let pool_pda = EnginePda::EnginePool {
            sovereign: &sovereign_pda.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let gor = EnginePda::GorVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let token = EnginePda::TokenVault {
            engine_pool: &pool_pda.address,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let mut sovereign: SovereignV2 = initial(648, 656);
        sovereign.bump = sovereign_pda.bump;
        sovereign.sovereign_id = 7;
        sovereign.creator = [11; 32];
        sovereign.token_mint = [12; 32];
        sovereign.token_program = [13; 32];
        sovereign.token_decimals = 6;
        sovereign.base_price = 1_000;
        sovereign.engine_pool = pool_pda.address;
        sovereign.engine_gor_vault = gor.address;
        sovereign.engine_token_vault = token.address;
        let mut pool: EnginePoolV2 = initial(270, 390);
        pool.bump = pool_pda.bump;
        pool.gor_vault_bump = gor.bump;
        pool.sovereign = sovereign_pda.address;
        pool.coordinator_program = coordinator.to_bytes();
        pool.creator = sovereign.creator;
        pool.token_mint = sovereign.token_mint;
        pool.token_program = sovereign.token_program;
        pool.token_decimals = sovereign.token_decimals;
        pool.base_price = sovereign.base_price;
        pool.spendable_token_reserve = pool.initial_spendable_inventory;
        pool.gor_vault = gor.address;
        pool.token_vault = token.address;
        let sovereign_key = Pubkey::new_from_array(sovereign_pda.address);
        let pool_key = Pubkey::new_from_array(pool_pda.address);
        let mut sovereign_data = encode_account(&sovereign).unwrap();
        let mut pool_data = encode_account(&pool).unwrap();
        let mut sovereign_lamports = 1;
        let mut pool_lamports = 1;
        let sovereign_account = AccountInfo::new(
            &sovereign_key,
            true,
            false,
            &mut sovereign_lamports,
            &mut sovereign_data,
            &coordinator,
            false,
            0,
        );
        let pool_account = AccountInfo::new(
            &pool_key,
            false,
            true,
            &mut pool_lamports,
            &mut pool_data,
            &engine,
            false,
            0,
        );
        run(&sovereign_account, &pool_account, &engine, &coordinator);
    }

    fn update<Account: AccountLayout>(
        account: &AccountInfo<'_>,
        change: impl FnOnce(&mut Account),
    ) {
        let mut value = decode_runtime_account(account, account.key, account.owner).unwrap();
        change(&mut value);
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&encode_account(&value).unwrap());
    }

    fn bytes(account: &AccountInfo<'_>) -> Vec<u8> {
        account.try_borrow_data().unwrap().to_vec()
    }

    fn with_update_accounts(run: impl for<'info> FnOnce(&[AccountInfo<'info>], &Pubkey, &Pubkey)) {
        with_update_token_accounts(false, false, run);
    }

    fn with_update_token_accounts(
        token_2022: bool,
        transfer_fee: bool,
        run: impl for<'info> FnOnce(&[AccountInfo<'info>], &Pubkey, &Pubkey),
    ) {
        with_vault_accounts(token_2022, transfer_fee, |vaults, ids| {
            let sovereign = &vaults[0];
            let pool = &vaults[1];
            let engine = &ids.engine;
            let coordinator = &ids.coordinator;
            let loaded = load_fee_policy_accounts(sovereign, pool, engine, coordinator).unwrap();
            let protocol_pda = CoordinatorPda::ProtocolState
                .derive(&coordinator.to_bytes())
                .unwrap();
            let event = CoordinatorPda::EventAuthority
                .derive(&coordinator.to_bytes())
                .unwrap();
            let keys = [
                Pubkey::new_from_array(loaded.sovereign.creator),
                Pubkey::new_from_array(protocol_pda.address),
                *sovereign.key,
                *pool.key,
                Pubkey::new_from_array(loaded.pool.gor_vault),
                Pubkey::new_from_array(loaded.pool.token_vault),
                *engine,
                Pubkey::new_from_array(event.address),
                *coordinator,
                *vaults[4].key,
                Pubkey::new_from_array(
                    coordinator_ownership_pda(sovereign.key, coordinator).address,
                ),
                Pubkey::new_from_array(engine_ownership_pda(pool.key, engine).address),
            ];
            let system = Pubkey::new_from_array([0; 32]);
            let owners = [
                system,
                *coordinator,
                *coordinator,
                *engine,
                *engine,
                Pubkey::new_from_array(loaded.pool.token_program),
                system,
                system,
                system,
                *vaults[4].owner,
                *coordinator,
                *engine,
            ];
            let mut protocol_data = vec![0; ProtocolState::LEN];
            protocol_data[..8].copy_from_slice(&discriminator("account", ProtocolState::NAME));
            protocol_data[8] = ProtocolState::VERSION;
            let mut data = [
                vec![],
                protocol_data,
                bytes(sovereign),
                bytes(pool),
                bytes(&vaults[2]),
                bytes(&vaults[3]),
                vec![],
                vec![],
                vec![],
                bytes(&vaults[4]),
                sovereign_protocol_abi::encode_account(
                    &sovereign_protocol_abi::accounts::SovereignOwnershipV1 {
                        account_version: 1,
                        bump: coordinator_ownership_pda(sovereign.key, coordinator).bump,
                        authority: ownership_authority(
                            sovereign.key,
                            pool.key,
                            loaded.sovereign.creator,
                        ),
                        sale_nonce: 0,
                        offer: sovereign_protocol_abi::accounts::OwnershipOfferV1 {
                            active: false,
                            price_lamports: 0,
                            expires_at_slot: 0,
                            designated_buyer: sovereign_protocol_abi::primitives::OptionalPubkey {
                                present: false,
                                key: [0; 32],
                            },
                        },
                    },
                )
                .unwrap(),
                sovereign_protocol_abi::encode_account(
                    &sovereign_protocol_abi::accounts::EngineOwnershipV1 {
                        account_version: 1,
                        bump: engine_ownership_pda(pool.key, engine).bump,
                        authority: ownership_authority(
                            sovereign.key,
                            pool.key,
                            loaded.sovereign.creator,
                        ),
                    },
                )
                .unwrap(),
            ];
            let mut lamports = [1; 12];
            for (target, source) in [(2, 0), (3, 1), (4, 2), (5, 3), (9, 4)] {
                lamports[target] = vaults[source].lamports();
            }
            let accounts: Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut data)
                .zip(&mut lamports)
                .enumerate()
                .map(|(index, (((key, owner), data), lamports))| {
                    AccountInfo::new(
                        key,
                        index == 0,
                        matches!(index, 2 | 3 | 10),
                        lamports,
                        data,
                        owner,
                        matches!(index, 6 | 8),
                        0,
                    )
                })
                .collect();
            update::<ProtocolState>(&accounts[1], |state| {
                state.bump = protocol_pda.bump;
                state.max_swap_fee_bps = 2_000;
            });
            run(&accounts, engine, coordinator);
        });
    }

    fn coordinator_ownership_pda(
        sovereign: &Pubkey,
        coordinator: &Pubkey,
    ) -> sovereign_protocol_abi::pda::CanonicalPda {
        sovereign_protocol_abi::pda::OwnershipPda::Coordinator {
            sovereign: &sovereign.to_bytes(),
        }
        .derive(&coordinator.to_bytes())
        .unwrap()
    }

    fn engine_ownership_pda(
        pool: &Pubkey,
        engine: &Pubkey,
    ) -> sovereign_protocol_abi::pda::CanonicalPda {
        sovereign_protocol_abi::pda::OwnershipPda::Engine {
            engine_pool: &pool.to_bytes(),
        }
        .derive(&engine.to_bytes())
        .unwrap()
    }

    fn ownership_authority(
        sovereign: &Pubkey,
        pool: &Pubkey,
        creator: [u8; 32],
    ) -> sovereign_protocol_abi::accounts::OwnershipAuthorityV1 {
        sovereign_protocol_abi::accounts::OwnershipAuthorityV1 {
            sovereign: sovereign.to_bytes(),
            engine_pool: pool.to_bytes(),
            original_creator: creator,
            current_owner: creator,
            permanently_locked: false,
            ownership_revision: 0,
        }
    }

    fn engine_accounts<'info>(accounts: &[AccountInfo<'info>]) -> Vec<AccountInfo<'info>> {
        let mut engine: Vec<_> = [2, 3, 4, 5, 1, 9, 10, 11]
            .iter()
            .map(|index| accounts[*index].clone())
            .collect();
        engine[0].is_signer = true;
        engine[0].is_writable = false;
        engine[6].is_writable = false;
        engine
    }

    fn with_vault_accounts(
        token_2022: bool,
        transfer_fee: bool,
        run: impl for<'info> FnOnce(&[AccountInfo<'info>], &crate::dispatch::ProgramIds),
    ) {
        with_accounts(|sovereign, pool, engine, coordinator| {
            use solana_program_option::COption;
            use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
            use spl_token_2022::{
                extension::transfer_fee::TransferFeeConfig,
                state::{Account, AccountState},
            };
            let mut loaded =
                load_fee_policy_accounts(sovereign, pool, engine, coordinator).unwrap();
            let token_program = if token_2022 {
                TOKEN_2022_PROGRAM
            } else {
                LEGACY_TOKEN_PROGRAM
            };
            loaded.sovereign.token_program = token_program.to_bytes();
            loaded.pool.token_program = token_program.to_bytes();
            loaded.pool.spendable_token_reserve = 800;
            loaded.pool.outstanding_settled_tokens = 200;
            loaded.pool.principal_gor_reserve = 50;
            loaded.pool.unclaimed_creator_fees = 10;
            loaded.pool.cumulative_creator_fees_accrued = 30;
            loaded.pool.cumulative_creator_fees_claimed = 20;
            let gor = GorVault {
                account_version: GorVault::VERSION,
                bump: loaded.pool.gor_vault_bump,
                vault_state: VaultState::Active,
                sovereign: sovereign.key.to_bytes(),
                engine_pool: pool.key.to_bytes(),
                rent_refund_recipient: [14; 32],
                accounted_principal_gor: 50,
                accounted_creator_fees: 10,
            };
            let keys = [
                *sovereign.key,
                *pool.key,
                Pubkey::new_from_array(loaded.pool.gor_vault),
                Pubkey::new_from_array(loaded.pool.token_vault),
                Pubkey::new_from_array(loaded.pool.token_mint),
            ];
            let owners = [*coordinator, *engine, *engine, token_program, token_program];
            let mut mint = crate::mint::tests::base_mint();
            mint.decimals = loaded.pool.token_decimals;
            let token = Account {
                mint: keys[4],
                owner: keys[1],
                amount: 807,
                delegate: COption::None,
                state: AccountState::Initialized,
                is_native: COption::None,
                delegated_amount: 0,
                close_authority: COption::None,
            };
            let mut data = [
                loaded.sovereign.encode().unwrap(),
                encode_account(&loaded.pool).unwrap(),
                encode_account(&gor).unwrap(),
                crate::token_vault::tests::account_bytes(
                    token,
                    token_2022,
                    transfer_fee.then_some(9),
                ),
                crate::mint::tests::mint_bytes(mint, transfer_fee.then(TransferFeeConfig::default)),
            ];
            let rent = solana_sysvar::rent::Rent::default();
            let mut lamports: Vec<_> = data
                .iter()
                .map(|bytes| rent.minimum_balance(bytes.len()))
                .collect();
            lamports[2] += 63;
            let accounts: Vec<_> = keys
                .iter()
                .zip(&owners)
                .zip(&mut data)
                .zip(&mut lamports)
                .map(|(((key, owner), data), lamports)| {
                    AccountInfo::new(key, false, false, lamports, data, owner, false, 0)
                })
                .collect();
            run(
                &accounts,
                &crate::dispatch::ProgramIds {
                    coordinator: *coordinator,
                    engine: *engine,
                },
            );
        });
    }

    fn load_vault_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
    ) -> Result<LoadedFeePolicyVaults, RuntimeError> {
        load_fee_policy_vaults_with_rent(
            &accounts[0],
            &accounts[1],
            &accounts[2],
            &accounts[3],
            &accounts[4],
            ids,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
    }

    #[test]
    fn fee_policy_vaults_separate_donations_and_withheld_tokens_without_mutation() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_vault_accounts(token_2022, transfer_fee, |accounts, ids| {
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let loaded = load_vault_fixture(accounts, ids).unwrap();
                assert_eq!(loaded.gor_surplus, 3);
                assert_eq!(loaded.token_surplus, 7);
                assert_eq!(loaded.token_balances.spendable_tokens, 807);
                assert_eq!(
                    loaded.token_balances.withheld_tokens,
                    if transfer_fee { 9 } else { 0 }
                );
                assert_eq!(loaded.accounts.pool.outstanding_settled_tokens, 200);
                assert_eq!(loaded.accounts.pool.principal_gor_reserve, 50);
                assert_eq!(loaded.accounts.pool.unclaimed_creator_fees, 10);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    fn load_with_vault_data(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        index: usize,
        replacement: Vec<u8>,
    ) -> Result<LoadedFeePolicyVaults, RuntimeError> {
        let mut data: Vec<_> = accounts.iter().map(bytes).collect();
        data[index] = replacement;
        let mut lamports: Vec<_> = accounts.iter().map(AccountInfo::lamports).collect();
        let infos: Vec<_> = accounts
            .iter()
            .zip(&mut data)
            .zip(&mut lamports)
            .map(|((account, data), lamports)| {
                AccountInfo::new(
                    account.key,
                    account.is_signer,
                    account.is_writable,
                    lamports,
                    data,
                    account.owner,
                    account.executable,
                    0,
                )
            })
            .collect();
        load_vault_fixture(&infos, ids)
    }

    #[test]
    fn fee_policy_vaults_reject_spoofed_accounts_and_programs() {
        with_vault_accounts(true, true, |accounts, ids| {
            for index in 0..accounts.len() {
                for mutation in 0..3 {
                    let mut forged = accounts.to_vec();
                    match mutation {
                        0 => forged[index].key = &WRONG,
                        1 => forged[index].owner = &WRONG,
                        _ => forged[index].executable = true,
                    }
                    assert!(
                        load_vault_fixture(&forged, ids).is_err(),
                        "account {index}, mutation {mutation}"
                    );
                }
            }
            for ids in [
                crate::dispatch::ProgramIds {
                    coordinator: WRONG,
                    ..*ids
                },
                crate::dispatch::ProgramIds {
                    engine: WRONG,
                    ..*ids
                },
            ] {
                assert!(load_vault_fixture(accounts, &ids).is_err());
            }
            update::<SovereignV2>(&accounts[0], |state| state.token_program = WRONG.to_bytes());
            update::<EnginePoolV2>(&accounts[1], |state| state.token_program = WRONG.to_bytes());
            assert_eq!(
                load_vault_fixture(accounts, ids),
                Err(RuntimeError::UnsupportedTokenProgram)
            );
        });
    }

    #[test]
    fn fee_policy_vaults_reject_forged_gor_metadata_and_accounting() {
        with_vault_accounts(false, false, |accounts, ids| {
            let original = bytes(&accounts[2]);
            for field in 0..6 {
                update::<GorVault>(&accounts[2], |state| match field {
                    0 => state.bump = state.bump.wrapping_sub(1),
                    1 => state.sovereign = WRONG.to_bytes(),
                    2 => state.engine_pool = WRONG.to_bytes(),
                    3 => state.vault_state = VaultState::Drained,
                    4 => state.accounted_principal_gor += 1,
                    _ => state.accounted_creator_fees += 1,
                });
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(if field < 4 {
                        RuntimeError::AccountRelationship
                    } else {
                        RuntimeError::VaultAccountingMismatch
                    })
                );
                accounts[2]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
            let original = bytes(&accounts[1]);
            for field in 0..7 {
                update::<EnginePoolV2>(&accounts[1], |state| match field {
                    0 => state.outstanding_settled_tokens += 1,
                    1 => state.spendable_token_reserve = state.initial_spendable_inventory + 1,
                    2 => {
                        state.cumulative_creator_fees_claimed =
                            state.cumulative_creator_fees_accrued + 1
                    }
                    3 => state.unclaimed_creator_fees += 1,
                    4 => state.cumulative_creator_fees_accrued += 1,
                    5 => state.cumulative_creator_fees_claimed += 1,
                    _ => state.principal_gor_reserve += 1,
                });
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(RuntimeError::VaultAccountingMismatch)
                );
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_vaults_enforce_rent_principal_fees_and_checked_gor_sums() {
        with_vault_accounts(false, false, |accounts, ids| {
            let rent = solana_sysvar::rent::Rent::default();
            let minimum = rent.minimum_balance(GorVault::LEN);
            for balance in [0, minimum - 1, minimum, minimum + 50, minimum + 59] {
                **accounts[2].try_borrow_mut_lamports().unwrap() = balance;
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(RuntimeError::GorVaultInsolvent)
                );
            }
            **accounts[2].try_borrow_mut_lamports().unwrap() = minimum + 60;
            assert_eq!(load_vault_fixture(accounts, ids).unwrap().gor_surplus, 0);
            let token_minimum = rent.minimum_balance(accounts[3].data_len());
            **accounts[3].try_borrow_mut_lamports().unwrap() = token_minimum - 1;
            assert_eq!(
                load_vault_fixture(accounts, ids),
                Err(RuntimeError::TokenVaultInsolvent)
            );
            **accounts[3].try_borrow_mut_lamports().unwrap() = token_minimum;
            update::<EnginePoolV2>(&accounts[1], |state| state.principal_gor_reserve = u64::MAX);
            update::<GorVault>(&accounts[2], |state| {
                state.accounted_principal_gor = u64::MAX
            });
            assert_eq!(
                load_vault_fixture(accounts, ids),
                Err(RuntimeError::Math(
                    sovereign_engine_math::MathError::ArithmeticOverflow
                ))
            );
        });
    }

    #[test]
    fn fee_policy_vaults_reject_unsafe_token_state_and_never_spend_withheld_fees() {
        use solana_program_option::COption;
        use solana_program_pack::Pack;
        use spl_token_2022::state::{Account, AccountState};
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_vault_accounts(token_2022, transfer_fee, |accounts, ids| {
                let original = bytes(&accounts[3]);
                let base = Account::unpack_from_slice(&original[..Account::LEN]).unwrap();
                for field in 0..8 {
                    let mut changed = base;
                    match field {
                        0 => changed.mint = WRONG,
                        1 => changed.owner = WRONG,
                        2 => changed.state = AccountState::Frozen,
                        3 => changed.state = AccountState::Uninitialized,
                        4 => changed.delegate = COption::Some(WRONG),
                        5 => changed.delegated_amount = 1,
                        6 => changed.close_authority = COption::Some(WRONG),
                        _ => changed.amount = 799,
                    }
                    changed.pack_into_slice(
                        &mut accounts[3].try_borrow_mut_data().unwrap()[..Account::LEN],
                    );
                    let result = load_vault_fixture(accounts, ids);
                    if field == 7 {
                        assert_eq!(result, Err(RuntimeError::TokenVaultInsolvent));
                    } else {
                        assert!(result.is_err(), "field {field}");
                    }
                    accounts[3]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&original);
                }
                let mut exact = base;
                exact.amount = 800;
                exact.pack_into_slice(
                    &mut accounts[3].try_borrow_mut_data().unwrap()[..Account::LEN],
                );
                assert_eq!(load_vault_fixture(accounts, ids).unwrap().token_surplus, 0);
            });
        }
    }

    #[test]
    fn fee_policy_vaults_bind_live_mint_and_require_exact_account_extensions() {
        use solana_program_pack::Pack;
        use spl_token_2022::state::{Account, Mint};
        for transfer_fee in [false, true] {
            with_vault_accounts(true, transfer_fee, |accounts, ids| {
                let mint_bytes = bytes(&accounts[4]);
                let mut mint = Mint::unpack_from_slice(&mint_bytes[..Mint::LEN]).unwrap();
                mint.decimals += 1;
                mint.pack_into_slice(&mut accounts[4].try_borrow_mut_data().unwrap()[..Mint::LEN]);
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(RuntimeError::AccountRelationship)
                );
                accounts[4]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&mint_bytes);
                for index in 2..=4 {
                    let original = bytes(&accounts[index]);
                    for length in 0..original.len() {
                        assert!(
                            load_with_vault_data(accounts, ids, index, original[..length].to_vec())
                                .is_err(),
                            "account {index}, length {length}"
                        );
                    }
                    let mut trailing = original;
                    trailing.push(0);
                    assert!(load_with_vault_data(accounts, ids, index, trailing).is_err());
                }
                let base =
                    Account::unpack_from_slice(&bytes(&accounts[3])[..Account::LEN]).unwrap();
                let no_immutable_owner =
                    crate::token_vault::tests::account_bytes(base, false, None);
                assert!(load_with_vault_data(accounts, ids, 3, no_immutable_owner).is_err());
                let mismatched_fee = crate::token_vault::tests::account_bytes(
                    base,
                    true,
                    (!transfer_fee).then_some(0),
                );
                assert!(load_with_vault_data(accounts, ids, 3, mismatched_fee).is_err());
            });
        }
    }

    #[test]
    fn fee_policy_vaults_propagate_data_lamport_and_rent_failures_without_writes() {
        with_vault_accounts(true, true, |accounts, ids| {
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for account in accounts {
                let _borrow = account.try_borrow_mut_data().unwrap();
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            for account in &accounts[2..4] {
                let _borrow = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    load_vault_fixture(accounts, ids),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
            assert_eq!(
                load_fee_policy_vaults_with_rent(
                    &accounts[0],
                    &accounts[1],
                    &accounts[2],
                    &accounts[3],
                    &accounts[4],
                    ids,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                ),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
            );
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    fn replacement(accounts: &[AccountInfo<'_>]) -> InventoryFeePolicyV1 {
        let sovereign =
            load_financial_sovereign(&accounts[2], accounts[2].key, accounts[2].owner).unwrap();
        let mut policy = sovereign.fee_policy.clone();
        policy.revision += 1;
        policy.sell_fee_bps += 10;
        policy
    }

    fn validate_both(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        expected_revision: u64,
        policy: InventoryFeePolicyV1,
    ) -> [Result<ValidatedFeePolicyUpdate, FeePolicyUpdateError>; 2] {
        let before: Vec<_> = accounts
            .iter()
            .map(|account| (bytes(account), account.lamports()))
            .collect();
        let coordinator_data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
            expected_revision,
            policy: policy.clone(),
        }
        .encode()
        .unwrap();
        let engine_data = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
            expected_revision,
            policy,
        }
        .encode()
        .unwrap();
        let result = [
            validate_coordinator_fee_policy_update_with_rent(
                coordinator,
                coordinator,
                engine,
                accounts,
                &coordinator_data,
                || Ok(solana_sysvar::rent::Rent::default()),
            ),
            validate_engine_fee_policy_update_with_rent(
                engine,
                engine,
                coordinator,
                &engine_accounts(accounts),
                &engine_data,
                || Ok(solana_sysvar::rent::Rent::default()),
            ),
        ];
        assert_eq!(
            before,
            accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect::<Vec<_>>()
        );
        result
    }

    fn prepare_update_fixture(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
    ) -> PreparedFeePolicyUpdate {
        let data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
            expected_revision: 7,
            policy: replacement(accounts),
        }
        .encode()
        .unwrap();
        prepare_coordinator_fee_policy_update_with_rent(
            coordinator,
            coordinator,
            engine,
            accounts,
            &data,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
        .unwrap()
    }

    fn simulate_policy_update(
        accounts: &[AccountInfo<'_>],
        prepared: &PreparedFeePolicyUpdate,
    ) -> Vec<u8> {
        update::<EnginePoolV2>(&accounts[3], |pool| {
            pool.fee_policy = prepared.validated.replacement.clone()
        });
        sovereign_protocol_abi::return_data::encode_engine_return(
            &accounts[2].key.to_bytes(),
            &accounts[3].key.to_bytes(),
            &prepared.expected_return,
        )
        .unwrap()
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PolicyCpiBehavior {
        Execute,
        RetainStale,
        SilentWrite,
        Clear,
        WrongProducer,
        Truncate,
        WrongVersion,
        WrongOperation,
        WrongIdentity,
        WrongCap,
        FalseSuccess,
        PoolDrift,
        ProtocolDrift,
        CoordinatorOwnershipDrift,
        EngineOwnershipDrift,
        FailBefore,
        FailAfter,
        EventFail,
    }

    struct PolicyCpi {
        coordinator: Pubkey,
        engine: Pubkey,
        instruction: solana_instruction::Instruction,
        returned: Option<(Pubkey, Vec<u8>)>,
        behavior: PolicyCpiBehavior,
        calls: Vec<&'static str>,
        events: Vec<InventoryFeePolicyUpdatedV1>,
    }

    impl PolicyCpi {
        fn new(
            accounts: &[AccountInfo<'_>],
            engine: &Pubkey,
            coordinator: &Pubkey,
            behavior: PolicyCpiBehavior,
        ) -> Self {
            let prepared = prepare_update_fixture(accounts, engine, coordinator);
            Self::with_prepared(accounts, engine, coordinator, behavior, prepared)
        }

        fn with_prepared(
            accounts: &[AccountInfo<'_>],
            engine: &Pubkey,
            coordinator: &Pubkey,
            behavior: PolicyCpiBehavior,
            prepared: PreparedFeePolicyUpdate,
        ) -> Self {
            Self {
                coordinator: *coordinator,
                engine: *engine,
                instruction: prepared.engine_cpi_instruction().unwrap(),
                returned: Some((
                    *engine,
                    sovereign_protocol_abi::return_data::encode_engine_return(
                        &accounts[2].key.to_bytes(),
                        &accounts[3].key.to_bytes(),
                        &prepared.expected_return,
                    )
                    .unwrap(),
                )),
                behavior,
                calls: Vec::new(),
                events: Vec::new(),
            }
        }
    }

    #[cfg(all(
        feature = "eligibility-management-sbf-fixture",
        feature = "approval-sbf-fixture"
    ))]
    pub(crate) fn execute_validator_policy_update(
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        valid_accounts: &[AccountInfo<'_>],
        valid_data: &[u8],
        data: &[u8],
        clock: solana_sysvar::clock::Clock,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), RuntimeError> {
        let prepared = prepare_coordinator_fee_policy_update_with_rent(
            &ids.coordinator,
            &ids.coordinator,
            &ids.engine,
            valid_accounts,
            valid_data,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
        .map_err(RuntimeError::from)?;
        let mut backend = PolicyCpi::with_prepared(
            valid_accounts,
            &ids.engine,
            &ids.coordinator,
            PolicyCpiBehavior::Execute,
            prepared,
        );
        let result = execute_coordinator_fee_policy_update_with(
            &ids.coordinator,
            &ids.coordinator,
            &ids.engine,
            accounts,
            data,
            || Ok((solana_sysvar::rent::Rent::default(), clock)),
            &mut backend,
        );
        if result.is_err() {
            assert!(backend.calls.is_empty(), "Rejected update must precede CPI");
        }
        let event = result.map_err(RuntimeError::from)?;
        assert_eq!(backend.events, vec![event.clone()]);
        let (program, returned) = backend.returned.unwrap();
        assert_eq!(program, ids.engine);
        Ok((
            event.encode_cpi().map_err(RuntimeError::Abi)?,
            Some(returned),
        ))
    }

    impl crate::cpi::CpiBackend for PolicyCpi {
        fn current_slot(&mut self) -> Result<u64, RuntimeError> {
            panic!("Fee policy CPI must not read the clock");
        }

        fn set_return_data(&mut self, data: &[u8]) {
            self.calls.push("sentinel");
            assert_eq!(data, b"SOVCPI\0\x01");
            self.returned = Some((self.coordinator, data.to_vec()));
        }

        fn invoke_signed(
            &mut self,
            instruction: &solana_instruction::Instruction,
            accounts: &[AccountInfo<'_>],
            signer_seeds: &[&[&[u8]]],
        ) -> Result<(), ProgramError> {
            if instruction.program_id == self.coordinator {
                self.calls.push("event");
                assert_eq!(self.calls, ["sentinel", "invoke", "read", "event"]);
                assert_eq!(accounts.len(), 2);
                assert_eq!(accounts[1].key, &self.coordinator);
                assert!(accounts[1].executable);
                assert!(!accounts[0].is_signer);
                assert!(!accounts[0].is_writable);
                assert_eq!(
                    instruction.accounts,
                    alloc::vec![solana_instruction::AccountMeta::new_readonly(
                        *accounts[0].key,
                        true
                    ),]
                );
                assert_eq!(signer_seeds.len(), 1);
                assert_eq!(signer_seeds[0].len(), 2);
                assert_eq!(signer_seeds[0][0], b"__event_authority");
                assert_eq!(
                    Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                    *accounts[0].key
                );
                let mut authority = accounts[0].clone();
                authority.is_signer = true;
                process_fee_policy_event_cpi(
                    &self.coordinator,
                    &self.coordinator,
                    &[authority],
                    &instruction.data,
                )
                .unwrap();
                assert_eq!(instruction.data.len(), 459);
                self.events
                    .push(InventoryFeePolicyUpdatedV1::decode_cpi(&instruction.data).unwrap());
                if self.behavior == PolicyCpiBehavior::EventFail {
                    return Err(ProgramError::Custom(6789));
                }
                return Ok(());
            }
            self.calls.push("invoke");
            assert_eq!(instruction, &self.instruction);
            assert_eq!(accounts.len(), 9);
            assert_eq!(accounts[8].key, &self.engine);
            assert!(accounts[8].executable);
            assert_eq!(signer_seeds.len(), 1);
            assert_eq!(signer_seeds[0].len(), 3);
            assert_eq!(signer_seeds[0][0], b"sovereign");
            assert_eq!(
                Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                *accounts[0].key,
            );
            assert!(!accounts[0].is_signer);
            assert!(accounts[0].is_writable);
            let mut callee = accounts[..8].to_vec();
            for (index, (account, meta)) in callee.iter_mut().zip(&instruction.accounts).enumerate()
            {
                assert_eq!(account.key, &meta.pubkey);
                assert_eq!(meta.is_signer, index == 0);
                assert_eq!(meta.is_writable, index == 1);
                assert!(!meta.is_writable || account.is_writable);
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
            }
            if self.behavior == PolicyCpiBehavior::FailBefore {
                return Err(ProgramError::Custom(4321));
            }
            if self.behavior == PolicyCpiBehavior::RetainStale {
                return Ok(());
            }
            let before = bytes(&callee[1]);
            let mut published = None;
            execute_engine_fee_policy_update_with(
                &self.engine,
                &self.engine,
                &self.coordinator,
                &callee,
                &instruction.data,
                || Ok(solana_sysvar::rent::Rent::default()),
                |data| published = Some((self.engine, data.to_vec())),
            )
            .unwrap();
            if self.behavior != PolicyCpiBehavior::SilentWrite {
                self.returned = published;
            }
            match self.behavior {
                PolicyCpiBehavior::Clear => self.returned = None,
                PolicyCpiBehavior::WrongProducer => self.returned.as_mut().unwrap().0 = WRONG,
                PolicyCpiBehavior::Truncate => {
                    self.returned.as_mut().unwrap().1.pop();
                }
                PolicyCpiBehavior::WrongVersion => self.returned.as_mut().unwrap().1[8] = 1,
                PolicyCpiBehavior::WrongOperation => self.returned.as_mut().unwrap().1[9] = 3,
                PolicyCpiBehavior::WrongIdentity => self.returned.as_mut().unwrap().1[12] ^= 1,
                PolicyCpiBehavior::WrongCap => self.returned.as_mut().unwrap().1[276] ^= 1,
                PolicyCpiBehavior::FalseSuccess => callee[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&before),
                PolicyCpiBehavior::PoolDrift => {
                    update::<EnginePoolV2>(&callee[1], |pool| pool.active_bin += 1)
                }
                PolicyCpiBehavior::ProtocolDrift => {
                    update::<ProtocolState>(&callee[4], |protocol| protocol.max_swap_fee_bps -= 10)
                }
                PolicyCpiBehavior::CoordinatorOwnershipDrift => {
                    callee[6].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                PolicyCpiBehavior::EngineOwnershipDrift => {
                    callee[7].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                PolicyCpiBehavior::FailAfter => return Err(ProgramError::Custom(4321)),
                _ => {}
            }
            Ok(())
        }

        fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
            self.calls.push("read");
            self.returned.clone()
        }
    }

    fn update_request(accounts: &[AccountInfo<'_>]) -> Vec<u8> {
        CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
            expected_revision: 7,
            policy: replacement(accounts),
        }
        .encode()
        .unwrap()
    }

    fn pricing_policy() -> InventoryFeePolicyV1 {
        let mut buy_tiers = [sovereign_protocol_abi::fee_policy::BuyFeeTierV1::default(); 8];
        for (index, (starts_at_outstanding, fee_bps)) in
            [(0, 10), (200, 500), (400, 1000)].into_iter().enumerate()
        {
            buy_tiers[index] = sovereign_protocol_abi::fee_policy::BuyFeeTierV1 {
                starts_at_outstanding,
                fee_bps,
            };
        }
        InventoryFeePolicyV1 {
            format_version: 1,
            buy_tier_count: 3,
            sell_fee_bps: 300,
            revision: 7,
            initial_inventory: 1000,
            buy_tiers,
        }
    }

    #[test]
    fn fee_policy_math_bridge_preserves_stored_rates_when_live_cap_falls() {
        let policy = pricing_policy();
        let encoded = policy.encode().unwrap();
        let math = math_fee_policy(&policy).unwrap();
        assert_eq!(math.initial_inventory(), 1000);
        assert_eq!(math.sell_fee_bps(), 300);
        assert_eq!(math.buy_tiers().len(), 3);
        assert_eq!(math.buy_tiers()[2].fee_bps, 1000);
        assert_eq!(math.effective_sell_fee(10, 10), Ok(10));
        assert_eq!(math.effective_sell_fee(2000, 300), Ok(300));
        assert_eq!(policy.encode().unwrap(), encoded);
    }

    #[test]
    fn fee_policy_math_bridge_rejects_noncanonical_values_before_tier_slicing() {
        for mutation in 0..5 {
            let mut policy = pricing_policy();
            match mutation {
                0 => policy.buy_tier_count = 255,
                1 => policy.buy_tier_count = 0,
                2 => policy.buy_tiers[7].fee_bps = 10,
                3 => policy.buy_tiers[0].starts_at_outstanding = 1,
                _ => policy.format_version = 2,
            }
            assert!(matches!(
                math_fee_policy(&policy),
                Err(FeePolicyPricingError::Runtime(RuntimeError::Abi(_)))
            ));
        }
    }

    fn pricing_accounts<'borrow, 'info>(
        accounts: &'borrow [AccountInfo<'info>],
    ) -> FeePolicyPricingAccounts<'borrow, 'info> {
        FeePolicyPricingAccounts {
            protocol: &accounts[1],
            sovereign: &accounts[2],
            pool: &accounts[3],
            gor_vault: &accounts[4],
            token_vault: &accounts[5],
            mint: &accounts[9],
        }
    }

    fn install_pricing_fixture(accounts: &[AccountInfo<'_>]) {
        update::<SovereignV2>(&accounts[2], |state| state.fee_policy = pricing_policy());
        update::<EnginePoolV2>(&accounts[3], |state| {
            state.fee_policy = pricing_policy();
            state.virtual_gor_offset = 1000;
        });
        update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 2000);
    }

    fn pricing_fixture(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        revision: u64,
    ) -> Result<FeePolicyPricing, FeePolicyPricingError> {
        load_fee_policy_pricing_with_rent(
            pricing_accounts(accounts),
            &crate::dispatch::ProgramIds {
                coordinator: *coordinator,
                engine: *engine,
            },
            revision,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
    }

    fn pricing_bins() -> [sovereign_engine_math::BuyBin; 2] {
        [
            sovereign_engine_math::BuyBin {
                index: 0,
                original_capacity: 600,
                tokens_remaining: 400,
                gor_locked: 50,
            },
            sovereign_engine_math::BuyBin {
                index: 1,
                original_capacity: 400,
                tokens_remaining: 400,
                gor_locked: 0,
            },
        ]
    }

    #[test]
    fn fee_policy_pricing_binds_math_to_accounted_reserves_across_token_layouts() {
        use sovereign_engine_math::fee_policy::{BuyFeeTier, InventoryFeePolicy, TieredBuyRequest};
        let reference_policy = InventoryFeePolicy::new(
            1000,
            300,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: 200,
                    fee_bps: 500,
                },
                BuyFeeTier {
                    starts_at_outstanding: 400,
                    fee_bps: 1000,
                },
            ],
            2000,
        )
        .unwrap();
        let expected = reference_policy
            .plan_buy(
                &pricing_bins(),
                &TieredBuyRequest {
                    gor_input: 1000,
                    spendable_token_reserve: 800,
                    virtual_gor_offset: 1000,
                    principal_gor_reserve: 50,
                    protocol_cap_bps: 2000,
                    max_swap_fee_bps: 1000,
                },
            )
            .unwrap();
        assert_eq!(
            expected
                .tiers
                .iter()
                .map(|tier| tier.configured_fee_bps)
                .collect::<Vec<_>>(),
            [500, 1000]
        );
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    install_pricing_fixture(accounts);
                    update::<SovereignV2>(&accounts[2], |state| {
                        state.creator_control_renounced = true
                    });
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let pricing = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
                    assert_eq!(pricing.revision(), 7);
                    assert_eq!(pricing.protocol_cap_bps(), 2000);
                    assert_eq!(pricing.outstanding_settled_tokens(), 200);
                    assert_eq!(pricing.effective_sell_fee(300), Ok(300));
                    assert_eq!(
                        pricing.plan_buy(&pricing_bins(), 1000, 1000).unwrap(),
                        expected
                    );
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                },
            );
        }
    }

    #[test]
    fn fee_policy_pricing_clamps_old_schedules_and_checks_every_consumed_tier_limit() {
        use sovereign_engine_math::fee_policy::FeePolicyError;
        with_update_accounts(|accounts, engine, coordinator| {
            install_pricing_fixture(accounts);
            let pricing = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
            assert_eq!(
                pricing.plan_buy(&pricing_bins(), 5, 500),
                Err(FeePolicyPricingError::Policy(FeePolicyError::BuyNoFill))
            );
            assert_eq!(
                pricing
                    .plan_buy(&pricing_bins(), 50, 500)
                    .unwrap()
                    .tiers
                    .len(),
                1
            );
            assert_eq!(
                pricing.plan_buy(&pricing_bins(), 1000, 500),
                Err(FeePolicyPricingError::Policy(
                    FeePolicyError::TraderFeeExceeded
                ))
            );
            assert_eq!(
                pricing.effective_sell_fee(299),
                Err(FeePolicyPricingError::Policy(
                    FeePolicyError::TraderFeeExceeded
                ))
            );
            let before_pool = bytes(&accounts[3]);
            let before_sovereign = bytes(&accounts[2]);
            for cap in [10, 200, 500, 2000] {
                update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = cap);
                let current = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
                assert_eq!(current.protocol_cap_bps(), cap);
                assert_eq!(current.effective_sell_fee(cap), Ok(300.min(cap)));
                let plan = current.plan_buy(&pricing_bins(), 2000, cap).unwrap();
                assert_eq!(plan.tiers.len(), 2);
                assert_eq!(plan.tiers[0].configured_fee_bps, 500);
                assert_eq!(plan.tiers[1].configured_fee_bps, 1000);
                assert_eq!(plan.tiers[0].effective_fee_bps, 500.min(cap));
                assert_eq!(plan.tiers[1].effective_fee_bps, 1000.min(cap));
                assert_eq!(bytes(&accounts[3]), before_pool);
                assert_eq!(bytes(&accounts[2]), before_sovereign);
            }
            for cap in [0, 9, 11, 2001, u16::MAX] {
                update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = cap);
                assert_eq!(
                    pricing_fixture(accounts, engine, coordinator, 7),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::InvalidFee))
                );
            }
        });
    }

    #[test]
    fn fee_policy_pricing_uses_reversible_raw_accounted_exposure_at_tier_boundaries() {
        with_update_accounts(|accounts, engine, coordinator| {
            install_pricing_fixture(accounts);
            let stored = pricing_policy().encode().unwrap();
            for (outstanding, tier_index, configured_fee) in
                [(400, 2, 1000), (200, 1, 500), (199, 0, 10)]
            {
                update::<EnginePoolV2>(&accounts[3], |state| {
                    state.spendable_token_reserve = 1000 - outstanding;
                    state.outstanding_settled_tokens = outstanding;
                });
                let pricing = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
                assert_eq!(pricing.outstanding_settled_tokens(), outstanding);
                let mut bins = pricing_bins();
                bins[0].tokens_remaining = 600 - outstanding;
                let plan = pricing.plan_buy(&bins, 2000, 2000).unwrap();
                assert_eq!(plan.tiers[0].tier_index, tier_index);
                assert_eq!(plan.tiers[0].configured_fee_bps, configured_fee);
                if outstanding == 199 {
                    assert_eq!(plan.tiers[0].gross_tokens, 1);
                }
                let loaded =
                    load_fee_policy_accounts(&accounts[2], &accounts[3], engine, coordinator)
                        .unwrap();
                assert_eq!(loaded.pool.fee_policy.encode().unwrap(), stored);
                assert_eq!(loaded.sovereign.fee_policy.encode().unwrap(), stored);
            }
        });
    }

    #[test]
    fn fee_policy_pricing_reloads_revision_after_a_complete_policy_update() {
        with_update_accounts(|accounts, engine, coordinator| {
            install_pricing_fixture(accounts);
            let old = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            let event = execute_coordinator_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                accounts,
                &update_request(accounts),
                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                &mut backend,
            )
            .unwrap();
            assert_eq!(
                pricing_fixture(accounts, engine, coordinator, 7),
                Err(FeePolicyPricingError::RevisionMismatch)
            );
            let current = pricing_fixture(accounts, engine, coordinator, 8).unwrap();
            assert_eq!(current.revision(), event.new_policy.revision);
            assert_eq!(current.effective_sell_fee(2000), Ok(310));
            assert_eq!(old.revision(), 7);
            assert_eq!(old.effective_sell_fee(2000), Ok(300));
        });
    }

    #[test]
    fn fee_policy_pricing_rejects_nontrading_states_and_unaccounted_exposure() {
        for mutation in 0..8 {
            with_update_accounts(|accounts, engine, coordinator| {
                install_pricing_fixture(accounts);
                match mutation {
                    0 => {
                        update::<ProtocolState>(&accounts[1], |state| state.globally_paused = true)
                    }
                    1 => update::<SovereignV2>(&accounts[2], |state| {
                        state.lifecycle = Lifecycle::Paused
                    }),
                    2 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.pool_state = EngineState::Paused
                    }),
                    3 => update::<SovereignV2>(&accounts[2], |state| {
                        state.lifecycle = Lifecycle::Closed
                    }),
                    4 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.outstanding_settled_tokens += 1
                    }),
                    5 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.spendable_token_reserve = 1001
                    }),
                    6 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.active_bin = u32::from(sovereign_engine_math::TOTAL_BINS)
                    }),
                    _ => {
                        update::<SovereignV2>(&accounts[2], |state| state.fee_policy.revision += 1)
                    }
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let result = pricing_fixture(accounts, engine, coordinator, 7);
                if mutation < 4 {
                    assert_eq!(result, Err(FeePolicyPricingError::TradingUnavailable));
                } else {
                    assert!(result.is_err());
                }
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_pricing_rejects_forged_accounts_borrows_and_insolvent_vaults() {
        with_update_accounts(|accounts, engine, coordinator| {
            install_pricing_fixture(accounts);
            for index in [1, 2, 3, 4, 5, 9] {
                for mutation in 0..3 {
                    let mut forged = accounts.to_vec();
                    match mutation {
                        0 => forged[index].key = &WRONG,
                        1 => forged[index].owner = &WRONG,
                        _ => forged[index].executable = true,
                    }
                    assert!(pricing_fixture(&forged, engine, coordinator, 7).is_err());
                }
                let held = accounts[index].try_borrow_mut_data().unwrap();
                assert_eq!(
                    pricing_fixture(accounts, engine, coordinator, 7),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
            }
            for index in [4, 5] {
                let balance = accounts[index].lamports();
                let held = accounts[index].try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    pricing_fixture(accounts, engine, coordinator, 7),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                **accounts[index].try_borrow_mut_lamports().unwrap() = 0;
                assert!(pricing_fixture(accounts, engine, coordinator, 7).is_err());
                **accounts[index].try_borrow_mut_lamports().unwrap() = balance;
            }
            assert_eq!(
                load_fee_policy_pricing_with_rent(
                    pricing_accounts(accounts),
                    &crate::dispatch::ProgramIds {
                        coordinator: *coordinator,
                        engine: *engine
                    },
                    7,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                ),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
        });
    }

    #[test]
    fn fee_policy_pricing_checks_cursor_and_reuses_planner_bin_validation() {
        use sovereign_engine_math::fee_policy::FeePolicyError;
        with_update_accounts(|accounts, engine, coordinator| {
            install_pricing_fixture(accounts);
            let pricing = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
            let mut bins = pricing_bins();
            bins[0].index = 1;
            assert_eq!(
                pricing.plan_buy(&bins, 1000, 2000),
                Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                    sovereign_engine_math::MathError::InvalidBinIndex
                )))
            );
            bins = pricing_bins();
            bins[1].index = 2;
            assert!(pricing.plan_buy(&bins, 1000, 2000).is_err());
            bins = pricing_bins();
            bins[1].tokens_remaining = 401;
            assert!(pricing.plan_buy(&bins, 5, 2000).is_err());
            assert_eq!(
                pricing.plan_buy(&[], 1000, 2000),
                Err(FeePolicyPricingError::Policy(FeePolicyError::BuyNoFill))
            );
            assert_eq!(
                pricing.plan_buy(&pricing_bins(), 0, 2000),
                Err(FeePolicyPricingError::Policy(FeePolicyError::BuyNoFill))
            );
        });
    }

    fn with_pricing_pages(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        active_bin: u32,
        indexes: &[u32],
        test: impl FnOnce(&[AccountInfo<'_>], &[sovereign_protocol_abi::accounts::BinArray]),
    ) {
        use solana_program_pack::Pack;
        use sovereign_protocol_abi::accounts::{Bin, BinArray};
        let capacity = if active_bin >= 6144 { 1_000_000 } else { 600 };
        let inventory: u64 = (0..sovereign_engine_math::CORE_BINS)
            .map(|index| sovereign_engine_math::bin_capacity(capacity, index).unwrap())
            .sum();
        let exposure =
            200.min(sovereign_engine_math::bin_capacity(capacity, active_bin as u16).unwrap());
        assert!(exposure > 0);
        let virtual_gor = inventory * 10;
        let principal =
            sovereign_engine_math::exact_bin_cost(inventory, virtual_gor, 0, exposure).unwrap();
        let mut policy = pricing_policy();
        policy.initial_inventory = inventory;
        update::<SovereignV2>(&accounts[2], |state| {
            state.initial_spendable_inventory = inventory;
            state.fee_policy = policy.clone();
        });
        update::<EnginePoolV2>(&accounts[3], |state| {
            state.initial_spendable_inventory = inventory;
            state.fee_policy = policy;
            state.spendable_token_reserve = inventory - exposure;
            state.outstanding_settled_tokens = exposure;
            state.virtual_gor_offset = virtual_gor;
            state.principal_gor_reserve = principal;
            state.active_bin = active_bin;
            state.core_bins = u32::from(sovereign_engine_math::CORE_BINS);
            state.extension_bins = u32::from(sovereign_engine_math::EXTENSION_BINS);
            state.total_bins = u32::from(sovereign_engine_math::TOTAL_BINS);
            state.bin_zero_capacity = capacity;
            state.highest_allocated_page =
                indexes.iter().copied().max().unwrap_or(active_bin / 128);
            state.open_bin_array_count = state.highest_allocated_page + 1;
        });
        update::<GorVault>(&accounts[4], |state| {
            state.accounted_principal_gor = principal
        });
        **accounts[4].try_borrow_mut_lamports().unwrap() =
            solana_sysvar::rent::Rent::default().minimum_balance(GorVault::LEN) + principal + 13;
        {
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            let mut token =
                spl_token_2022::state::Account::unpack_from_slice(&data[..165]).unwrap();
            token.amount = inventory - exposure + 7;
            token.pack_into_slice(&mut data[..165]);
        }
        let records: Vec<_> = indexes
            .iter()
            .map(|page_index| {
                let canonical = EnginePda::BinArray {
                    sovereign: &accounts[2].key.to_bytes(),
                    page_index: *page_index,
                }
                .derive(&engine.to_bytes())
                .unwrap();
                let initialized = (6250 - page_index * 128).min(128) as u16;
                let mut page = BinArray {
                    sovereign: accounts[2].key.to_bytes(),
                    engine_pool: accounts[3].key.to_bytes(),
                    rent_refund_recipient: accounts[0].key.to_bytes(),
                    page_index: *page_index,
                    initialized_bins: initialized,
                    account_version: 1,
                    bump: canonical.bump,
                    bins: [Bin {
                        original_capacity: 0,
                        tokens_remaining: 0,
                        gor_locked: 0,
                    }; 128],
                };
                for offset in 0..initialized {
                    let index = page_index * 128 + u32::from(offset);
                    let original_capacity =
                        sovereign_engine_math::bin_capacity(capacity, index as u16).unwrap();
                    page.bins[usize::from(offset)] = Bin {
                        original_capacity,
                        tokens_remaining: original_capacity
                            - if index == active_bin { exposure } else { 0 },
                        gor_locked: if index == active_bin { principal } else { 0 },
                    };
                }
                page
            })
            .collect();
        let keys: Vec<_> = indexes
            .iter()
            .map(|page_index| {
                Pubkey::new_from_array(
                    EnginePda::BinArray {
                        sovereign: &accounts[2].key.to_bytes(),
                        page_index: *page_index,
                    }
                    .derive(&engine.to_bytes())
                    .unwrap()
                    .address,
                )
            })
            .collect();
        let mut buffers: Vec<_> = records
            .iter()
            .map(|page| sovereign_protocol_abi::encode_account(page).unwrap())
            .collect();
        let mut balances = alloc::vec![solana_sysvar::rent::Rent::default().minimum_balance(BinArray::LEN); indexes.len()];
        let pages: Vec<_> = keys
            .iter()
            .zip(buffers.iter_mut())
            .zip(balances.iter_mut())
            .map(|((key, data), balance)| {
                AccountInfo::new(key, false, true, balance, data, engine, false, 0)
            })
            .collect();
        test(&pages, &records);
    }

    fn plan_sell_page_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        max_net_input: u64,
        max_swap_fee_bps: u16,
    ) -> Result<sovereign_engine_math::SellPlan, FeePolicyPricingError> {
        plan_fee_policy_sell_with_rent(
            pricing_accounts(accounts),
            pages,
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            7,
            max_net_input,
            max_swap_fee_bps,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
    }

    #[test]
    fn fee_policy_sell_planning_matches_reference_and_unwinds_across_pages_read_only() {
        use sovereign_protocol_abi::accounts::BinArray;
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    with_pricing_pages(
                        accounts,
                        engine,
                        128,
                        &[1, 0],
                        |pages, original_records| {
                            update::<ProtocolState>(&accounts[1], |protocol| {
                                protocol.max_swap_fee_bps = 2000
                            });
                            let mut records = original_records.to_vec();
                            records[1].bins[127].tokens_remaining -= 100;
                            records[1].bins[127].gor_locked = 1000;
                            update::<BinArray>(&pages[1], |page| *page = records[1].clone());
                            update::<EnginePoolV2>(&accounts[3], |pool| {
                                pool.spendable_token_reserve -= 100;
                                pool.outstanding_settled_tokens += 100;
                                pool.principal_gor_reserve += 1000;
                            });
                            update::<GorVault>(&accounts[4], |vault| {
                                vault.accounted_principal_gor += 1000
                            });
                            **accounts[4].try_borrow_mut_lamports().unwrap() += 1000;
                            let pool: EnginePoolV2 =
                                decode_runtime_account(&accounts[3], accounts[3].key, engine)
                                    .unwrap();
                            crate::token_transfer::tests::set_token_amount(
                                &accounts[5],
                                pool.spendable_token_reserve + 7,
                            )
                            .unwrap();
                            let expected_bins: Vec<_> = records
                                .iter()
                                .flat_map(|page| {
                                    page.bins[..usize::from(page.initialized_bins)]
                                        .iter()
                                        .enumerate()
                                        .rev()
                                        .map(move |(offset, bin)| sovereign_engine_math::SellBin {
                                            index: (page.page_index * 128 + offset as u32) as u16,
                                            original_capacity: bin.original_capacity,
                                            tokens_remaining: bin.tokens_remaining,
                                            gor_locked: bin.gor_locked,
                                        })
                                })
                                .filter(|bin| bin.index <= 128)
                                .collect();
                            let before: Vec<_> = accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .chain(
                                    pages
                                        .iter()
                                        .map(|account| (bytes(account), account.lamports())),
                                )
                                .collect();
                            for input in [100, 250, 300, u64::MAX] {
                                let expected = sovereign_engine_math::plan_sell(
                                    &expected_bins,
                                    input,
                                    pool.principal_gor_reserve,
                                    pool.base_price,
                                    pool.token_decimals,
                                    300,
                                )
                                .unwrap();
                                let plan = plan_sell_page_fixture(
                                    accounts,
                                    pages,
                                    engine,
                                    coordinator,
                                    input,
                                    300,
                                )
                                .unwrap();
                                assert_eq!(plan, expected);
                                assert_eq!(plan.net_tokens, input.min(300));
                                assert_eq!(plan.changes.len(), if input <= 200 { 1 } else { 2 });
                                assert_eq!(
                                    plan.next_active_bin,
                                    Some(if input < 200 {
                                        128
                                    } else if input < 300 {
                                        127
                                    } else {
                                        0
                                    })
                                );
                                assert_eq!(
                                    plan.amounts.engine_fee,
                                    plan.gross_gor_payout * 300 / 10_000
                                );
                            }
                            let prefix = plan_sell_page_fixture(
                                accounts,
                                &pages[..1],
                                engine,
                                coordinator,
                                300,
                                300,
                            )
                            .unwrap();
                            assert_eq!(prefix.net_tokens, 200);
                            assert_eq!(prefix.next_active_bin, None);
                            assert_eq!(
                                before,
                                accounts
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports()))
                                    .chain(
                                        pages
                                            .iter()
                                            .map(|account| (bytes(account), account.lamports()))
                                    )
                                    .collect::<Vec<_>>()
                            );
                        },
                    );
                },
            );
        }
    }

    #[test]
    fn fee_policy_sell_planning_uses_independent_rate_live_cap_and_trader_ceiling() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 2000);
                let first =
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 300).unwrap();
                for index in 0..2 {
                    if index == 0 {
                        update::<SovereignV2>(&accounts[2], |state| {
                            for tier in &mut state.fee_policy.buy_tiers
                                [..usize::from(state.fee_policy.buy_tier_count)]
                            {
                                tier.fee_bps = 2000;
                            }
                        });
                    } else {
                        update::<EnginePoolV2>(&accounts[3], |state| {
                            for tier in &mut state.fee_policy.buy_tiers
                                [..usize::from(state.fee_policy.buy_tier_count)]
                            {
                                tier.fee_bps = 2000;
                            }
                        });
                    }
                }
                assert_eq!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 300).unwrap(),
                    first
                );
                let sovereign_before = bytes(&accounts[2]);
                let pool_before = bytes(&accounts[3]);
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 100);
                let clamped =
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 100).unwrap();
                assert_eq!(clamped.changes, first.changes);
                assert_eq!(clamped.gross_gor_payout, first.gross_gor_payout);
                assert_eq!(
                    clamped.amounts.engine_fee,
                    clamped.gross_gor_payout * 100 / 10_000
                );
                assert!(clamped.amounts.net_gor_output > first.amounts.net_gor_output);
                assert!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 99).is_err()
                );
                assert_eq!(bytes(&accounts[2]), sovereign_before);
                assert_eq!(bytes(&accounts[3]), pool_before);
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 2000);
                assert_eq!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 300).unwrap(),
                    first
                );
            });
        });
    }

    #[test]
    fn fee_policy_sell_planning_rejects_page_order_aliases_metadata_and_corrupt_bins() {
        use sovereign_protocol_abi::accounts::BinArray;
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 256, &[2, 1, 0], |pages, _| {
                assert!(
                    plan_sell_page_fixture(accounts, &[], engine, coordinator, 200, 2000).is_err()
                );
                for indexes in [[1, 0], [0, 2], [0, 0]] {
                    let changed = [pages[indexes[0]].clone(), pages[indexes[1]].clone()];
                    assert!(plan_sell_page_fixture(
                        accounts,
                        &changed,
                        engine,
                        coordinator,
                        200,
                        2000
                    )
                    .is_err());
                }
                assert!(plan_sell_page_fixture(
                    accounts,
                    &alloc::vec![pages[0].clone(); 50],
                    engine,
                    coordinator,
                    200,
                    2000
                )
                .is_err());
                for index in 0..pages.len() {
                    for variant in 0..5 {
                        let mut changed = pages.to_vec();
                        match variant {
                            0 => changed[index].key = &WRONG,
                            1 => changed[index].owner = &WRONG,
                            2 => changed[index].is_signer = true,
                            3 => changed[index].is_writable = false,
                            _ => changed[index].executable = true,
                        }
                        assert!(plan_sell_page_fixture(
                            accounts,
                            &changed,
                            engine,
                            coordinator,
                            200,
                            2000
                        )
                        .is_err());
                    }
                }
                let before = bytes(&pages[0]);
                for variant in 0..5 {
                    update::<BinArray>(&pages[0], |page| match variant {
                        0 => page.bump ^= 1,
                        1 => page.initialized_bins -= 1,
                        2 => page.bins[0].original_capacity += 1,
                        3 => page.bins[0].gor_locked += 1,
                        _ => {
                            page.bins[127].tokens_remaining -= 1;
                            page.bins[127].gor_locked = 10;
                        }
                    });
                    assert!(plan_sell_page_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        200,
                        2000
                    )
                    .is_err());
                    pages[0]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&before);
                }
                let held = pages[0].try_borrow_mut_data().unwrap();
                assert_eq!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 2000),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                assert!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 2000).is_ok()
                );
            });
        });
    }

    #[test]
    fn fee_policy_sell_planning_reloads_revision_lifecycle_and_physical_vaults() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                let ids = crate::dispatch::ProgramIds {
                    engine: *engine,
                    coordinator: *coordinator,
                };
                let mut rent_reads = 0;
                assert!(plan_fee_policy_sell_with_rent(
                    pricing_accounts(accounts),
                    pages,
                    &ids,
                    7,
                    200,
                    2000,
                    || {
                        rent_reads += 1;
                        Ok(solana_sysvar::rent::Rent::default())
                    }
                )
                .is_ok());
                assert_eq!(rent_reads, 1);
                assert_eq!(
                    plan_fee_policy_sell_with_rent(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        8,
                        200,
                        2000,
                        || Ok(solana_sysvar::rent::Rent::default())
                    ),
                    Err(FeePolicyPricingError::RevisionMismatch)
                );
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                for variant in 0..5 {
                    match variant {
                        0 => update::<ProtocolState>(&accounts[1], |protocol| {
                            protocol.globally_paused = true
                        }),
                        1 => update::<SovereignV2>(&accounts[2], |sovereign| {
                            sovereign.lifecycle = Lifecycle::Paused
                        }),
                        2 => update::<EnginePoolV2>(&accounts[3], |pool| {
                            pool.pool_state = EngineState::Paused
                        }),
                        3 => **accounts[4].try_borrow_mut_lamports().unwrap() = 0,
                        _ => {
                            crate::token_transfer::tests::set_token_amount(&accounts[5], 0)
                                .unwrap();
                        }
                    }
                    assert!(plan_sell_page_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        200,
                        2000
                    )
                    .is_err());
                    for (account, (data, lamports)) in accounts.iter().zip(&before) {
                        account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                        **account.try_borrow_mut_lamports().unwrap() = *lamports;
                    }
                }
                for index in [2, 3] {
                    if index == 2 {
                        update::<SovereignV2>(&accounts[index], |state| {
                            state.fee_policy.revision += 1
                        });
                    } else {
                        update::<EnginePoolV2>(&accounts[index], |state| {
                            state.fee_policy.revision += 1
                        });
                    }
                }
                assert_eq!(
                    plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 2000),
                    Err(FeePolicyPricingError::RevisionMismatch)
                );
                assert!(plan_fee_policy_sell_with_rent(
                    pricing_accounts(accounts),
                    pages,
                    &ids,
                    8,
                    200,
                    2000,
                    || Ok(solana_sysvar::rent::Rent::default())
                )
                .is_ok());
            });
        });
    }

    #[test]
    fn fee_policy_sell_planning_preserves_cursor_no_fill_floor_and_final_page_rules() {
        use sovereign_engine_math::{fee_policy::FeePolicyError, MathError};
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                for input in [0, 1] {
                    assert_eq!(
                        plan_sell_page_fixture(accounts, pages, engine, coordinator, input, 2000),
                        Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                            MathError::SellNoFill
                        )))
                    );
                }
                let mut pricing = pricing_fixture(accounts, engine, coordinator, 7).unwrap();
                let bins = crate::bin_pages::load_sell_bins_v2(
                    &accounts[3],
                    pages,
                    engine,
                    coordinator,
                    accounts[2].key,
                )
                .unwrap();
                let mut changed = bins.clone();
                changed[0].index += 1;
                assert_eq!(
                    pricing.plan_sell(&changed, 200, 2000),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                        MathError::InvalidBinIndex
                    )))
                );
                pricing.base_price = u64::MAX;
                assert_eq!(
                    pricing.plan_sell(&bins, 200, 2000),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                        MathError::PriceBelowFloor
                    )))
                );
            });
        });
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 6248, &[48], |pages, records| {
                assert_eq!(records[0].initialized_bins, 106);
                let bins = crate::bin_pages::load_sell_bins_v2(
                    &accounts[3],
                    pages,
                    engine,
                    coordinator,
                    accounts[2].key,
                )
                .unwrap();
                assert_eq!(bins.len(), 105);
                assert_eq!(bins[0].index, 6248);
                assert_eq!(bins.last().unwrap().index, 6144);
                let plan = plan_sell_page_fixture(accounts, pages, engine, coordinator, 200, 2000)
                    .unwrap();
                let active = &records[0].bins[104];
                assert_eq!(
                    plan.net_tokens,
                    active.original_capacity - active.tokens_remaining
                );
                assert_eq!(plan.next_active_bin, None);
            });
        });
    }

    fn plan_page_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
    ) -> Result<sovereign_engine_math::fee_policy::TieredBuyPlan, FeePolicyPricingError> {
        plan_fee_policy_buy_with_rent(
            pricing_accounts(accounts),
            pages,
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            7,
            1_000_000_000_000,
            2000,
            || Ok(solana_sysvar::rent::Rent::default()),
        )
    }

    #[test]
    fn fee_policy_page_planning_matches_authenticated_bins_and_crosses_page_boundaries() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, records| {
                        let before: Vec<_> = accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .chain(
                                pages
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports())),
                            )
                            .collect();
                        let bins: Vec<_> = records
                            .iter()
                            .flat_map(|page| {
                                page.bins[..usize::from(page.initialized_bins)]
                                    .iter()
                                    .enumerate()
                                    .map(move |(offset, bin)| sovereign_engine_math::BuyBin {
                                        index: (page.page_index * 128 + offset as u32) as u16,
                                        original_capacity: bin.original_capacity,
                                        tokens_remaining: bin.tokens_remaining,
                                        gor_locked: bin.gor_locked,
                                    })
                            })
                            .filter(|bin| bin.index >= 127)
                            .collect();
                        let expected = pricing_fixture(accounts, engine, coordinator, 7)
                            .unwrap()
                            .plan_buy(&bins, 1_000_000_000_000, 2000)
                            .unwrap();
                        let plan = plan_page_fixture(accounts, pages, engine, coordinator).unwrap();
                        assert_eq!(plan, expected);
                        assert_eq!(plan.buy.changes[0].before.index, 127);
                        assert_eq!(plan.buy.changes[1].before.index, 128);
                        assert!(plan.buy.amounts.refunded_gor_input > 0);
                        assert_eq!(
                            before,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .chain(
                                    pages
                                        .iter()
                                        .map(|account| (bytes(account), account.lamports()))
                                )
                                .collect::<Vec<_>>()
                        );
                    });
                },
            );
        }
    }

    #[test]
    fn fee_policy_page_planning_handles_partial_ranges_and_final_106_bin_page() {
        for (active, indexes) in [(127, &[0][..]), (6144, &[48][..])] {
            with_update_accounts(|accounts, engine, coordinator| {
                with_pricing_pages(accounts, engine, active, indexes, |pages, records| {
                    let plan = plan_page_fixture(accounts, pages, engine, coordinator).unwrap();
                    let loaded = crate::bin_pages::load_buy_bins_v2(
                        &accounts[3],
                        pages,
                        engine,
                        coordinator,
                        accounts[2].key,
                    )
                    .unwrap();
                    assert_eq!(loaded.len(), if active == 127 { 1 } else { 106 });
                    assert_eq!(
                        plan.buy.changes.len(),
                        loaded.iter().filter(|bin| bin.tokens_remaining > 0).count()
                    );
                    assert_eq!(
                        plan.buy.next_active_bin,
                        if active == 127 { 127 } else { 6248 }
                    );
                    if active == 6144 {
                        assert_eq!(loaded.last().unwrap().index, 6249);
                        assert_eq!(loaded.last().unwrap().original_capacity, 0);
                        assert_eq!(loaded.last().unwrap().tokens_remaining, 0);
                    }
                    assert!(plan.buy.amounts.refunded_gor_input > 0);
                    assert!(plan.buy.spendable_token_reserve > 0);
                    assert_eq!(
                        records[0].initialized_bins,
                        if active == 127 { 128 } else { 106 }
                    );
                });
            });
        }
    }

    #[test]
    fn fee_policy_page_planning_rejects_substitutions_order_gaps_and_privileges() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1, 2], |pages, _| {
                assert!(plan_page_fixture(accounts, &[], engine, coordinator).is_err());
                assert!(plan_page_fixture(
                    accounts,
                    &[pages[1].clone(), pages[0].clone()],
                    engine,
                    coordinator
                )
                .is_err());
                assert!(plan_page_fixture(
                    accounts,
                    &[pages[0].clone(), pages[2].clone()],
                    engine,
                    coordinator
                )
                .is_err());
                assert!(plan_page_fixture(
                    accounts,
                    &[pages[0].clone(), pages[0].clone()],
                    engine,
                    coordinator
                )
                .is_err());
                assert!(plan_page_fixture(
                    accounts,
                    &alloc::vec![pages[0].clone(); 50],
                    engine,
                    coordinator
                )
                .is_err());
                for index in 0..pages.len() {
                    for mutation in 0..5 {
                        let mut forged = pages.to_vec();
                        match mutation {
                            0 => forged[index].key = &WRONG,
                            1 => forged[index].owner = &WRONG,
                            2 => forged[index].is_signer = true,
                            3 => forged[index].is_writable = false,
                            _ => forged[index].executable = true,
                        }
                        assert!(plan_page_fixture(accounts, &forged, engine, coordinator).is_err());
                    }
                }
            });
        });
    }

    #[test]
    fn fee_policy_page_planning_rejects_headers_capacities_and_hidden_accounting_changes() {
        use sovereign_protocol_abi::accounts::BinArray;
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                let original: Vec<_> = pages.iter().map(bytes).collect();
                for mutation in 0..11 {
                    update::<BinArray>(&pages[0], |page| match mutation {
                        0 => page.sovereign = WRONG.to_bytes(),
                        1 => page.engine_pool = WRONG.to_bytes(),
                        2 => page.bump ^= 1,
                        3 => page.page_index = 1,
                        4 => page.initialized_bins = 127,
                        5 => page.bins[0].original_capacity += 1,
                        6 => page.bins[0].tokens_remaining -= 1,
                        7 => page.bins[0].gor_locked = 1,
                        8 => page.bins[127].tokens_remaining += 1,
                        9 => page.bins[127].gor_locked += 1,
                        _ => page.bins[127].tokens_remaining = page.bins[127].original_capacity + 1,
                    });
                    assert!(plan_page_fixture(accounts, pages, engine, coordinator).is_err());
                    pages[0]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&original[0]);
                }
                update::<BinArray>(&pages[1], |page| page.bins[127].original_capacity += 1);
                assert!(plan_fee_policy_buy_with_rent(
                    pricing_accounts(accounts),
                    pages,
                    &crate::dispatch::ProgramIds {
                        engine: *engine,
                        coordinator: *coordinator
                    },
                    7,
                    1,
                    2000,
                    || Ok(solana_sysvar::rent::Rent::default())
                )
                .is_err());
                pages[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original[1]);
                update::<BinArray>(&pages[1], |page| {
                    page.bins[0].tokens_remaining -= 1;
                    page.bins[0].gor_locked = 1;
                });
                assert!(plan_page_fixture(accounts, pages, engine, coordinator).is_err());
            });
        });
    }

    #[test]
    fn fee_policy_page_planning_rejects_bad_pool_geometry_lengths_and_borrows() {
        use sovereign_protocol_abi::accounts::BinArray;
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                let pool_before = bytes(&accounts[3]);
                for mutation in 0..6 {
                    update::<EnginePoolV2>(&accounts[3], |pool| match mutation {
                        0 => pool.core_bins -= 1,
                        1 => pool.extension_bins -= 1,
                        2 => pool.total_bins -= 1,
                        3 => pool.bin_zero_capacity = 0,
                        4 => pool.highest_allocated_page = 49,
                        _ => pool.highest_allocated_page = 0,
                    });
                    assert!(plan_page_fixture(accounts, pages, engine, coordinator).is_err());
                    accounts[3]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&pool_before);
                }
                for page in pages {
                    let held = page.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        plan_page_fixture(accounts, pages, engine, coordinator),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                    drop(held);
                }
                for length in [0, 8, BinArray::LEN - 1, BinArray::LEN + 1] {
                    let mut data = bytes(&pages[0]);
                    data.resize(length, 0);
                    let mut balance = pages[0].lamports();
                    let malformed = AccountInfo::new(
                        pages[0].key,
                        false,
                        true,
                        &mut balance,
                        &mut data,
                        engine,
                        false,
                        0,
                    );
                    assert!(
                        plan_page_fixture(accounts, &[malformed], engine, coordinator).is_err()
                    );
                }
            });
        });
    }

    #[test]
    fn fee_policy_page_planning_reauthenticates_revision_cap_and_vaults_on_each_call() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                let ids = crate::dispatch::ProgramIds {
                    engine: *engine,
                    coordinator: *coordinator,
                };
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .chain(
                        pages
                            .iter()
                            .map(|account| (bytes(account), account.lamports())),
                    )
                    .collect();
                assert_eq!(
                    plan_fee_policy_buy_with_rent(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        6,
                        1_000_000_000_000,
                        2000,
                        || Ok(solana_sysvar::rent::Rent::default())
                    ),
                    Err(FeePolicyPricingError::RevisionMismatch)
                );
                assert_eq!(
                    plan_fee_policy_buy_with_rent(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        7,
                        1_000_000_000_000,
                        2000,
                        || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    ),
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .chain(
                            pages
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                        )
                        .collect::<Vec<_>>()
                );
                update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 10);
                let plan = plan_fee_policy_buy_with_rent(
                    pricing_accounts(accounts),
                    pages,
                    &ids,
                    7,
                    1_000_000_000_000,
                    10,
                    || Ok(solana_sysvar::rent::Rent::default()),
                )
                .unwrap();
                assert!(plan.tiers.iter().all(|tier| tier.effective_fee_bps == 10));
                **accounts[4].try_borrow_mut_lamports().unwrap() = 0;
                assert_eq!(
                    plan_page_fixture(accounts, pages, engine, coordinator),
                    Err(RuntimeError::GorVaultInsolvent.into())
                );
            });
        });
    }

    fn install_quote_transfer_fee(
        accounts: &[AccountInfo<'_>],
        basis_points: u16,
        maximum_fee: u64,
    ) {
        use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};
        let mint =
            crate::mint::load_mint(&accounts[9], accounts[9].key, accounts[9].owner).unwrap();
        let config = TransferFeeConfig {
            older_transfer_fee: TransferFee {
                epoch: 0.into(),
                transfer_fee_basis_points: basis_points.into(),
                maximum_fee: maximum_fee.into(),
            },
            newer_transfer_fee: TransferFee {
                epoch: 42.into(),
                transfer_fee_basis_points: 1250.into(),
                maximum_fee: 19.into(),
            },
            ..Default::default()
        };
        let data = crate::mint::tests::mint_bytes(mint.base, Some(config));
        accounts[9]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&data);
    }

    fn sell_quote_request(
        epoch: u64,
        basis_points: u16,
        maximum_fee: u64,
    ) -> FeePolicySellQuoteRequest {
        FeePolicySellQuoteRequest {
            expected_revision: 7,
            token_input: 1000,
            min_gor_out: 1,
            max_swap_fee_bps: 2000,
            transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote {
                epoch,
                basis_points,
                maximum_fee,
            },
        }
    }

    fn prepare_sell_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicySellQuoteRequest,
    ) -> Result<AuthorizedFeePolicySell, FeePolicyPricingError> {
        prepare_authorized_fee_policy_sell_with(
            pricing_accounts(accounts),
            pages,
            FeePolicySellParties {
                trader: &accounts[0],
                source: &accounts[12],
            },
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
        )
    }

    #[test]
    fn fee_policy_sell_preflight_binds_exact_source_debit_and_vault_credit_read_only() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for associated in [false, true] {
                with_buy_transfer_accounts(token_2022, fee_config, associated, |accounts, ids| {
                    let pages = &accounts[10..11];
                    let request = if fee_config {
                        sell_quote_request(41, 250, 7)
                    } else {
                        sell_quote_request(0, 0, 0)
                    };
                    let quote = sell_quote_fixture(
                        accounts,
                        pages,
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                        41,
                    )
                    .unwrap();
                    let amounts = quote.tokens();
                    assert!(amounts.gross < request.token_input);
                    crate::token_transfer::tests::set_token_amount(&accounts[12], amounts.gross)
                        .unwrap();
                    let vault = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let prepared = prepare_authorized_fee_policy_sell_with(
                        pricing_accounts(accounts),
                        pages,
                        FeePolicySellParties {
                            trader: &accounts[0],
                            source: &accounts[12],
                        },
                        ids,
                        &request,
                        || {
                            rent_reads += 1;
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            epoch_reads += 1;
                            Ok(41)
                        },
                    )
                    .unwrap();
                    assert_eq!(prepared.trader(), accounts[0].key);
                    assert_eq!(prepared.quote(), &quote);
                    assert_eq!(prepared.transfer_plan().amounts(), amounts);
                    assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                    let [source, destination] = prepared.transfer_plan().expected_accounts();
                    assert_eq!(source.address, *accounts[12].key);
                    assert_eq!(source.balances.spendable_tokens, 0);
                    assert_eq!(
                        source.balances.withheld_tokens,
                        if fee_config { 17 } else { 0 }
                    );
                    assert_eq!(destination.address, *accounts[5].key);
                    assert_eq!(
                        destination.balances.spendable_tokens,
                        vault.token_balances.spendable_tokens + amounts.net
                    );
                    assert_eq!(
                        destination.balances.withheld_tokens,
                        vault.token_balances.withheld_tokens + amounts.withheld
                    );
                    assert_eq!(
                        prepared
                            .transfer_plan()
                            .validate_post_transfer(source, destination),
                        Ok(amounts)
                    );
                    let mut incorrect = destination;
                    incorrect.balances.spendable_tokens -= 1;
                    assert_eq!(
                        prepared
                            .transfer_plan()
                            .validate_post_transfer(source, incorrect),
                        Err(RuntimeError::TransferFeeBalanceMismatch)
                    );
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                    crate::token_transfer::tests::set_token_amount(
                        &accounts[12],
                        amounts.gross - 1,
                    )
                    .unwrap();
                    assert_eq!(
                        prepare_sell_fixture(accounts, pages, ids, &request),
                        Err(RuntimeError::InsufficientTokenBalance.into())
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_preflight_rejects_invalid_signers_sources_and_role_aliases() {
        with_buy_transfer_accounts(true, true, false, |accounts, ids| {
            let request = sell_quote_request(41, 250, 7);
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let pages = &accounts[10..11];
            assert_eq!(
                prepare_authorized_fee_policy_sell(
                    &ids.engine,
                    pricing_accounts(accounts),
                    pages,
                    FeePolicySellParties {
                        trader: &accounts[0],
                        source: &accounts[12]
                    },
                    ids,
                    &request
                ),
                Err(RuntimeError::WrongProgram.into())
            );
            for index in [0, 5, 12] {
                for variant in 0..3 {
                    let mut changed = accounts.to_vec();
                    match variant {
                        0 => changed[index].is_signer = !changed[index].is_signer,
                        1 => changed[index].is_writable = false,
                        _ => changed[index].executable = true,
                    }
                    assert!(
                        prepare_sell_fixture(&changed, &changed[10..11], ids, &request).is_err()
                    );
                }
            }
            for target in [0, 1, 2, 3, 4, 5, 9, 10] {
                let mut changed = accounts.to_vec();
                changed[12].key = changed[target].key;
                assert!(prepare_sell_fixture(&changed, &changed[10..11], ids, &request).is_err());
            }
            for target in [1, 2, 3, 4, 5, 9, 10, 12] {
                let mut changed = accounts.to_vec();
                changed[0].key = changed[target].key;
                assert!(prepare_sell_fixture(&changed, &changed[10..11], ids, &request).is_err());
            }
            let before = bytes(&accounts[12]);
            for variant in 0..4 {
                update_destination(&accounts[12], |source| match variant {
                    0 => source.owner = WRONG,
                    1 => source.mint = WRONG,
                    2 => source.state = spl_token_2022::state::AccountState::Frozen,
                    _ => source.state = spl_token_2022::state::AccountState::Uninitialized,
                });
                assert!(prepare_sell_fixture(accounts, pages, ids, &request).is_err());
                accounts[12]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&before);
            }
            let mut changed = accounts.to_vec();
            changed[12].owner = &WRONG;
            assert!(prepare_sell_fixture(&changed, &changed[10..11], ids, &request).is_err());
            let held = accounts[12].try_borrow_mut_data().unwrap();
            assert_eq!(
                prepare_sell_fixture(accounts, pages, ids, &request),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(held);
            assert!(prepare_sell_fixture(accounts, pages, ids, &request).is_ok());
        });
    }

    #[test]
    fn fee_policy_sell_preflight_rechecks_access_lifecycle_and_sequence_capacity() {
        use sovereign_protocol_abi::{accounts::TradingMode, errors::CoordinatorError};
        with_buy_transfer_accounts(false, false, false, |accounts, ids| {
            let pages = &accounts[10..11];
            let request = sell_quote_request(0, 0, 0);
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            assert!(prepare_sell_fixture(accounts, pages, ids, &request).is_ok());
            let original: Vec<_> = accounts.iter().map(bytes).collect();
            for mutation in 0..6 {
                let expected = match mutation {
                    0 => {
                        update::<ProtocolState>(&accounts[1], |state| {
                            state.authorized_trader = WRONG.to_bytes()
                        });
                        CoordinatorError::UnauthorizedTrader
                    }
                    1 => {
                        update::<ProtocolState>(&accounts[1], |state| state.globally_paused = true);
                        CoordinatorError::ProtocolPaused
                    }
                    2 => {
                        update::<SovereignV2>(&accounts[2], |state| {
                            state.lifecycle = Lifecycle::Paused
                        });
                        CoordinatorError::SovereignPaused
                    }
                    3 => {
                        update::<SovereignV2>(&accounts[2], |state| {
                            state.lifecycle = Lifecycle::Closed
                        });
                        CoordinatorError::SovereignClosed
                    }
                    4 => {
                        update::<SovereignV2>(&accounts[2], |state| {
                            state.event_sequence = u64::MAX
                        });
                        CoordinatorError::EventSequenceOverflow
                    }
                    _ => {
                        update::<ProtocolState>(&accounts[1], |state| {
                            state.authorized_trader = [0; 32]
                        });
                        CoordinatorError::InvalidAuthorizedTrader
                    }
                };
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                assert_eq!(
                    prepare_sell_fixture(accounts, pages, ids, &request),
                    Err(RuntimeError::Coordinator(expected).into())
                );
                assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
                for (account, data) in accounts.iter().zip(&original) {
                    account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                }
            }
            update::<SovereignV2>(&accounts[2], |state| {
                state.trading_mode = TradingMode::Public;
                state.creator_control_renounced = true;
                state.event_sequence = u64::MAX - 1;
            });
            update::<ProtocolState>(&accounts[1], |state| {
                state.authorized_trader = WRONG.to_bytes()
            });
            let before = bytes(&accounts[2]);
            assert!(prepare_sell_fixture(accounts, pages, ids, &request).is_ok());
            assert_eq!(bytes(&accounts[2]), before);
            update::<ProtocolState>(&accounts[1], |state| state.authorized_trader = [0; 32]);
            assert_eq!(
                prepare_sell_fixture(accounts, pages, ids, &request),
                Err(RuntimeError::Coordinator(CoordinatorError::InvalidAuthorizedTrader).into())
            );
            authorize_buy_fixture(accounts);
            update::<EnginePoolV2>(&accounts[3], |state| state.pool_state = EngineState::Paused);
            assert_eq!(
                prepare_sell_fixture(accounts, pages, ids, &request),
                Err(FeePolicyPricingError::TradingUnavailable)
            );
        });
    }

    #[test]
    fn fee_policy_sell_preflight_rejects_vault_credit_and_withholding_overflow() {
        use spl_token_2022::extension::{
            transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
        };
        with_buy_transfer_accounts(true, true, false, |accounts, ids| {
            let pages = &accounts[10..11];
            let request = sell_quote_request(41, 250, 7);
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let original = bytes(&accounts[5]);
            for withheld in [false, true] {
                if withheld {
                    let mut data = accounts[5].try_borrow_mut_data().unwrap();
                    let mut state =
                        StateWithExtensionsMut::<spl_token_2022::state::Account>::unpack(&mut data)
                            .unwrap();
                    state
                        .get_extension_mut::<TransferFeeAmount>()
                        .unwrap()
                        .withheld_amount = u64::MAX.into();
                } else {
                    crate::token_transfer::tests::set_token_amount(&accounts[5], u64::MAX).unwrap();
                }
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                assert_eq!(
                    prepare_sell_fixture(accounts, pages, ids, &request),
                    Err(if withheld {
                        RuntimeError::TransferFeeCalculationFailed.into()
                    } else {
                        RuntimeError::TokenSurplusRequiresSweep.into()
                    })
                );
                assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
                accounts[5]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
            assert!(prepare_sell_fixture(accounts, pages, ids, &request).is_ok());
        });
    }

    #[test]
    fn fee_policy_sell_preflight_preserves_quote_and_sysvar_failures() {
        with_buy_transfer_accounts(true, true, false, |accounts, ids| {
            let pages = &accounts[10..11];
            let request = sell_quote_request(41, 250, 7);
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let before: Vec<_> = accounts.iter().map(bytes).collect();
            for variant in 0..6 {
                let mut invalid = request;
                match variant {
                    0 => invalid.expected_revision += 1,
                    1 => invalid = sell_quote_request(42, 250, 7),
                    2 => invalid.min_gor_out = 0,
                    3 => invalid.min_gor_out = u64::MAX,
                    4 => invalid.max_swap_fee_bps = 0,
                    _ => invalid.token_input = 0,
                }
                assert!(prepare_sell_fixture(accounts, pages, ids, &invalid).is_err());
                assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
            }
            let failure = RuntimeError::Program(ProgramError::UnsupportedSysvar);
            for fail_rent in [true, false] {
                assert_eq!(
                    prepare_authorized_fee_policy_sell_with(
                        pricing_accounts(accounts),
                        pages,
                        FeePolicySellParties {
                            trader: &accounts[0],
                            source: &accounts[12]
                        },
                        ids,
                        &request,
                        || if fail_rent {
                            Err(failure.clone())
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(failure.clone())
                        }
                    ),
                    Err(failure.clone().into())
                );
                assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
            }
        });
    }

    fn sell_transfer_accounts<'borrow, 'info>(
        accounts: &'borrow [AccountInfo<'info>],
    ) -> FeePolicySellTransferAccounts<'borrow, 'info> {
        FeePolicySellTransferAccounts {
            pricing: pricing_accounts(accounts),
            parties: FeePolicySellParties {
                trader: &accounts[0],
                source: &accounts[12],
            },
            token_program: &accounts[13],
        }
    }

    fn transfer_sell_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicySellQuoteRequest,
        invoke: impl FnOnce(
            &solana_instruction::Instruction,
            &[AccountInfo<'_>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<VerifiedFeePolicySellTransfer, FeePolicyPricingError> {
        transfer_fee_policy_sell_tokens_with(
            sell_transfer_accounts(accounts),
            &accounts[10..11],
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            invoke,
        )
    }

    #[test]
    fn fee_policy_sell_transfer_uses_one_exact_checked_trader_transfer() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for associated in [false, true] {
                with_buy_transfer_accounts(token_2022, fee_config, associated, |accounts, ids| {
                    if zero_fee {
                        install_quote_transfer_fee(accounts, 0, 0);
                    }
                    let request = if fee_config {
                        sell_quote_request(
                            41,
                            if zero_fee { 0 } else { 250 },
                            if zero_fee { 0 } else { 7 },
                        )
                    } else {
                        sell_quote_request(0, 0, 0)
                    };
                    let quote = sell_quote_fixture(
                        accounts,
                        &accounts[10..11],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                        41,
                    )
                    .unwrap();
                    let amounts = quote.tokens();
                    assert!(amounts.gross < request.token_input);
                    update_destination(&accounts[12], |base| {
                        base.amount = amounts.gross;
                        base.delegate = Some(WRONG).into();
                        base.delegated_amount = 9;
                        base.close_authority = Some(WRONG).into();
                    });
                    let expected =
                        prepare_sell_fixture(accounts, &accounts[10..11], ids, &request).unwrap();
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let mut calls = 0;
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let verified = transfer_fee_policy_sell_tokens_with(
                        sell_transfer_accounts(accounts),
                        &accounts[10..11],
                        ids,
                        &request,
                        || {
                            rent_reads += 1;
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            epoch_reads += 1;
                            Ok(41)
                        },
                        |instruction, forwarded, seeds| {
                            calls += 1;
                            assert!(seeds.is_empty());
                            assert_eq!(instruction.program_id, *accounts[13].key);
                            assert_eq!(
                                instruction.accounts,
                                alloc::vec![
                                    solana_instruction::AccountMeta::new(*accounts[12].key, false),
                                    solana_instruction::AccountMeta::new_readonly(
                                        *accounts[9].key,
                                        false
                                    ),
                                    solana_instruction::AccountMeta::new(*accounts[5].key, false),
                                    solana_instruction::AccountMeta::new_readonly(
                                        *accounts[0].key,
                                        true
                                    ),
                                ]
                            );
                            assert_eq!(
                                forwarded
                                    .iter()
                                    .map(|account| *account.key)
                                    .collect::<Vec<_>>(),
                                [12, 9, 5, 0, 13].map(|index| *accounts[index].key)
                            );
                            assert!(forwarded[3].is_signer);
                            let mut data = if fee_config {
                                alloc::vec![26, 1]
                            } else {
                                alloc::vec![12]
                            };
                            data.extend_from_slice(&amounts.gross.to_le_bytes());
                            let mint = crate::mint::load_mint(
                                &accounts[9],
                                accounts[9].key,
                                accounts[13].key,
                            )
                            .unwrap();
                            data.push(mint.base.decimals);
                            if fee_config {
                                data.extend_from_slice(&amounts.withheld.to_le_bytes());
                            }
                            assert_eq!(instruction.data, data);
                            simulate_buy_token_transfer(forwarded, amounts)
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        (calls, rent_reads, epoch_reads),
                        (1, 1, usize::from(fee_config))
                    );
                    assert_eq!(verified.trader(), accounts[0].key);
                    assert_eq!(verified.quote(), &quote);
                    for (index, account) in accounts.iter().enumerate() {
                        assert_eq!(account.lamports(), before[index].1);
                        if index != 5 && index != 12 {
                            assert_eq!(bytes(account), before[index].0);
                        }
                    }
                    let source = crate::token_vault::load_wallet_token_snapshot(
                        &accounts[12],
                        &accounts[9],
                        &crate::token_vault::ExpectedWalletTokenAccount {
                            address: *accounts[12].key,
                            mint: *accounts[9].key,
                            authority: *accounts[0].key,
                            token_program: *accounts[13].key,
                            kind: crate::token_vault::WalletTokenAccountKind::Trader,
                        },
                    )
                    .unwrap();
                    let vault = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    assert_eq!(
                        expected.transfer_plan().expected_accounts(),
                        [
                            source,
                            crate::transfer_fee::TokenAccountSnapshot {
                                address: *accounts[5].key,
                                balances: vault.token_balances,
                            }
                        ]
                    );
                    assert_eq!(source.balances.spendable_tokens, 0);
                    assert_eq!(
                        source.balances.withheld_tokens,
                        if fee_config { 17 } else { 0 }
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_transfer_preserves_self_delegate_debit_rules() {
        use solana_program_pack::Pack;
        use spl_token_2022::{
            extension::PodStateWithExtensionsMut,
            pod::{PodAccount, PodCOption},
        };
        for token_2022 in [false, true] {
            for remaining in [0, 9] {
                with_buy_transfer_accounts(token_2022, token_2022, false, |accounts, ids| {
                    let request = if token_2022 {
                        sell_quote_request(41, 250, 7)
                    } else {
                        sell_quote_request(0, 0, 0)
                    };
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                        .unwrap()
                        .quote()
                        .tokens();
                    update_destination(&accounts[12], |base| {
                        base.delegate = Some(base.owner).into();
                        base.delegated_amount = amounts.gross - 1;
                    });
                    let before = bytes(&accounts[12]);
                    assert_eq!(
                        transfer_sell_fixture(accounts, ids, &request, |_, _, _| panic!(
                            "Insufficient self-delegation must not invoke"
                        )),
                        Err(RuntimeError::InsufficientTokenBalance.into())
                    );
                    assert_eq!(bytes(&accounts[12]), before);
                    update_destination(&accounts[12], |base| {
                        base.delegated_amount = amounts.gross + remaining
                    });
                    let verified =
                        transfer_sell_fixture(accounts, ids, &request, |_, forwarded, seeds| {
                            assert!(seeds.is_empty());
                            simulate_buy_token_transfer(forwarded, amounts)?;
                            if token_2022 {
                                let mut data = forwarded[0].try_borrow_mut_data()?;
                                let state =
                                    PodStateWithExtensionsMut::<PodAccount>::unpack(&mut data)?;
                                state.base.delegated_amount = remaining.into();
                                if remaining == 0 {
                                    state.base.delegate = PodCOption::none();
                                }
                            } else {
                                update_destination(&forwarded[0], |base| {
                                    base.delegated_amount -= amounts.gross;
                                    if base.delegated_amount == 0 {
                                        base.delegate = None.into();
                                    }
                                });
                            }
                            Ok(())
                        })
                        .unwrap();
                    assert_eq!(verified.quote().tokens(), amounts);
                    let base = spl_token_2022::state::Account::unpack_from_slice(
                        &bytes(&accounts[12])[..165],
                    )
                    .unwrap();
                    assert_eq!(base.delegated_amount, remaining);
                    assert_eq!(
                        base.delegate,
                        if remaining == 0 {
                            None.into()
                        } else {
                            Some(*accounts[0].key).into()
                        }
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_transfer_rejects_false_success_and_inexact_token_changes() {
        use spl_token_2022::extension::{
            transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
        };
        for mutation in 0..11 {
            with_buy_transfer_accounts(true, true, false, |accounts, ids| {
                let request = sell_quote_request(41, 250, 7);
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                    .unwrap()
                    .quote()
                    .tokens();
                let result = transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                    if mutation == 0 {
                        return Ok(());
                    }
                    let mut incorrect = amounts;
                    match mutation {
                        1 => incorrect.gross -= 1,
                        2 => incorrect.net = amounts.gross,
                        3 => incorrect.withheld = 0,
                        4 => incorrect.net -= 1,
                        _ => (),
                    }
                    simulate_buy_token_transfer(forwarded, incorrect)?;
                    match mutation {
                        5 => update_destination(&forwarded[0], |base| base.owner = WRONG),
                        6 => update_destination(&forwarded[0], |base| {
                            base.close_authority = Some(WRONG).into()
                        }),
                        7 => update_destination(&forwarded[0], |base| {
                            base.delegate = Some(WRONG).into()
                        }),
                        8 => update_destination(&forwarded[2], |base| base.mint = WRONG),
                        9 => update_destination(&forwarded[0], |base| base.delegated_amount += 1),
                        10 => {
                            let mut data = forwarded[0].try_borrow_mut_data()?;
                            let mut state =
                                StateWithExtensionsMut::<spl_token_2022::state::Account>::unpack(
                                    &mut data,
                                )?;
                            state
                                .get_extension_mut::<TransferFeeAmount>()?
                                .withheld_amount = 18.into();
                        }
                        _ => (),
                    }
                    Ok(())
                });
                assert_eq!(result, Err(RuntimeError::AccountRelationship.into()));
            });
        }
    }

    #[test]
    fn fee_policy_sell_transfer_rejects_protected_bytes_lamports_and_owners_after_cpi() {
        for index in [0, 1, 2, 3, 4, 5, 9, 10, 12, 13] {
            for mutation in 0..3 {
                with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                    let request = sell_quote_request(0, 0, 0);
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                        .unwrap()
                        .quote()
                        .tokens();
                    let result =
                        transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                            simulate_buy_token_transfer(forwarded, amounts)?;
                            match mutation {
                                0 => **accounts[index].try_borrow_mut_lamports()? += 1,
                                1 => {
                                    let owner = if accounts[index].owner == &ids.engine {
                                        ids.coordinator
                                    } else {
                                        ids.engine
                                    };
                                    accounts[index].assign(&owner);
                                }
                                _ => {
                                    let mut data = accounts[index].try_borrow_mut_data()?;
                                    if let Some(first) = data.first_mut() {
                                        *first ^= 1;
                                    } else {
                                        **accounts[index].try_borrow_mut_lamports()? += 1;
                                    }
                                }
                            }
                            Ok(())
                        });
                    assert_eq!(result, Err(RuntimeError::AccountRelationship.into()));
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_transfer_rejects_invalid_authority_program_and_stale_preflight_before_cpi() {
        use sovereign_protocol_abi::errors::CoordinatorError;
        for mutation in 0..19 {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut infos = accounts.to_vec();
                let mut request = sell_quote_request(0, 0, 0);
                let expected = match mutation {
                    0 => {
                        infos[2].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    1 => {
                        infos[0].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    2 => {
                        infos[13].executable = false;
                        RuntimeError::WrongProgram.into()
                    }
                    3 => {
                        infos[13].key = &WRONG;
                        RuntimeError::WrongProgram.into()
                    }
                    4 => {
                        infos[13].is_writable = true;
                        RuntimeError::WrongProgram.into()
                    }
                    5 => {
                        infos[13].is_signer = true;
                        RuntimeError::WrongProgram.into()
                    }
                    6 => {
                        infos[12].is_writable = false;
                        RuntimeError::TokenAccountPolicy.into()
                    }
                    7 => {
                        infos[5].is_writable = false;
                        RuntimeError::TokenAccountPolicy.into()
                    }
                    8 => {
                        infos[12].is_signer = true;
                        RuntimeError::TokenAccountPolicy.into()
                    }
                    9 => {
                        request.expected_revision -= 1;
                        FeePolicyPricingError::RevisionMismatch
                    }
                    10 => {
                        request.transfer_fee.epoch = 41;
                        RuntimeError::TransferFeeQuoteStale.into()
                    }
                    11 => {
                        update::<ProtocolState>(&infos[1], |state| {
                            state.authorized_trader = WRONG.to_bytes()
                        });
                        RuntimeError::Coordinator(CoordinatorError::UnauthorizedTrader).into()
                    }
                    12 => {
                        request.min_gor_out = u64::MAX;
                        RuntimeError::SellSlippageExceeded.into()
                    }
                    13 => {
                        update_destination(&infos[12], |base| base.owner = WRONG);
                        RuntimeError::AccountRelationship.into()
                    }
                    14 => {
                        crate::token_transfer::tests::set_token_amount(&infos[12], 199).unwrap();
                        RuntimeError::InsufficientTokenBalance.into()
                    }
                    15 => {
                        update::<ProtocolState>(&infos[1], |state| state.globally_paused = true);
                        RuntimeError::Coordinator(CoordinatorError::ProtocolPaused).into()
                    }
                    16 => {
                        update::<SovereignV2>(&infos[2], |state| state.event_sequence = u64::MAX);
                        RuntimeError::Coordinator(CoordinatorError::EventSequenceOverflow).into()
                    }
                    17 => {
                        infos[0].key = infos[13].key;
                        RuntimeError::AccountRelationship.into()
                    }
                    _ => {
                        request.min_gor_out = 0;
                        RuntimeError::Program(ProgramError::InvalidArgument).into()
                    }
                };
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    transfer_sell_fixture(&infos, ids, &request, |_, _, _| panic!(
                        "Invalid preflight must not invoke"
                    )),
                    Err(expected)
                );
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    transfer_fee_policy_sell_tokens(
                        &ids.coordinator,
                        sell_transfer_accounts(&infos),
                        &infos[10..11],
                        ids,
                        &request
                    ),
                    Err(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_transfer_propagates_cpi_and_post_cpi_borrow_errors_without_mock_rollback() {
        for borrow_failure in [false, true] {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                let request = sell_quote_request(0, 0, 0);
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                    .unwrap()
                    .quote()
                    .tokens();
                let before = bytes(&accounts[12]);
                let mut held = None;
                let result = transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, amounts)?;
                    if borrow_failure {
                        held = Some(accounts[1].try_borrow_mut_data()?);
                        Ok(())
                    } else {
                        Err(ProgramError::Custom(713))
                    }
                });
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(if borrow_failure {
                        ProgramError::AccountBorrowFailed
                    } else {
                        ProgramError::Custom(713)
                    })
                    .into())
                );
                drop(held);
                assert_ne!(bytes(&accounts[12]), before);
            });
        }
    }

    #[test]
    fn fee_policy_sell_transfer_propagates_sysvar_and_pre_cpi_borrow_failures() {
        with_buy_transfer_accounts(true, true, false, |accounts, ids| {
            let request = sell_quote_request(41, 250, 7);
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for fail_rent in [false, true] {
                assert_eq!(
                    transfer_fee_policy_sell_tokens_with(
                        sell_transfer_accounts(accounts),
                        &accounts[10..11],
                        ids,
                        &request,
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        },
                        |_, _, _| panic!("Sysvar failure must not invoke")
                    ),
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
            }
            for index in [0, 1, 2, 3, 4, 5, 9, 10, 12] {
                let held = accounts[index].try_borrow_mut_data().unwrap();
                assert_eq!(
                    transfer_sell_fixture(accounts, ids, &request, |_, _, _| panic!(
                        "Borrow failure must not invoke"
                    )),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
            }
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_sell_payout_moves_only_net_gor_and_preserves_rent_fees_and_donations() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for gross_limit in [120, 1000] {
                with_buy_transfer_accounts(token_2022, fee_config, false, |accounts, ids| {
                    let mut request = if fee_config {
                        sell_quote_request(41, 250, 7)
                    } else {
                        sell_quote_request(0, 0, 0)
                    };
                    request.token_input = gross_limit;
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    let original_pool = load_engine_pool_v2(
                        &accounts[3],
                        &ids.engine,
                        &ids.coordinator,
                        accounts[2].key,
                    )
                    .unwrap();
                    update::<EnginePoolV2>(&accounts[3], |pool| {
                        pool.unclaimed_creator_fees = 29;
                        pool.cumulative_creator_fees_accrued = 40;
                        pool.cumulative_creator_fees_claimed = 11;
                    });
                    update::<GorVault>(&accounts[4], |vault| vault.accounted_creator_fees = 29);
                    **accounts[4].try_borrow_mut_lamports().unwrap() =
                        solana_sysvar::rent::Rent::default().minimum_balance(GorVault::LEN)
                            + original_pool.principal_gor_reserve
                            + 29
                            + 114;
                    let vaults = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    let pool = &vaults.accounts.pool;
                    let quote =
                        prepare_sell_fixture(accounts, &accounts[10..11], ids, &request).unwrap();
                    let amounts = quote.quote().tokens();
                    let gor = &quote.quote().plan().amounts;
                    let gor_before = accounts[4].lamports();
                    let trader_before = accounts[0].lamports();
                    let before_data: Vec<_> = accounts.iter().map(bytes).collect();
                    let mut calls = 0;
                    let transfer =
                        transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                            calls += 1;
                            simulate_buy_token_transfer(forwarded, amounts)
                        })
                        .unwrap();
                    assert_eq!(accounts[4].lamports(), gor_before);
                    assert_eq!(accounts[0].lamports(), trader_before);
                    let after_tokens: Vec<_> = accounts.iter().map(bytes).collect();
                    let movements = transfer
                        .pay_gor(
                            &ids.engine,
                            &sell_transfer_accounts(accounts),
                            &accounts[10..11],
                        )
                        .unwrap();
                    assert_eq!(calls, 1);
                    assert_eq!(movements.token_transfer().trader(), accounts[0].key);
                    assert_eq!(movements.token_transfer().quote(), quote.quote());
                    assert_eq!(movements.net_gor_paid(), gor.net_gor_output);
                    assert_eq!(
                        movements.gor_vault_lamports_after(),
                        gor_before - gor.net_gor_output
                    );
                    assert_eq!(
                        movements.trader_lamports_after(),
                        trader_before + gor.net_gor_output
                    );
                    assert_eq!(accounts[4].lamports(), movements.gor_vault_lamports_after());
                    assert_eq!(accounts[0].lamports(), movements.trader_lamports_after());
                    assert_eq!(
                        u128::from(gor_before) + u128::from(trader_before),
                        u128::from(accounts[4].lamports()) + u128::from(accounts[0].lamports())
                    );
                    let expected_vault = solana_sysvar::rent::Rent::default()
                        .minimum_balance(GorVault::LEN)
                        + pool.principal_gor_reserve
                        - quote.quote().plan().gross_gor_payout
                        + pool.unclaimed_creator_fees
                        + gor.engine_fee
                        + vaults.gor_surplus;
                    assert_eq!(accounts[4].lamports(), expected_vault);
                    assert_eq!(after_tokens, accounts.iter().map(bytes).collect::<Vec<_>>());
                    for (index, account) in accounts.iter().enumerate() {
                        if index != 5 && index != 12 {
                            assert_eq!(bytes(account), before_data[index]);
                        }
                        assert!(account.try_borrow_mut_data().is_ok());
                        assert!(account.try_borrow_mut_lamports().is_ok());
                    }
                    movements
                        .transfer
                        .verify_accounts(&sell_transfer_accounts(accounts), &accounts[10..11])
                        .unwrap();
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_payout_rejects_either_balance_borrow_without_partial_gor_writes() {
        for index in [4, 0] {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                let request = sell_quote_request(0, 0, 0);
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                    .unwrap()
                    .quote()
                    .tokens();
                let source_before = bytes(&accounts[12]);
                let transfer = transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, amounts)
                })
                .unwrap();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let held = accounts[index].try_borrow_lamports().unwrap();
                assert_eq!(
                    transfer.pay_gor(
                        &ids.engine,
                        &sell_transfer_accounts(accounts),
                        &accounts[10..11]
                    ),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_ne!(bytes(&accounts[12]), source_before);
                assert!(accounts[4].try_borrow_mut_lamports().is_ok());
                assert!(accounts[0].try_borrow_mut_lamports().is_ok());
            });
        }
    }

    #[test]
    fn fee_policy_sell_payout_rejects_capacity_and_vault_privileges_before_token_cpi() {
        for mutation in 0..5 {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut infos = accounts.to_vec();
                let request = sell_quote_request(0, 0, 0);
                match mutation {
                    0 => infos[4].is_writable = false,
                    1 => infos[4].is_signer = true,
                    2 => **infos[0].try_borrow_mut_lamports().unwrap() = u64::MAX,
                    3 => update::<EnginePoolV2>(&infos[3], |pool| {
                        pool.cumulative_creator_fees_accrued = u64::MAX;
                        pool.cumulative_creator_fees_claimed =
                            u64::MAX - pool.unclaimed_creator_fees;
                    }),
                    _ => {
                        **infos[4].try_borrow_mut_lamports().unwrap() =
                            solana_sysvar::rent::Rent::default().minimum_balance(GorVault::LEN)
                    }
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let result = transfer_sell_fixture(&infos, ids, &request, |_, _, _| {
                    panic!("Invalid GOR payout must reject before token movement")
                });
                if mutation <= 1 {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::InvalidAccountData).into())
                    );
                } else if mutation <= 3 {
                    assert_eq!(
                        result,
                        Err(RuntimeError::Program(ProgramError::ArithmeticOverflow).into())
                    );
                } else {
                    assert!(result.is_err());
                }
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_payout_rejects_changed_protected_accounts_without_gor_writes() {
        for index in [0, 1, 2, 3, 4, 5, 9, 10, 12, 13] {
            for mutation in 0..7 {
                with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                    let request = sell_quote_request(0, 0, 0);
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    let mut infos = accounts.to_vec();
                    let amounts = prepare_sell_fixture(&infos, &infos[10..11], ids, &request)
                        .unwrap()
                        .quote()
                        .tokens();
                    let transfer =
                        transfer_sell_fixture(&infos, ids, &request, |_, forwarded, _| {
                            simulate_buy_token_transfer(forwarded, amounts)
                        })
                        .unwrap();
                    match mutation {
                        0 => **infos[index].try_borrow_mut_lamports().unwrap() += 1,
                        1 => {
                            let owner = if infos[index].owner == &ids.engine {
                                ids.coordinator
                            } else {
                                ids.engine
                            };
                            infos[index].assign(&owner);
                        }
                        2 => {
                            let mut data = infos[index].try_borrow_mut_data().unwrap();
                            if let Some(first) = data.first_mut() {
                                *first ^= 1;
                            } else {
                                **infos[index].try_borrow_mut_lamports().unwrap() += 1;
                            }
                        }
                        3 => infos[index].key = infos[if index == 0 { 1 } else { 0 }].key,
                        4 => infos[index].is_signer = !infos[index].is_signer,
                        5 => infos[index].is_writable = !infos[index].is_writable,
                        _ => infos[index].executable = !infos[index].executable,
                    }
                    let before: Vec<_> = infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    assert_eq!(
                        transfer.pay_gor(
                            &ids.engine,
                            &sell_transfer_accounts(&infos),
                            &infos[10..11]
                        ),
                        Err(RuntimeError::AccountRelationship.into())
                    );
                    assert_eq!(
                        before,
                        infos
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_payout_binds_engine_pages_and_propagates_snapshot_borrow_failures() {
        for mutation in 0..5 {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                let request = sell_quote_request(0, 0, 0);
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let amounts = prepare_sell_fixture(accounts, &accounts[10..11], ids, &request)
                    .unwrap()
                    .quote()
                    .tokens();
                let transfer = transfer_sell_fixture(accounts, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, amounts)
                })
                .unwrap();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let held = if mutation >= 3 {
                    Some(
                        accounts[if mutation == 3 { 3 } else { 12 }]
                            .try_borrow_mut_data()
                            .unwrap(),
                    )
                } else {
                    None
                };
                let expected = match mutation {
                    0 => RuntimeError::WrongProgram,
                    1 => RuntimeError::Metas(MetaError::AccountCount),
                    2 => RuntimeError::AccountRelationship,
                    _ => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                };
                let pages = match mutation {
                    1 => &accounts[10..10],
                    2 => &accounts[11..12],
                    _ => &accounts[10..11],
                };
                assert_eq!(
                    transfer.pay_gor(
                        if mutation == 0 {
                            &ids.coordinator
                        } else {
                            &ids.engine
                        },
                        &sell_transfer_accounts(accounts),
                        pages
                    ),
                    Err(expected.into())
                );
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_payout_allows_exact_balance_and_fee_accrual_limits() {
        for token_2022 in [false, true] {
            with_buy_transfer_accounts(token_2022, token_2022, true, |accounts, ids| {
                let request = if token_2022 {
                    sell_quote_request(41, 250, 7)
                } else {
                    sell_quote_request(0, 0, 0)
                };
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut infos = accounts.to_vec();
                infos[0].owner = &WRONG;
                let prepared = prepare_sell_fixture(&infos, &infos[10..11], ids, &request).unwrap();
                let quote = prepared.quote();
                **infos[0].try_borrow_mut_lamports().unwrap() =
                    u64::MAX - quote.plan().amounts.net_gor_output;
                update::<EnginePoolV2>(&infos[3], |pool| {
                    pool.cumulative_creator_fees_accrued =
                        u64::MAX - quote.plan().amounts.engine_fee;
                    pool.cumulative_creator_fees_claimed =
                        pool.cumulative_creator_fees_accrued - pool.unclaimed_creator_fees;
                });
                let pool_before = bytes(&infos[3]);
                let transfer = transfer_sell_fixture(&infos, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, quote.tokens())
                })
                .unwrap();
                let movements = transfer
                    .pay_gor(&ids.engine, &sell_transfer_accounts(&infos), &infos[10..11])
                    .unwrap();
                assert_eq!(movements.trader_lamports_after(), u64::MAX);
                assert_eq!(infos[0].lamports(), u64::MAX);
                assert_eq!(infos[0].owner, &WRONG);
                assert_eq!(bytes(&infos[3]), pool_before);
            });
        }
    }

    fn with_sell_settlement_pages(
        token_2022: bool,
        fee_config: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        with_buy_transfer_accounts(token_2022, fee_config, false, |accounts, ids| {
            with_pricing_pages(accounts, &ids.engine, 128, &[1, 0], |pages, _| {
                let mut records = accounts[..10]
                    .iter()
                    .map(ExpectedPolicyAccount::capture)
                    .chain(pages.iter().map(ExpectedPolicyAccount::capture))
                    .chain(accounts[12..14].iter().map(ExpectedPolicyAccount::capture))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                for record in &mut records {
                    record.state.data.get_or_insert_with(Vec::new);
                }
                let infos: Vec<_> = records
                    .iter_mut()
                    .map(|record| {
                        AccountInfo::new(
                            &record.address,
                            record.signer,
                            record.writable,
                            &mut record.state.lamports,
                            record.state.data.as_mut().unwrap(),
                            &record.state.owner,
                            record.state.executable,
                            0,
                        )
                    })
                    .collect();
                let pool =
                    load_engine_pool_v2(&infos[3], &ids.engine, &ids.coordinator, infos[2].key)
                        .unwrap();
                let additional_principal = sovereign_engine_math::exact_bin_cost(
                    pool.initial_spendable_inventory,
                    pool.virtual_gor_offset,
                    pool.outstanding_settled_tokens,
                    50,
                )
                .unwrap();
                update::<sovereign_protocol_abi::accounts::BinArray>(&infos[11], |page| {
                    page.bins[127].tokens_remaining -= 50;
                    page.bins[127].gor_locked = additional_principal;
                });
                update::<EnginePoolV2>(&infos[3], |pool| {
                    pool.outstanding_settled_tokens += 50;
                    pool.spendable_token_reserve -= 50;
                    pool.principal_gor_reserve += additional_principal;
                });
                update::<GorVault>(&infos[4], |vault| {
                    vault.accounted_principal_gor += additional_principal
                });
                **infos[4].try_borrow_mut_lamports().unwrap() += additional_principal;
                update_destination(&infos[5], |base| base.amount -= 50);
                test(&infos, ids);
            });
        });
    }

    fn settle_sell_fixture<'info>(
        accounts: &[AccountInfo<'info>],
        pages: &[AccountInfo<'info>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicySellQuoteRequest,
        invoke: impl FnOnce(
            &solana_instruction::Instruction,
            &[AccountInfo<'_>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
        settle_fee_policy_sell_with(
            sell_transfer_accounts(accounts),
            pages,
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            invoke,
        )
    }

    #[test]
    fn fee_policy_sell_settlement_commits_exact_accounting_and_preserves_policy_and_surpluses() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for gross_limit in [120, 1000] {
                with_buy_transfer_accounts(token_2022, fee_config, false, |accounts, ids| {
                    if zero_fee {
                        install_quote_transfer_fee(accounts, 0, 0);
                    }
                    let mut request = if fee_config {
                        sell_quote_request(
                            41,
                            if zero_fee { 0 } else { 250 },
                            if zero_fee { 0 } else { 7 },
                        )
                    } else {
                        sell_quote_request(0, 0, 0)
                    };
                    request.token_input = gross_limit;
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    update::<EnginePoolV2>(&accounts[3], |pool| {
                        pool.unclaimed_creator_fees = 29;
                        pool.cumulative_creator_fees_accrued = 40;
                        pool.cumulative_creator_fees_claimed = 11;
                    });
                    update::<GorVault>(&accounts[4], |vault| vault.accounted_creator_fees = 29);
                    **accounts[4].try_borrow_mut_lamports().unwrap() += 29 + 101;
                    let pages = &accounts[10..11];
                    let vaults = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    let quoted = prepare_sell_fixture(accounts, pages, ids, &request).unwrap();
                    let quote = quoted.quote();
                    let plan = quote.plan();
                    let mut expected_pool = vaults.accounts.pool.clone();
                    expected_pool.spendable_token_reserve += plan.net_tokens;
                    expected_pool.outstanding_settled_tokens -= plan.net_tokens;
                    expected_pool.principal_gor_reserve -= plan.gross_gor_payout;
                    expected_pool.unclaimed_creator_fees += plan.amounts.engine_fee;
                    expected_pool.cumulative_creator_fees_accrued += plan.amounts.engine_fee;
                    expected_pool.cumulative_net_sell_token_credits += plan.net_tokens;
                    expected_pool.active_bin = u32::from(plan.next_active_bin.unwrap());
                    let mut expected_page: sovereign_protocol_abi::accounts::BinArray =
                        decode_runtime_account(&accounts[10], accounts[10].key, &ids.engine)
                            .unwrap();
                    for change in &plan.changes {
                        expected_page.bins[usize::from(change.before.index % 128)]
                            .tokens_remaining = change.after.tokens_remaining;
                        expected_page.bins[usize::from(change.before.index % 128)].gor_locked =
                            change.after.gor_locked;
                    }
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let mut calls = 0;
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let settled = settle_fee_policy_sell_with(
                        sell_transfer_accounts(accounts),
                        pages,
                        ids,
                        &request,
                        || {
                            rent_reads += 1;
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            epoch_reads += 1;
                            Ok(41)
                        },
                        |_, forwarded, seeds| {
                            calls += 1;
                            assert!(seeds.is_empty());
                            simulate_buy_token_transfer(forwarded, quote.tokens())
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        (calls, rent_reads, epoch_reads),
                        (1, 1, usize::from(fee_config))
                    );
                    assert_eq!(settled.movements().token_transfer().quote(), quote);
                    assert_eq!(
                        settled.pre_fee_price(),
                        sovereign_engine_math::price(
                            u128::from(plan.gross_gor_payout),
                            plan.net_tokens,
                            expected_pool.token_decimals
                        )
                        .unwrap()
                    );
                    assert_eq!(
                        settled.effective_price(),
                        sovereign_engine_math::price(
                            u128::from(plan.amounts.net_gor_output),
                            quote.tokens().gross,
                            expected_pool.token_decimals
                        )
                        .unwrap()
                    );
                    let after = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    assert_eq!(after.accounts.pool, expected_pool);
                    assert_eq!(after.accounts.sovereign, vaults.accounts.sovereign);
                    assert_eq!(after.gor_surplus, vaults.gor_surplus);
                    assert_eq!(after.token_surplus, vaults.token_surplus);
                    assert_eq!(
                        after.token_balances.withheld_tokens,
                        vaults.token_balances.withheld_tokens + quote.tokens().withheld
                    );
                    assert_eq!(
                        after.gor_vault.accounted_principal_gor,
                        expected_pool.principal_gor_reserve
                    );
                    assert_eq!(
                        after.gor_vault.accounted_creator_fees,
                        expected_pool.unclaimed_creator_fees
                    );
                    assert_eq!(
                        bytes(&accounts[10]),
                        sovereign_protocol_abi::encode_account(&expected_page).unwrap()
                    );
                    for (index, account) in accounts.iter().enumerate() {
                        if ![3, 4, 5, 10, 12].contains(&index) {
                            assert_eq!(bytes(account), before[index].0);
                        }
                        if ![0, 4].contains(&index) {
                            assert_eq!(account.lamports(), before[index].1);
                        }
                    }
                    assert_eq!(
                        accounts[0].lamports(),
                        before[0].1 + plan.amounts.net_gor_output
                    );
                    assert_eq!(
                        accounts[4].lamports(),
                        before[4].1 - plan.amounts.net_gor_output
                    );
                    settled
                        .movements
                        .transfer
                        .verify_accounts(&sell_transfer_accounts(accounts), pages)
                        .unwrap();
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_settlement_handles_descending_pages_and_resolved_prefixes() {
        for prefix in [true, false] {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut request = sell_quote_request(41, 250, 7);
                if prefix {
                    request.token_input = 120;
                }
                let pages = if prefix {
                    &accounts[10..11]
                } else {
                    &accounts[10..12]
                };
                let quoted = prepare_sell_fixture(accounts, pages, ids, &request).unwrap();
                let before_lower = bytes(&accounts[11]);
                let settled =
                    settle_sell_fixture(accounts, pages, ids, &request, |_, forwarded, _| {
                        simulate_buy_token_transfer(forwarded, quoted.quote().tokens())
                    })
                    .unwrap();
                let pool = load_engine_pool_v2(
                    &accounts[3],
                    &ids.engine,
                    &ids.coordinator,
                    accounts[2].key,
                )
                .unwrap();
                assert_eq!(pool.active_bin, if prefix { 128 } else { 0 });
                if prefix {
                    assert_eq!(bytes(&accounts[11]), before_lower);
                } else {
                    assert_ne!(bytes(&accounts[11]), before_lower);
                }
                assert_eq!(
                    quoted.quote().plan().changes.len(),
                    if prefix { 1 } else { 2 }
                );
                assert_eq!(settled.movements().token_transfer().quote(), quoted.quote());
                let loaded = crate::bin_pages::load_sell_bins_v2(
                    &accounts[3],
                    if prefix {
                        &accounts[10..11]
                    } else {
                        &accounts[11..12]
                    },
                    &ids.engine,
                    &ids.coordinator,
                    accounts[2].key,
                );
                assert!(loaded.is_ok());
            });
        }
    }

    #[test]
    fn fee_policy_sell_settlement_preparation_is_read_only_and_stages_all_pages() {
        with_sell_settlement_pages(true, true, |accounts, ids| {
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let request = sell_quote_request(41, 250, 7);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            let prepared = prepare_fee_policy_sell_execution_with(
                sell_transfer_accounts(accounts),
                &accounts[10..12],
                ids,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(41),
            )
            .unwrap();
            assert_eq!(prepared.expected.len(), 11);
            assert_eq!(
                prepared
                    .writes
                    .iter()
                    .map(|(index, _)| *index)
                    .collect::<Vec<_>>(),
                [2, 3, 9, 10]
            );
            assert_eq!(prepared.sell.quote().policy_revision(), 7);
            assert_ne!(prepared.writes[0].1, before[3].0);
            assert_ne!(prepared.writes[1].1, before[4].0);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_sell_prepared_transfer_rejects_dependency_drift_before_and_after_cpi() {
        for during_cpi in [false, true] {
            for changed_role in 0..11 {
                with_sell_settlement_pages(true, true, |accounts, ids| {
                    crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                    let transfer_accounts = sell_transfer_accounts(accounts);
                    let pages = &accounts[10..12];
                    let request = sell_quote_request(41, 250, 7);
                    let mut prepared = prepare_fee_policy_sell_execution_with(
                        transfer_accounts,
                        pages,
                        ids,
                        &request,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        || Ok(41),
                    )
                    .unwrap();
                    let amounts = prepared.sell.quote().tokens();
                    let roles = transfer_accounts.roles();
                    let all: Vec<_> = roles.iter().copied().chain(pages.iter()).collect();
                    let before: Vec<_> = all.iter().map(|account| account.lamports()).collect();
                    let pool_before = bytes(all[2]);
                    let pages_before: Vec<_> = pages.iter().map(bytes).collect();
                    if !during_cpi {
                        **all[changed_role].try_borrow_mut_lamports().unwrap() += 1;
                    }
                    let mut calls = 0;
                    let result = transfer_prepared_fee_policy_sell_with(
                        transfer_accounts,
                        &all,
                        &request,
                        &mut prepared,
                        |_, forwarded, _| {
                            calls += 1;
                            simulate_buy_token_transfer(forwarded, amounts)?;
                            **all[changed_role].try_borrow_mut_lamports()? += 1;
                            Ok(())
                        },
                    );
                    assert!(
                        result.is_err(),
                        "role {changed_role}, during CPI {during_cpi}"
                    );
                    assert_eq!(calls, usize::from(during_cpi));
                    for (index, account) in all.iter().enumerate() {
                        assert_eq!(
                            account.lamports(),
                            before[index] + u64::from(index == changed_role)
                        );
                    }
                    assert_eq!(bytes(all[2]), pool_before);
                    assert_eq!(pages.iter().map(bytes).collect::<Vec<_>>(), pages_before);
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_settlement_rejects_invalid_preflight_before_any_movement() {
        for mutation in 0..13 {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut infos = accounts.to_vec();
                let mut request = sell_quote_request(41, 250, 7);
                match mutation {
                    0 => infos[3].is_writable = false,
                    1 => infos[3].is_signer = true,
                    2 => infos[4].is_writable = false,
                    3 => infos[2].is_signer = false,
                    4 => infos[10].is_writable = false,
                    5 => infos[11].is_signer = true,
                    6 => crate::token_transfer::tests::set_token_amount(&infos[12], 100).unwrap(),
                    7 => request.expected_revision += 1,
                    8 => request.transfer_fee.epoch = 42,
                    9 => request.min_gor_out = u64::MAX,
                    10 => update::<EnginePoolV2>(&infos[3], |pool| {
                        pool.cumulative_creator_fees_accrued = u64::MAX;
                        pool.cumulative_creator_fees_claimed =
                            u64::MAX - pool.unclaimed_creator_fees;
                    }),
                    11 => crate::token_transfer::tests::set_token_amount(&infos[5], 0).unwrap(),
                    _ => update::<ProtocolState>(&infos[1], |protocol| {
                        protocol.globally_paused = true
                    }),
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert!(settle_sell_fixture(
                    &infos,
                    &infos[10..12],
                    ids,
                    &request,
                    |_, _, _| panic!("Invalid preparation must not invoke")
                )
                .is_err());
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    settle_fee_policy_sell(
                        &ids.coordinator,
                        sell_transfer_accounts(&infos),
                        &infos[10..12],
                        ids,
                        &request
                    ),
                    Err(RuntimeError::WrongProgram.into())
                );
            });
        }
        with_sell_settlement_pages(true, true, |accounts, ids| {
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for fail_rent in [false, true] {
                assert_eq!(
                    settle_fee_policy_sell_with(
                        sell_transfer_accounts(accounts),
                        &accounts[10..12],
                        ids,
                        &sell_quote_request(41, 250, 7),
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        },
                        |_, _, _| panic!("Sysvar failure must not invoke")
                    ),
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            }
        });
    }

    #[test]
    fn fee_policy_sell_settlement_propagates_cpi_failures_without_accounting_or_payout() {
        for mutation in 0..3 {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let request = sell_quote_request(41, 250, 7);
                let mut amounts = prepare_sell_fixture(accounts, &accounts[10..12], ids, &request)
                    .unwrap()
                    .quote()
                    .tokens();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let result = settle_sell_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |_, forwarded, _| {
                        if mutation == 1 {
                            return Ok(());
                        }
                        if mutation == 2 {
                            amounts.net -= 1;
                        }
                        simulate_buy_token_transfer(forwarded, amounts)?;
                        if mutation == 0 {
                            Err(ProgramError::Custom(714))
                        } else {
                            Ok(())
                        }
                    },
                );
                assert_eq!(
                    result,
                    Err(if mutation == 0 {
                        RuntimeError::Program(ProgramError::Custom(714)).into()
                    } else {
                        RuntimeError::AccountRelationship.into()
                    })
                );
                for index in [3, 4, 10, 11] {
                    assert_eq!(bytes(&accounts[index]), before[index].0);
                }
                assert_eq!(accounts[0].lamports(), before[0].1);
                assert_eq!(accounts[4].lamports(), before[4].1);
                if mutation != 1 {
                    assert_ne!(bytes(&accounts[12]), before[12].0);
                }
            });
        }
    }

    #[test]
    fn fee_policy_sell_settlement_acquires_all_accounting_borrows_before_any_write() {
        for blocked in [3, 4, 10, 11] {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let request = sell_quote_request(41, 250, 7);
                let quoted =
                    prepare_sell_fixture(accounts, &accounts[10..12], ids, &request).unwrap();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let mut held = None;
                let result = settle_sell_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |_, forwarded, _| {
                        simulate_buy_token_transfer(forwarded, quoted.quote().tokens())?;
                        held = Some(accounts[blocked].try_borrow_data()?);
                        Ok(())
                    },
                );
                assert_eq!(
                    result,
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                for index in [3, 4, 10, 11] {
                    assert_eq!(bytes(&accounts[index]), before[index].0);
                    assert!(accounts[index].try_borrow_mut_data().is_ok());
                }
                assert_ne!(bytes(&accounts[12]), before[12].0);
                assert_eq!(
                    accounts[0].lamports(),
                    before[0].1 + quoted.quote().plan().amounts.net_gor_output
                );
                assert_eq!(
                    accounts[4].lamports(),
                    before[4].1 - quoted.quote().plan().amounts.net_gor_output
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_settlement_saturates_volume_but_checks_fee_accounting() {
        with_sell_settlement_pages(true, true, |accounts, ids| {
            crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
            let request = sell_quote_request(41, 250, 7);
            let quoted = prepare_sell_fixture(accounts, &accounts[10..12], ids, &request).unwrap();
            let fee = quoted.quote().plan().amounts.engine_fee;
            update::<EnginePoolV2>(&accounts[3], |pool| {
                pool.cumulative_net_sell_token_credits = u64::MAX - 1;
                pool.cumulative_creator_fees_accrued = u64::MAX - fee;
                pool.cumulative_creator_fees_claimed =
                    pool.cumulative_creator_fees_accrued - pool.unclaimed_creator_fees;
            });
            let settled = settle_sell_fixture(
                accounts,
                &accounts[10..12],
                ids,
                &request,
                |_, forwarded, _| simulate_buy_token_transfer(forwarded, quoted.quote().tokens()),
            )
            .unwrap();
            let vaults = load_fee_policy_vaults_with_rent(
                &accounts[2],
                &accounts[3],
                &accounts[4],
                &accounts[5],
                &accounts[9],
                ids,
                || Ok(solana_sysvar::rent::Rent::default()),
            )
            .unwrap();
            let pool = vaults.accounts.pool;
            assert_eq!(pool.cumulative_creator_fees_accrued, u64::MAX);
            assert_eq!(pool.cumulative_net_sell_token_credits, u64::MAX);
            assert_eq!(
                pool.cumulative_creator_fees_accrued - pool.cumulative_creator_fees_claimed,
                pool.unclaimed_creator_fees
            );
            assert_eq!(pool.outstanding_settled_tokens, 0);
            assert_eq!(
                pool.spendable_token_reserve,
                pool.initial_spendable_inventory
            );
            assert_eq!(settled.movements().token_transfer().quote(), quoted.quote());
        });
    }

    #[test]
    fn fee_policy_sell_return_publication_matches_final_accounts_and_preencoded_bytes() {
        use sovereign_protocol_abi::return_data::{Sell, SellInventoryFeePolicyV1};
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            with_sell_settlement_pages(token_2022, fee_config, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let request = if fee_config {
                    sell_quote_request(41, 250, 7)
                } else {
                    sell_quote_request(0, 0, 0)
                };
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let prepared = prepare_fee_policy_sell_execution_with(
                    sell_transfer_accounts(accounts),
                    &accounts[10..12],
                    ids,
                    &request,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    || Ok(41),
                )
                .unwrap();
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                let quote = prepared.sell.quote();
                let plan = quote.plan();
                let mut trace = Vec::new();
                let result = settle_sell_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        trace.push(instruction.program_id);
                        simulate_buy_token_transfer(forwarded, quote.tokens())
                    },
                );
                let mut published = None;
                let settled = publish_fee_policy_sell_with(result, |data| {
                    trace.push(ids.engine);
                    let pool = load_engine_pool_v2(
                        &accounts[3],
                        &ids.engine,
                        &ids.coordinator,
                        accounts[2].key,
                    )
                    .unwrap();
                    assert_eq!(pool.outstanding_settled_tokens, 0);
                    for account in accounts {
                        drop(account.try_borrow_mut_data().unwrap());
                        drop(account.try_borrow_mut_lamports().unwrap());
                    }
                    published = Some(data.to_vec());
                })
                .unwrap();
                assert_eq!(trace, [*accounts[13].key, ids.engine]);
                assert_eq!(published.as_deref(), Some(settled.return_data()));
                assert_eq!(settled.return_data(), prepared.return_data);
                assert_eq!(settled.returned(), &prepared.returned);
                assert_eq!(settled.return_data().len(), 379);
                assert_eq!(&settled.return_data()[..12], b"SOVENG4\0\x02\x0f\x2f\x01");
                let returned = decode_engine_return::<SellInventoryFeePolicyV1>(
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: settled.return_data(),
                    }),
                    &ids.engine.to_bytes(),
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes(),
                )
                .unwrap();
                assert_eq!(&returned, settled.returned());
                let after = load_fee_policy_vaults_with_rent(
                    &accounts[2],
                    &accounts[3],
                    &accounts[4],
                    &accounts[5],
                    &accounts[9],
                    ids,
                    || Ok(solana_sysvar::rent::Rent::default()),
                )
                .unwrap();
                let pool = &after.accounts.pool;
                assert_eq!(
                    returned,
                    SellInventoryFeePolicyV1 {
                        policy: pool.fee_policy.clone(),
                        protocol_max_swap_fee_bps: load_fee_policy_protocol(
                            &accounts[1],
                            &ids.coordinator
                        )
                        .unwrap()
                        .max_swap_fee_bps,
                        sell: Sell {
                            requested_gross_tokens: request.token_input,
                            gross_tokens_debited: quote.tokens().gross,
                            token_transfer_fee: quote.tokens().withheld,
                            net_tokens_credited: quote.tokens().net,
                            gross_tokens_untransferred: request.token_input - quote.tokens().gross,
                            fee_epoch: request.transfer_fee.epoch,
                            fee_bps: request.transfer_fee.basis_points,
                            maximum_fee: request.transfer_fee.maximum_fee,
                            gross_gor_payout: plan.gross_gor_payout,
                            engine_fee: plan.amounts.engine_fee,
                            net_gor_received: accounts[0].lamports() - before[0].1,
                            pre_fee_price: settled.pre_fee_price(),
                            effective_price: settled.effective_price(),
                            start_bin: 128,
                            end_bin: pool.active_bin,
                            start_page: 1,
                            end_page: pool.active_bin / 128,
                            is_partial: true,
                            snapshot: EngineStateSnapshot {
                                principal_gor_reserve: pool.principal_gor_reserve,
                                spendable_token_reserve: pool.spendable_token_reserve,
                                unclaimed_creator_fees: pool.unclaimed_creator_fees,
                                cumulative_creator_fees_accrued: pool
                                    .cumulative_creator_fees_accrued,
                                cumulative_creator_fees_claimed: pool
                                    .cumulative_creator_fees_claimed,
                                outstanding_settled_tokens: pool.outstanding_settled_tokens,
                                actual_gor_vault_balance: accounts[4].lamports()
                                    - solana_sysvar::rent::Rent::default()
                                        .minimum_balance(GorVault::LEN),
                                actual_spendable_token_vault_balance: after
                                    .token_balances
                                    .spendable_tokens,
                                token_vault_withheld_amount: after.token_balances.withheld_tokens,
                                active_bin: pool.active_bin,
                                active_page: pool.active_bin / 128,
                                open_bin_array_count: pool.open_bin_array_count,
                                open_vault_count: pool.open_vault_count,
                                pool_state: pool.pool_state,
                            },
                        },
                    }
                );
                assert_eq!(bytes(&accounts[2]), before[2].0);
                assert!(decode_engine_return::<Sell>(
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: settled.return_data()
                    }),
                    &ids.engine.to_bytes(),
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes()
                )
                .is_err());
            });
        }
    }

    #[test]
    fn fee_policy_sell_return_binds_live_cap_zero_fee_epoch_and_partial_status() {
        for gross_limit in [120, 1000] {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                install_quote_transfer_fee(accounts, 0, 0);
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 100);
                let mut request = sell_quote_request(41, 0, 0);
                request.token_input = gross_limit;
                request.max_swap_fee_bps = 100;
                let quoted =
                    prepare_sell_fixture(accounts, &accounts[10..12], ids, &request).unwrap();
                assert_eq!(quoted.quote().effective_swap_fee_bps(), 100);
                let result = settle_sell_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |_, forwarded, _| {
                        simulate_buy_token_transfer(forwarded, quoted.quote().tokens())
                    },
                );
                let mut calls = 0;
                let settled = publish_fee_policy_sell_with(result, |_| calls += 1).unwrap();
                let returned = settled.returned();
                assert_eq!(calls, 1);
                assert_eq!(returned.policy.sell_fee_bps, 300);
                assert_eq!(returned.protocol_max_swap_fee_bps, 100);
                assert_eq!(
                    (
                        returned.sell.fee_epoch,
                        returned.sell.fee_bps,
                        returned.sell.maximum_fee
                    ),
                    (41, 0, 0)
                );
                assert_eq!(returned.sell.token_transfer_fee, 0);
                assert_eq!(returned.sell.is_partial, gross_limit == 1000);
                assert_eq!(
                    returned.sell.gross_tokens_untransferred,
                    gross_limit - returned.sell.gross_tokens_debited
                );
                assert_eq!(
                    u128::from(returned.sell.engine_fee),
                    u128::from(returned.sell.gross_gor_payout) * 100 / 10_000
                );
                assert_eq!(returned.sell.start_bin, 128);
                assert_eq!(
                    returned.sell.end_bin,
                    if gross_limit == 120 { 128 } else { 0 }
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_return_never_publishes_after_preflight_cpi_payout_or_commit_failure() {
        for failure in 0..6 {
            with_sell_settlement_pages(true, true, |accounts, ids| {
                crate::token_transfer::tests::set_token_amount(&accounts[12], 1000).unwrap();
                let mut request = sell_quote_request(41, 250, 7);
                let quoted =
                    prepare_sell_fixture(accounts, &accounts[10..12], ids, &request).unwrap();
                if failure == 0 {
                    request.expected_revision -= 1;
                }
                let mut held_data = None;
                let mut held_lamports = None;
                let mut calls = 0;
                let result = settle_sell_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |_, forwarded, _| {
                        calls += 1;
                        if failure == 5 {
                            return Ok(());
                        }
                        simulate_buy_token_transfer(forwarded, quoted.quote().tokens())?;
                        match failure {
                            1 => return Err(ProgramError::Custom(724)),
                            2 => held_data = Some(accounts[11].try_borrow_data()?),
                            3 => **accounts[1].try_borrow_mut_lamports()? += 1,
                            4 => held_lamports = Some(accounts[0].try_borrow_lamports()?),
                            _ => (),
                        }
                        Ok(())
                    },
                );
                let mut publications = 0;
                let result = publish_fee_policy_sell_with(result, |_| publications += 1);
                assert_eq!(publications, 0);
                assert_eq!(calls, usize::from(failure != 0));
                assert_eq!(
                    result,
                    Err(match failure {
                        0 => FeePolicyPricingError::RevisionMismatch,
                        1 => RuntimeError::Program(ProgramError::Custom(724)).into(),
                        2 | 4 => RuntimeError::Program(ProgramError::AccountBorrowFailed).into(),
                        _ => RuntimeError::AccountRelationship.into(),
                    })
                );
                drop(held_data);
                drop(held_lamports);
                assert_eq!(
                    execute_fee_policy_sell(
                        &ids.coordinator,
                        sell_transfer_accounts(accounts),
                        &accounts[10..12],
                        ids,
                        &request
                    ),
                    Err(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    fn with_coordinator_fee_policy_sell_accounts(
        token_2022: bool,
        fee_config: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        with_sell_settlement_pages(token_2022, fee_config, |accounts, ids| {
            let mut infos = accounts.to_vec();
            infos[2].is_signer = false;
            crate::token_transfer::tests::set_token_amount(&infos[12], 1000).unwrap();
            test(&infos, ids);
        });
    }

    fn sell_cpi_accounts<'info>(accounts: &[AccountInfo<'info>]) -> Vec<AccountInfo<'info>> {
        [0, 1, 2, 3, 9, 4, 5, 12, 13, 6, 7, 8, 10, 11]
            .iter()
            .map(|index| accounts[*index].clone())
            .collect()
    }

    fn sell_cpi_data(request: &FeePolicySellQuoteRequest) -> Vec<u8> {
        CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
            expected_revision: request.expected_revision,
            token_input: request.token_input,
            min_gor_out: request.min_gor_out,
            max_swap_fee_bps: request.max_swap_fee_bps,
            transfer_fee_quote: request.transfer_fee,
        }
        .encode()
        .unwrap()
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SellCpiBehavior {
        Succeed,
        RetainStale,
        SilentWrite,
        Clear,
        WrongProducer,
        ReturnByte(usize),
        FalseSuccess,
        PoolDrift,
        ExtraDrift(usize),
        FailBefore,
        FailAfter,
        EventFail,
        EventDrift(usize),
    }

    struct SellCpi<'info> {
        epoch: u64,
        coordinator: Pubkey,
        engine: Pubkey,
        instruction: solana_instruction::Instruction,
        success_return: Vec<u8>,
        returned: Option<(Pubkey, Vec<u8>)>,
        protected: [AccountInfo<'info>; 3],
        sovereign: AccountInfo<'info>,
        events: Vec<SellInventoryFeePolicyExecutedV1>,
        behavior: SellCpiBehavior,
        calls: Vec<&'static str>,
    }

    impl<'info> SellCpi<'info> {
        fn new(
            accounts: &[AccountInfo<'info>],
            ids: &crate::dispatch::ProgramIds,
            request: &FeePolicySellQuoteRequest,
            behavior: SellCpiBehavior,
        ) -> Self {
            Self::new_at_epoch(accounts, ids, request, behavior, 41)
        }

        fn new_at_epoch(
            accounts: &[AccountInfo<'info>],
            ids: &crate::dispatch::ProgramIds,
            request: &FeePolicySellQuoteRequest,
            behavior: SellCpiBehavior,
            epoch: u64,
        ) -> Self {
            let prepared = prepare_coordinator_fee_policy_sell_with(
                coordinator_fee_policy_sell_accounts(accounts).unwrap(),
                &accounts[12..],
                ids,
                request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(epoch),
            )
            .unwrap();
            let success_return = sovereign_protocol_abi::return_data::encode_engine_return(
                &accounts[2].key.to_bytes(),
                &accounts[3].key.to_bytes(),
                prepared.expected_return(),
            )
            .unwrap();
            let metas = [2, 3, 0, 4, 5, 6, 7, 8, 1]
                .iter()
                .map(|index| &accounts[*index])
                .chain(accounts[12..].iter())
                .enumerate()
                .map(|(index, account)| solana_instruction::AccountMeta {
                    pubkey: *account.key,
                    is_signer: matches!(index, 0 | 2),
                    is_writable: matches!(index, 1 | 2 | 4 | 5 | 6) || index >= 9,
                })
                .collect();
            Self {
                epoch,
                coordinator: ids.coordinator,
                engine: ids.engine,
                instruction: solana_instruction::Instruction {
                    program_id: ids.engine,
                    accounts: metas,
                    data: request.engine_instruction().encode().unwrap(),
                },
                returned: Some((ids.engine, success_return.clone())),
                success_return,
                protected: [
                    accounts[9].clone(),
                    accounts[10].clone(),
                    accounts[11].clone(),
                ],
                sovereign: accounts[2].clone(),
                events: Vec::new(),
                behavior,
                calls: Vec::new(),
            }
        }
    }

    impl crate::cpi::CpiBackend for SellCpi<'_> {
        fn current_slot(&mut self) -> Result<u64, RuntimeError> {
            panic!("Sell invocation must not read an event slot");
        }

        fn set_return_data(&mut self, data: &[u8]) {
            self.calls.push("sentinel");
            assert_eq!(data, b"SOVCPI\0\x01");
            self.returned = Some((self.coordinator, data.to_vec()));
        }

        fn invoke_signed(
            &mut self,
            instruction: &solana_instruction::Instruction,
            accounts: &[AccountInfo<'_>],
            signer_seeds: &[&[&[u8]]],
        ) -> Result<(), ProgramError> {
            if instruction.program_id == self.coordinator {
                self.calls.push("event");
                assert_eq!(self.calls, ["sentinel", "invoke", "read", "event"]);
                assert_eq!(accounts.len(), 2);
                assert_eq!(accounts[0].key, self.protected[1].key);
                assert_eq!(accounts[1].key, &self.coordinator);
                assert!(accounts[1].executable);
                assert!(!accounts[0].is_signer);
                assert!(!accounts[0].is_writable);
                assert_eq!(
                    instruction.accounts,
                    alloc::vec![solana_instruction::AccountMeta::new_readonly(
                        *accounts[0].key,
                        true
                    )]
                );
                assert_eq!(signer_seeds.len(), 1);
                assert_eq!(signer_seeds[0].len(), 2);
                assert_eq!(signer_seeds[0][0], b"__event_authority");
                assert_eq!(
                    Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                    *accounts[0].key
                );
                let mut authority = accounts[0].clone();
                authority.is_signer = true;
                process_fee_policy_sell_event_cpi(
                    &self.coordinator,
                    &self.coordinator,
                    &[authority],
                    &instruction.data,
                )
                .unwrap();
                let event =
                    SellInventoryFeePolicyExecutedV1::decode_cpi(&instruction.data).unwrap();
                let sovereign = load_financial_sovereign(
                    &self.sovereign,
                    self.sovereign.key,
                    &self.coordinator,
                )
                .unwrap();
                assert_eq!(event.header.sequence, sovereign.event_sequence);
                drop(self.sovereign.try_borrow_mut_data()?);
                self.events.push(event);
                self.returned = Some((self.coordinator, instruction.data.clone()));
                if self.behavior == SellCpiBehavior::EventFail {
                    return Err(ProgramError::Custom(6789));
                }
                if let SellCpiBehavior::EventDrift(index) = self.behavior {
                    **self.protected[index].try_borrow_mut_lamports()? += 1;
                }
                return Ok(());
            }
            self.calls.push("invoke");
            assert_eq!(self.calls, ["sentinel", "invoke"]);
            assert_eq!(instruction, &self.instruction);
            assert_eq!(accounts.len(), instruction.accounts.len() + 1);
            assert_eq!(accounts.last().unwrap().key, &self.engine);
            assert!(accounts.last().unwrap().executable);
            assert_eq!(signer_seeds.len(), 1);
            assert_eq!(signer_seeds[0].len(), 3);
            let sovereign =
                load_financial_sovereign(&accounts[0], accounts[0].key, &self.coordinator).unwrap();
            assert_eq!(signer_seeds[0][0], b"sovereign");
            assert_eq!(signer_seeds[0][1], sovereign.sovereign_id.to_le_bytes());
            assert_eq!(signer_seeds[0][2], [sovereign.bump]);
            assert_eq!(
                Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                *accounts[0].key
            );
            assert!(!accounts[0].is_signer);
            assert!(accounts[0].is_writable);
            let mut callee = accounts[..instruction.accounts.len()].to_vec();
            for (account, meta) in callee.iter_mut().zip(&instruction.accounts) {
                assert_eq!(account.key, &meta.pubkey);
                assert!(!meta.is_writable || account.is_writable);
                assert!(!meta.is_signer || account.is_signer || account.key == accounts[0].key);
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
            }
            let decoded = EngineFeePolicySellInstruction::decode(&instruction.data).unwrap();
            let addresses: Vec<_> = callee
                .iter()
                .map(|account| account.key.to_bytes())
                .collect();
            crate::validate_runtime_metas(decoded.account_schema(), &callee, &addresses).unwrap();
            if self.behavior == SellCpiBehavior::FailBefore {
                return Err(ProgramError::Custom(4321));
            }
            if self.behavior == SellCpiBehavior::RetainStale {
                return Ok(());
            }
            if self.behavior == SellCpiBehavior::FalseSuccess {
                self.returned = Some((self.engine, self.success_return.clone()));
                return Ok(());
            }
            let request = FeePolicySellQuoteRequest::from(&decoded);
            let ids = crate::dispatch::ProgramIds {
                coordinator: self.coordinator,
                engine: self.engine,
            };
            let named = engine_fee_policy_sell_accounts(&callee).unwrap();
            let prepared = prepare_fee_policy_sell_execution_with(
                named,
                &callee[9..],
                &ids,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(self.epoch),
            )
            .unwrap();
            let tokens = prepared.sell.quote().tokens();
            let epoch = self.epoch;
            let settled = execute_engine_fee_policy_sell_with(
                &self.engine,
                &ids,
                &callee,
                &instruction.data,
                (|| Ok(solana_sysvar::rent::Rent::default()), || Ok(epoch)),
                |_, forwarded, seeds| {
                    assert!(seeds.is_empty());
                    simulate_buy_token_transfer(forwarded, tokens)
                },
                |data| {
                    if self.behavior != SellCpiBehavior::SilentWrite {
                        self.returned = Some((self.engine, data.to_vec()));
                    }
                },
            )
            .unwrap();
            assert_eq!(settled.return_data(), self.success_return);
            match self.behavior {
                SellCpiBehavior::Clear => self.returned = None,
                SellCpiBehavior::WrongProducer => self.returned.as_mut().unwrap().0 = WRONG,
                SellCpiBehavior::ReturnByte(offset) => {
                    self.returned.as_mut().unwrap().1[offset] ^= 1
                }
                SellCpiBehavior::PoolDrift => {
                    update::<EnginePoolV2>(&callee[1], |pool| pool.active_bin += 1)
                }
                SellCpiBehavior::ExtraDrift(index) => {
                    **self.protected[index].try_borrow_mut_lamports()? += 1
                }
                SellCpiBehavior::FailAfter => return Err(ProgramError::Custom(4321)),
                _ => (),
            }
            Ok(())
        }

        fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
            self.calls.push("read");
            self.returned.clone()
        }
    }

    fn invoke_sell_fixture(
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
        backend: &mut SellCpi<'_>,
    ) -> Result<InvokedFeePolicySell, FeePolicyPricingError> {
        invoke_and_reconcile_fee_policy_sell_with(
            executing_program,
            ids,
            accounts,
            data,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            backend,
        )
    }

    #[test]
    fn fee_policy_sell_cpi_forwards_exact_signed_contract_and_reconciles_settlement() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for (gross_limit, page_count) in [(120, 1), (120, 2), (1000, 2)] {
                with_coordinator_fee_policy_sell_accounts(
                    token_2022,
                    fee_config,
                    |original, ids| {
                        if zero_fee {
                            install_quote_transfer_fee(original, 0, 0);
                        }
                        let mut accounts = sell_cpi_accounts(original);
                        accounts.truncate(12 + page_count);
                        accounts[7].key = &WRONG;
                        let mut request = if fee_config {
                            sell_quote_request(
                                41,
                                if zero_fee { 0 } else { 250 },
                                if zero_fee { 0 } else { 7 },
                            )
                        } else {
                            sell_quote_request(0, 0, 0)
                        };
                        request.token_input = gross_limit;
                        let mut backend =
                            SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
                        let sovereign = bytes(&accounts[2]);
                        let mut rent_reads = 0;
                        let mut epoch_reads = 0;
                        let invoked = invoke_and_reconcile_fee_policy_sell_with(
                            &ids.coordinator,
                            ids,
                            &accounts,
                            &sell_cpi_data(&request),
                            || {
                                rent_reads += 1;
                                Ok(solana_sysvar::rent::Rent::default())
                            },
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                            &mut backend,
                        )
                        .unwrap();
                        assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                        assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                        assert_eq!(backend.instruction.accounts.len(), 9 + page_count);
                        assert_eq!(backend.instruction.accounts[6].pubkey, WRONG);
                        assert_eq!(
                            invoked.verify_current_accounts(&ids.coordinator, &accounts),
                            Ok(())
                        );
                        assert_eq!(sovereign, bytes(&accounts[2]));
                        assert!(!accounts[2].is_signer);
                        assert!(accounts[2].is_writable);
                        assert_eq!(
                            sovereign_protocol_abi::return_data::encode_engine_return(
                                &accounts[2].key.to_bytes(),
                                &accounts[3].key.to_bytes(),
                                invoked.returned(),
                            )
                            .unwrap(),
                            backend.success_return
                        );
                        for account in &accounts {
                            drop(account.try_borrow_mut_data().unwrap());
                            drop(account.try_borrow_mut_lamports().unwrap());
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn fee_policy_sell_cpi_rejects_stale_spoofed_false_success_and_post_write_failures() {
        for behavior in [
            SellCpiBehavior::RetainStale,
            SellCpiBehavior::SilentWrite,
            SellCpiBehavior::Clear,
            SellCpiBehavior::WrongProducer,
            SellCpiBehavior::ReturnByte(0),
            SellCpiBehavior::ReturnByte(8),
            SellCpiBehavior::ReturnByte(9),
            SellCpiBehavior::ReturnByte(10),
            SellCpiBehavior::ReturnByte(12),
            SellCpiBehavior::ReturnByte(44),
            SellCpiBehavior::ReturnByte(80),
            SellCpiBehavior::ReturnByte(176),
            SellCpiBehavior::ReturnByte(178),
            SellCpiBehavior::FalseSuccess,
            SellCpiBehavior::PoolDrift,
            SellCpiBehavior::ExtraDrift(0),
            SellCpiBehavior::ExtraDrift(1),
            SellCpiBehavior::ExtraDrift(2),
            SellCpiBehavior::FailBefore,
            SellCpiBehavior::FailAfter,
        ] {
            with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
                let accounts = sell_cpi_accounts(original);
                let request = sell_quote_request(41, 250, 7);
                let mut backend = SellCpi::new(&accounts, ids, &request, behavior);
                let before = accounts[0].lamports();
                let result = invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&request),
                    &mut backend,
                );
                let expected = match behavior {
                    SellCpiBehavior::RetainStale
                    | SellCpiBehavior::SilentWrite
                    | SellCpiBehavior::WrongProducer => {
                        RuntimeError::Return(ReturnError::ProgramMismatch)
                    }
                    SellCpiBehavior::Clear => RuntimeError::Return(ReturnError::Missing),
                    SellCpiBehavior::ReturnByte(0) => {
                        RuntimeError::Return(ReturnError::MagicMismatch)
                    }
                    SellCpiBehavior::ReturnByte(8) => {
                        RuntimeError::Return(ReturnError::VersionMismatch)
                    }
                    SellCpiBehavior::ReturnByte(9) => {
                        RuntimeError::Return(ReturnError::OperationMismatch)
                    }
                    SellCpiBehavior::ReturnByte(10) => {
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    SellCpiBehavior::ReturnByte(12 | 44) => {
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    SellCpiBehavior::ReturnByte(_) => {
                        RuntimeError::Return(ReturnError::SnapshotMismatch)
                    }
                    SellCpiBehavior::FailBefore | SellCpiBehavior::FailAfter => {
                        RuntimeError::Program(ProgramError::Custom(4321))
                    }
                    _ => RuntimeError::AccountRelationship,
                };
                assert_eq!(result.err(), Some(expected.into()), "{behavior:?}");
                if matches!(
                    behavior,
                    SellCpiBehavior::FailBefore | SellCpiBehavior::FailAfter
                ) {
                    assert_eq!(backend.calls, ["sentinel", "invoke"]);
                } else {
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                }
                assert_eq!(
                    accounts[0].lamports() == before,
                    matches!(
                        behavior,
                        SellCpiBehavior::RetainStale
                            | SellCpiBehavior::FalseSuccess
                            | SellCpiBehavior::FailBefore
                    )
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_cpi_rejects_invalid_wire_context_accounts_and_quotes_before_invocation() {
        with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(41, 250, 7);
            let data = sell_cpi_data(&request);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                invoke_sell_fixture(&ids.engine, ids, &accounts, &data, &mut backend).err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                invoke_and_reconcile_fee_policy_sell(&ids.engine, ids, &accounts, &data).err(),
                Some(RuntimeError::WrongProgram.into())
            );
            for length in 0..52 {
                assert!(invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data[..length],
                    &mut backend
                )
                .is_err());
            }
            let mut trailing = data.clone();
            trailing.push(0);
            for invalid in [
                trailing,
                request.engine_instruction().encode().unwrap(),
                buy_cpi_data(&receipt_request(41, 250, 7)),
            ] {
                assert!(invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &invalid,
                    &mut backend
                )
                .is_err());
            }
            for length in 0..12 {
                assert_eq!(
                    invoke_sell_fixture(
                        &ids.coordinator,
                        ids,
                        &accounts[..length],
                        &data,
                        &mut backend
                    )
                    .err(),
                    Some(RuntimeError::Metas(MetaError::AccountCount).into())
                );
            }
            let mut oversized = accounts[..12].to_vec();
            oversized.extend(core::iter::repeat_n(accounts[12].clone(), 50));
            assert_eq!(
                invoke_sell_fixture(&ids.coordinator, ids, &oversized, &data, &mut backend).err(),
                Some(RuntimeError::Metas(MetaError::AccountCount).into())
            );
            for index in 0..accounts.len() {
                for mutation in 0..4 {
                    let mut changed = accounts.clone();
                    match mutation {
                        0 if index == 7 => continue,
                        0 => changed[index].key = &WRONG,
                        1 => changed[index].is_signer = !changed[index].is_signer,
                        2 => changed[index].is_writable = !changed[index].is_writable,
                        _ => changed[index].executable = !changed[index].executable,
                    }
                    assert!(
                        invoke_sell_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                            .is_err(),
                        "role {index} mutation {mutation}"
                    );
                }
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed[other] = changed[index].clone();
                    assert!(
                        invoke_sell_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                            .is_err(),
                        "alias {index} {other}"
                    );
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    assert!(
                        invoke_sell_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                            .is_err(),
                        "swap {index} {other}"
                    );
                }
            }
            for variant in 0..7 {
                let mut changed = request;
                match variant {
                    0 => changed.expected_revision += 1,
                    1 => changed.token_input = 0,
                    2 => changed.min_gor_out = u64::MAX,
                    3 => changed.max_swap_fee_bps = 0,
                    4 => changed.transfer_fee.epoch += 1,
                    5 => changed.transfer_fee.basis_points += 1,
                    _ => changed.transfer_fee.maximum_fee += 1,
                }
                assert!(invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&changed),
                    &mut backend
                )
                .is_err());
            }
            for count in [0, 1] {
                assert!(invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts[..12 + count],
                    &data,
                    &mut backend
                )
                .is_err());
            }
            assert!(backend.calls.is_empty());
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_sell_cpi_reloads_state_and_propagates_sysvar_and_borrow_failures_before_invocation(
    ) {
        with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(41, 250, 7);
            let data = sell_cpi_data(&request);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            for variant in 0..8 {
                let index = match variant {
                    0 | 1 => 1,
                    2 | 3 => 2,
                    4 => 3,
                    5 | 6 => 7,
                    _ => 5,
                };
                let saved = bytes(&accounts[index]);
                match variant {
                    0 => update::<ProtocolState>(&accounts[index], |protocol| {
                        protocol.globally_paused = true
                    }),
                    1 => update::<ProtocolState>(&accounts[index], |protocol| {
                        protocol.authorized_trader = WRONG.to_bytes()
                    }),
                    2 => update::<SovereignV2>(&accounts[index], |sovereign| {
                        sovereign.event_sequence = u64::MAX
                    }),
                    3 => update::<SovereignV2>(&accounts[index], |sovereign| {
                        sovereign.fee_policy.revision += 1
                    }),
                    4 => update::<EnginePoolV2>(&accounts[index], |pool| {
                        pool.fee_policy.revision += 1
                    }),
                    5 => update_destination(&accounts[index], |source| source.amount = 0),
                    6 => update_destination(&accounts[index], |source| source.owner = WRONG),
                    _ => update::<GorVault>(&accounts[index], |vault| {
                        vault.accounted_principal_gor += 1
                    }),
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert!(
                    invoke_sell_fixture(&ids.coordinator, ids, &accounts, &data, &mut backend)
                        .is_err(),
                    "state {variant}"
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                accounts[index]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&saved);
            }
            for fail_rent in [false, true] {
                assert_eq!(
                    invoke_and_reconcile_fee_policy_sell_with(
                        &ids.coordinator,
                        ids,
                        &accounts,
                        &data,
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        },
                        &mut backend,
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
            }
            for account in &accounts {
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    invoke_sell_fixture(&ids.coordinator, ids, &accounts, &data, &mut backend)
                        .err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                if !account.executable {
                    let held = account.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        invoke_sell_fixture(&ids.coordinator, ids, &accounts, &data, &mut backend)
                            .err(),
                        Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                    drop(held);
                }
            }
            assert!(backend.calls.is_empty());
        });
    }

    #[test]
    fn fee_policy_sell_cpi_receipt_rechecks_all_roles_pages_and_extra_account_borrows() {
        with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(0, 0, 0);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let invoked = invoke_sell_fixture(
                &ids.coordinator,
                ids,
                &accounts,
                &sell_cpi_data(&request),
                &mut backend,
            )
            .unwrap();
            assert_eq!(
                invoked.verify_current_accounts(&ids.engine, &accounts),
                Err(RuntimeError::WrongProgram.into())
            );
            for length in 0..accounts.len() {
                assert!(invoked
                    .verify_current_accounts(&ids.coordinator, &accounts[..length])
                    .is_err());
            }
            let mut oversized = accounts.clone();
            oversized.extend(core::iter::repeat_n(accounts[12].clone(), 50));
            assert_eq!(
                invoked.verify_current_accounts(&ids.coordinator, &oversized),
                Err(RuntimeError::Metas(MetaError::AccountCount).into())
            );
            for index in 0..accounts.len() {
                for mutation in 0..5 {
                    let mut changed = accounts.clone();
                    match mutation {
                        0 => changed[index].key = &WRONG,
                        1 => {
                            changed[index].owner = if changed[index].owner == &WRONG {
                                &solana_system_interface::program::ID
                            } else {
                                &WRONG
                            }
                        }
                        2 => changed[index].is_signer = !changed[index].is_signer,
                        3 => changed[index].is_writable = !changed[index].is_writable,
                        _ => changed[index].executable = !changed[index].executable,
                    }
                    assert_eq!(
                        invoked.verify_current_accounts(&ids.coordinator, &changed),
                        Err(RuntimeError::AccountRelationship.into()),
                        "role {index} mutation {mutation}"
                    );
                }
                **accounts[index].try_borrow_mut_lamports().unwrap() += 1;
                assert_eq!(
                    invoked.verify_current_accounts(&ids.coordinator, &accounts),
                    Err(RuntimeError::AccountRelationship.into())
                );
                **accounts[index].try_borrow_mut_lamports().unwrap() -= 1;
                let held = accounts[index].try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    invoked.verify_current_accounts(&ids.coordinator, &accounts),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                if !accounts[index].executable {
                    let saved = bytes(&accounts[index]);
                    if !saved.is_empty() {
                        accounts[index].try_borrow_mut_data().unwrap()[0] ^= 1;
                        assert_eq!(
                            invoked.verify_current_accounts(&ids.coordinator, &accounts),
                            Err(RuntimeError::AccountRelationship.into())
                        );
                        accounts[index]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&saved);
                    }
                    let held = accounts[index].try_borrow_mut_data().unwrap();
                    assert_eq!(
                        invoked.verify_current_accounts(&ids.coordinator, &accounts),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                    drop(held);
                }
            }
            let mut changed = accounts.clone();
            changed.swap(12, 13);
            assert_eq!(
                invoked.verify_current_accounts(&ids.coordinator, &changed),
                Err(RuntimeError::AccountRelationship.into())
            );
            assert_eq!(
                invoked.verify_current_accounts(&ids.coordinator, &accounts),
                Ok(())
            );
        });
    }

    #[test]
    fn fee_policy_sell_cpi_guard_rejects_wrong_target_duplicate_executable_and_other_dialects() {
        with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(0, 0, 0);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let instruction = backend.instruction.clone();
            let executable = &accounts[9];
            let mut wrong = instruction.clone();
            wrong.program_id = WRONG;
            assert_eq!(
                crate::cpi::invoke_fee_policy_sell_with(
                    &mut backend,
                    &wrong,
                    core::slice::from_ref(executable),
                    &[],
                    &ids.engine
                ),
                Err(RuntimeError::WrongProgram)
            );
            assert_eq!(
                crate::cpi::invoke_fee_policy_sell_with(
                    &mut backend,
                    &instruction,
                    &[],
                    &[],
                    &ids.engine
                ),
                Err(RuntimeError::WrongProgram)
            );
            assert_eq!(
                crate::cpi::invoke_fee_policy_sell_with(
                    &mut backend,
                    &instruction,
                    &[executable.clone(), executable.clone()],
                    &[],
                    &ids.engine
                ),
                Err(RuntimeError::WrongProgram)
            );
            let mut nonexecutable = executable.clone();
            nonexecutable.executable = false;
            assert_eq!(
                crate::cpi::invoke_fee_policy_sell_with(
                    &mut backend,
                    &instruction,
                    &[nonexecutable],
                    &[],
                    &ids.engine
                ),
                Err(RuntimeError::WrongProgram)
            );
            let prepared = prepare_coordinator_fee_policy_sell_with(
                coordinator_fee_policy_sell_accounts(&accounts).unwrap(),
                &accounts[12..],
                ids,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(41),
            )
            .unwrap();
            let frozen = sovereign_protocol_abi::instructions::EngineInstruction::Sell {
                token_input: request.token_input,
                min_gor_out: request.min_gor_out,
                effective_fee_bps: 10,
                transfer_fee_quote: request.transfer_fee,
            }
            .encode()
            .unwrap();
            let update = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: request.expected_revision,
                policy: prepared.expected_return().policy.clone(),
            }
            .encode()
            .unwrap();
            let buy = receipt_request(0, 0, 0)
                .engine_instruction()
                .encode()
                .unwrap();
            let mut invalid_data = vec![frozen, update, buy, sell_cpi_data(&request)];
            invalid_data.extend((0..52).map(|length| instruction.data[..length].to_vec()));
            let mut trailing = instruction.data.clone();
            trailing.push(0);
            invalid_data.push(trailing);
            for data in invalid_data {
                let mut wrong = instruction.clone();
                wrong.data = data;
                assert!(crate::cpi::invoke_fee_policy_sell_with(
                    &mut backend,
                    &wrong,
                    core::slice::from_ref(executable),
                    &[],
                    &ids.engine
                )
                .is_err());
            }
            assert!(backend.calls.is_empty());
        });
    }

    #[test]
    fn fee_policy_sell_completion_commits_only_sequence_and_emits_exact_reconciled_event() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for (gross_limit, page_count) in [(120, 1), (120, 2), (1000, 2)] {
                with_coordinator_fee_policy_sell_accounts(
                    token_2022,
                    fee_config,
                    |original, ids| {
                        if zero_fee {
                            install_quote_transfer_fee(original, 0, 0);
                        }
                        let mut accounts = sell_cpi_accounts(original);
                        accounts.truncate(12 + page_count);
                        update::<ProtocolState>(&accounts[1], |protocol| {
                            protocol.max_swap_fee_bps = 10
                        });
                        let mut request = if fee_config {
                            sell_quote_request(
                                41,
                                if zero_fee { 0 } else { 250 },
                                if zero_fee { 0 } else { 7 },
                            )
                        } else {
                            sell_quote_request(0, 0, 0)
                        };
                        request.token_input = gross_limit;
                        request.min_gor_out = 17;
                        request.max_swap_fee_bps = 1_500;
                        let mut backend =
                            SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
                        let mut expected_sovereign: SovereignV2 =
                            decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                                .unwrap();
                        expected_sovereign.event_sequence += 1;
                        let mut sysvar_reads = 0;
                        let event = execute_coordinator_fee_policy_sell_with(
                            &ids.coordinator,
                            ids,
                            &accounts,
                            &sell_cpi_data(&request),
                            || {
                                sysvar_reads += 1;
                                Ok((solana_sysvar::rent::Rent::default(), buy_event_clock()))
                            },
                            &mut backend,
                        )
                        .unwrap();
                        assert_eq!(sysvar_reads, 1);
                        assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
                        assert_eq!(backend.events.as_slice(), core::slice::from_ref(&event));
                        assert_eq!(
                            bytes(&accounts[2]),
                            sovereign_protocol_abi::encode_account(&expected_sovereign).unwrap()
                        );
                        assert_eq!(
                            event.header,
                            SovereignEventHeader {
                                event_version: 2,
                                sovereign_id: expected_sovereign.sovereign_id,
                                sovereign: accounts[2].key.to_bytes(),
                                engine_pool: expected_sovereign.engine_pool,
                                sequence: expected_sovereign.event_sequence,
                                slot: buy_event_clock().slot,
                                unix_timestamp: buy_event_clock().unix_timestamp,
                            }
                        );
                        assert_eq!(event.trader, accounts[0].key.to_bytes());
                        assert_eq!(event.token_mint, expected_sovereign.token_mint);
                        assert_eq!(event.token_program, expected_sovereign.token_program);
                        assert_eq!(event.trading_mode, expected_sovereign.trading_mode);
                        assert_eq!(event.min_gor_out, 17);
                        assert_eq!(event.max_swap_fee_bps, 1_500);
                        assert_eq!(event.policy, expected_sovereign.fee_policy);
                        assert_eq!(event.protocol_max_swap_fee_bps, 10);
                        let encoded = event.encode().unwrap();
                        let returned = &backend.success_return;
                        assert_eq!(encoded[202..210], returned[178..186]);
                        assert_eq!(encoded[220..294], returned[186..260]);
                        assert_eq!(encoded[294..396], returned[76..178]);
                        assert_eq!(encoded[396..428], returned[260..292]);
                        assert_eq!(encoded[428..500], returned[293..365]);
                        assert_eq!(encoded[500], returned[292]);
                        assert_eq!(backend.returned.as_ref().unwrap().0, ids.coordinator);
                        for account in &accounts {
                            drop(account.try_borrow_mut_data().unwrap());
                            drop(account.try_borrow_mut_lamports().unwrap());
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn fee_policy_sell_completion_rejects_engine_and_event_failures_without_masking_errors() {
        for behavior in [
            SellCpiBehavior::FailBefore,
            SellCpiBehavior::FailAfter,
            SellCpiBehavior::RetainStale,
            SellCpiBehavior::SilentWrite,
            SellCpiBehavior::WrongProducer,
            SellCpiBehavior::FalseSuccess,
            SellCpiBehavior::ReturnByte(80),
            SellCpiBehavior::ExtraDrift(1),
            SellCpiBehavior::EventFail,
            SellCpiBehavior::EventDrift(0),
            SellCpiBehavior::EventDrift(1),
            SellCpiBehavior::EventDrift(2),
        ] {
            with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
                let accounts = sell_cpi_accounts(original);
                let request = sell_quote_request(41, 250, 7);
                let mut backend = SellCpi::new(&accounts, ids, &request, behavior);
                let sovereign: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                let result = execute_coordinator_fee_policy_sell_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&request),
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                );
                let expected = match behavior {
                    SellCpiBehavior::FailBefore | SellCpiBehavior::FailAfter => {
                        RuntimeError::Program(ProgramError::Custom(4321))
                    }
                    SellCpiBehavior::EventFail => RuntimeError::Program(ProgramError::Custom(6789)),
                    SellCpiBehavior::RetainStale
                    | SellCpiBehavior::SilentWrite
                    | SellCpiBehavior::WrongProducer => {
                        RuntimeError::Return(ReturnError::ProgramMismatch)
                    }
                    SellCpiBehavior::ReturnByte(_) => {
                        RuntimeError::Return(ReturnError::SnapshotMismatch)
                    }
                    _ => RuntimeError::AccountRelationship,
                };
                assert_eq!(result.err(), Some(expected.into()), "{behavior:?}");
                let after: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                let event_reached = matches!(
                    behavior,
                    SellCpiBehavior::EventFail | SellCpiBehavior::EventDrift(_)
                );
                assert_eq!(
                    after.event_sequence,
                    sovereign.event_sequence + u64::from(event_reached)
                );
                assert_eq!(backend.events.len(), usize::from(event_reached));
                assert_eq!(backend.calls.contains(&"event"), event_reached);
            });
        }
    }

    #[test]
    fn fee_policy_sell_completion_checks_context_sysvars_and_sequence_before_engine_cpi() {
        with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(0, 0, 0);
            let data = sell_cpi_data(&request);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                execute_coordinator_fee_policy_sell(&ids.engine, ids, &accounts, &data).err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                execute_coordinator_fee_policy_sell_with(
                    &ids.engine,
                    ids,
                    &accounts,
                    &data,
                    || panic!("Wrong context must precede sysvars"),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                execute_coordinator_fee_policy_sell_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
            let old: SovereignV2 =
                decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator).unwrap();
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = u64::MAX
            });
            assert_eq!(
                execute_coordinator_fee_policy_sell_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data,
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                )
                .err(),
                Some(
                    RuntimeError::Coordinator(
                        sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow
                    )
                    .into()
                )
            );
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = old.event_sequence
            });
            assert!(backend.calls.is_empty());
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = u64::MAX - 1
            });
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let event = execute_coordinator_fee_policy_sell_with(
                &ids.coordinator,
                ids,
                &accounts,
                &data,
                || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                &mut backend,
            )
            .unwrap();
            assert_eq!(event.header.sequence, u64::MAX);
            backend.calls.clear();
            assert_eq!(
                execute_coordinator_fee_policy_sell_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data,
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                )
                .err(),
                Some(
                    RuntimeError::Coordinator(
                        sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow
                    )
                    .into()
                )
            );
            assert!(backend.calls.is_empty());
        });
    }

    #[test]
    fn fee_policy_sell_completion_rechecks_receipt_and_write_borrow_before_emission() {
        for variant in 0..17 {
            with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
                let mut accounts = sell_cpi_accounts(original);
                let request = sell_quote_request(0, 0, 0);
                let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
                let invoked = invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&request),
                    &mut backend,
                )
                .unwrap();
                match variant {
                    1 => {
                        accounts.pop();
                    }
                    3..=16 => **accounts[variant - 3].try_borrow_mut_lamports().unwrap() += 1,
                    _ => (),
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let held = if variant == 2 {
                    Some(accounts[2].try_borrow_data().unwrap())
                } else {
                    None
                };
                let result = complete_fee_policy_sell_event(
                    if variant == 0 {
                        &ids.engine
                    } else {
                        &ids.coordinator
                    },
                    &accounts,
                    invoked,
                    &buy_event_clock(),
                    |_, _, _| {
                        panic!("Invalid receipt or held write borrow must prevent event emission")
                    },
                );
                assert!(result.is_err(), "variant {variant}");
                if variant == 2 {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                }
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_completion_rechecks_every_account_after_event_cpi() {
        for index in 0..14 {
            with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
                let accounts = sell_cpi_accounts(original);
                let request = sell_quote_request(0, 0, 0);
                let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
                let invoked = invoke_sell_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&request),
                    &mut backend,
                )
                .unwrap();
                let before: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                let mut event_calls = 0;
                let result = complete_fee_policy_sell_event(
                    &ids.coordinator,
                    &accounts,
                    invoked,
                    &buy_event_clock(),
                    |instruction, infos, seeds| {
                        crate::cpi::CpiBackend::invoke_signed(
                            &mut backend,
                            instruction,
                            infos,
                            seeds,
                        )
                        .map_err(RuntimeError::Program)?;
                        event_calls += 1;
                        if index == 2 {
                            update::<SovereignV2>(&accounts[2], |sovereign| {
                                sovereign.event_sequence += 1
                            });
                        } else {
                            **accounts[index].try_borrow_mut_lamports().unwrap() += 1;
                        }
                        Ok(())
                    },
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::AccountRelationship.into()),
                    "role {index}"
                );
                assert_eq!(event_calls, 1);
                assert_eq!(backend.events.len(), 1);
                let after: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                assert_eq!(
                    after.event_sequence,
                    before.event_sequence + 1 + u64::from(index == 2)
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_completion_event_receiver_requires_canonical_signer_and_draft_frame() {
        with_coordinator_fee_policy_sell_accounts(false, false, |original, ids| {
            let accounts = sell_cpi_accounts(original);
            let request = sell_quote_request(0, 0, 0);
            let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
            let event = execute_coordinator_fee_policy_sell_with(
                &ids.coordinator,
                ids,
                &accounts,
                &sell_cpi_data(&request),
                || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                &mut backend,
            )
            .unwrap();
            let data = event.encode_cpi().unwrap();
            let mut authority = accounts[10].clone();
            authority.is_signer = true;
            assert_eq!(
                process_fee_policy_sell_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &data
                ),
                Ok(())
            );
            assert_eq!(
                process_fee_policy_sell_event_cpi(
                    &ids.engine,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &data
                ),
                Err(RuntimeError::WrongProgram)
            );
            assert!(process_fee_policy_sell_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                &[],
                &data
            )
            .is_err());
            assert!(process_fee_policy_sell_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                &[authority.clone(), authority.clone()],
                &data
            )
            .is_err());
            for variant in 0..4 {
                let mut changed = authority.clone();
                match variant {
                    0 => changed.is_signer = false,
                    1 => changed.is_writable = true,
                    2 => changed.executable = true,
                    _ => changed.key = &WRONG,
                }
                assert!(process_fee_policy_sell_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    &[changed],
                    &data
                )
                .is_err());
            }
            for offset in [0, 8, 16, 302] {
                let mut changed = data.clone();
                changed[offset] ^= 1;
                assert!(process_fee_policy_sell_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &changed
                )
                .is_err());
            }
            let mut trailing = data.clone();
            trailing.push(0);
            for changed in [
                &data[..data.len() - 1],
                trailing.as_slice(),
                backend.success_return.as_slice(),
            ] {
                assert!(process_fee_policy_sell_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    changed
                )
                .is_err());
            }
            assert!(process_fee_policy_buy_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                core::slice::from_ref(&authority),
                &data
            )
            .is_err());
        });
    }

    fn engine_sell_entry_accounts<'info>(
        accounts: &[AccountInfo<'info>],
    ) -> Vec<AccountInfo<'info>> {
        let mut engine: Vec<_> = [2, 3, 0, 9, 4, 5, 12, 13, 1, 10, 11]
            .iter()
            .map(|index| accounts[*index].clone())
            .collect();
        engine[0].is_signer = true;
        engine[0].is_writable = false;
        engine
    }

    fn reject_engine_sell_entry(
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
    ) -> FeePolicyPricingError {
        match execute_engine_fee_policy_sell_with(
            executing_program,
            ids,
            accounts,
            data,
            (|| Ok(solana_sysvar::rent::Rent::default()), || Ok(41)),
            |_, _, _| panic!("Invalid Engine sell entry must not transfer assets"),
            |_| panic!("Invalid Engine sell entry must not publish a return"),
        ) {
            Err(error) => error,
            Ok(_) => panic!("Invalid Engine sell entry must fail"),
        }
    }

    #[test]
    fn fee_policy_sell_entry_decodes_settles_and_publishes_after_releasing_account_borrows() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for (gross_limit, page_count) in [(120, 1), (120, 2), (1000, 2)] {
                with_coordinator_fee_policy_sell_accounts(
                    token_2022,
                    fee_config,
                    |original, ids| {
                        if zero_fee {
                            install_quote_transfer_fee(original, 0, 0);
                        }
                        let mut accounts = engine_sell_entry_accounts(original);
                        accounts.truncate(9 + page_count);
                        accounts[6].key = &WRONG;
                        accounts[2].owner = &WRONG;
                        let mut request = if fee_config {
                            sell_quote_request(
                                41,
                                if zero_fee { 0 } else { 250 },
                                if zero_fee { 0 } else { 7 },
                            )
                        } else {
                            sell_quote_request(0, 0, 0)
                        };
                        request.token_input = gross_limit;
                        let prepared = prepare_fee_policy_sell_execution_with(
                            engine_fee_policy_sell_accounts(&accounts).unwrap(),
                            &accounts[9..],
                            ids,
                            &request,
                            || Ok(solana_sysvar::rent::Rent::default()),
                            || Ok(41),
                        )
                        .unwrap();
                        let tokens = prepared.sell.quote().tokens();
                        let calls = core::cell::RefCell::new(Vec::new());
                        let mut rent_reads = 0;
                        let mut epoch_reads = 0;
                        let sovereign = bytes(&accounts[0]);
                        let settled = execute_engine_fee_policy_sell_with(
                            &ids.engine,
                            ids,
                            &accounts,
                            &request.engine_instruction().encode().unwrap(),
                            (
                                || {
                                    rent_reads += 1;
                                    Ok(solana_sysvar::rent::Rent::default())
                                },
                                || {
                                    epoch_reads += 1;
                                    Ok(41)
                                },
                            ),
                            |instruction, forwarded, seeds| {
                                calls.borrow_mut().push("tokens");
                                assert_eq!(instruction.program_id, *accounts[7].key);
                                assert!(seeds.is_empty());
                                simulate_buy_token_transfer(forwarded, tokens)
                            },
                            |data| {
                                calls.borrow_mut().push("publish");
                                assert_eq!(data, prepared.return_data);
                                for account in &accounts {
                                    drop(account.try_borrow_mut_data().unwrap());
                                    drop(account.try_borrow_mut_lamports().unwrap());
                                }
                            },
                        )
                        .unwrap();
                        assert_eq!(settled.return_data(), prepared.return_data);
                        assert_eq!(*calls.borrow(), ["tokens", "publish"]);
                        assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                        assert_eq!(bytes(&accounts[0]), sovereign);
                    },
                );
            }
        }
    }

    #[test]
    fn fee_policy_sell_entry_rejects_wrong_context_dialects_lengths_and_account_roles() {
        with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
            let accounts = engine_sell_entry_accounts(original);
            let request = sell_quote_request(41, 250, 7);
            let data = request.engine_instruction().encode().unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                reject_engine_sell_entry(&ids.coordinator, ids, &accounts, &data),
                RuntimeError::WrongProgram.into()
            );
            assert_eq!(
                execute_engine_fee_policy_sell(&ids.coordinator, ids, &accounts, &data).err(),
                Some(RuntimeError::WrongProgram.into())
            );
            for length in 0..data.len() {
                assert_eq!(
                    reject_engine_sell_entry(&ids.engine, ids, &accounts, &data[..length]),
                    RuntimeError::Abi(AbiError::LengthMismatch).into()
                );
            }
            let mut trailing = data.clone();
            trailing.push(0);
            let frozen = sovereign_protocol_abi::instructions::EngineInstruction::Sell {
                token_input: request.token_input,
                min_gor_out: request.min_gor_out,
                effective_fee_bps: 10,
                transfer_fee_quote: request.transfer_fee,
            }
            .encode()
            .unwrap();
            let sovereign: SovereignV2 =
                decode_runtime_account(&accounts[0], accounts[0].key, &ids.coordinator).unwrap();
            let update = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: request.expected_revision,
                policy: sovereign.fee_policy,
            }
            .encode()
            .unwrap();
            let buy = receipt_request(41, 250, 7)
                .engine_instruction()
                .encode()
                .unwrap();
            for invalid in [trailing, frozen, update, buy, sell_cpi_data(&request)] {
                reject_engine_sell_entry(&ids.engine, ids, &accounts, &invalid);
            }
            for offset in 0..8 {
                let mut changed = data.clone();
                changed[offset] ^= 1;
                assert_eq!(
                    reject_engine_sell_entry(&ids.engine, ids, &accounts, &changed),
                    RuntimeError::Abi(AbiError::DiscriminatorMismatch).into()
                );
            }
            for length in 0..9 {
                assert_eq!(
                    reject_engine_sell_entry(&ids.engine, ids, &accounts[..length], &data),
                    RuntimeError::Metas(MetaError::AccountCount).into()
                );
            }
            let mut extra = accounts[..9].to_vec();
            extra.extend(core::iter::repeat_n(accounts[9].clone(), 50));
            assert_eq!(
                reject_engine_sell_entry(&ids.engine, ids, &extra, &data),
                RuntimeError::Metas(MetaError::AccountCount).into()
            );
            for index in 0..accounts.len() {
                for mutation in 0..5 {
                    if (mutation == 0 && index == 6) || (mutation == 4 && matches!(index, 2 | 7)) {
                        continue;
                    }
                    let mut changed = accounts.clone();
                    match mutation {
                        0 => changed[index].key = &WRONG,
                        1 => changed[index].is_signer = !changed[index].is_signer,
                        2 => changed[index].is_writable = !changed[index].is_writable,
                        3 => changed[index].executable = !changed[index].executable,
                        _ => changed[index].owner = &WRONG,
                    }
                    reject_engine_sell_entry(&ids.engine, ids, &changed, &data);
                }
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed[other] = changed[index].clone();
                    reject_engine_sell_entry(&ids.engine, ids, &changed, &data);
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    reject_engine_sell_entry(&ids.engine, ids, &changed, &data);
                }
            }
            for count in [0, 1] {
                reject_engine_sell_entry(&ids.engine, ids, &accounts[..9 + count], &data);
            }
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_sell_entry_reauthenticates_limits_state_and_source_before_transfer() {
        with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
            let accounts = engine_sell_entry_accounts(original);
            let request = sell_quote_request(41, 250, 7);
            let data = request.engine_instruction().encode().unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for variant in 0..9 {
                let mut changed = request;
                match variant {
                    0 => changed.expected_revision += 1,
                    1 => changed.token_input = 0,
                    2 => changed.token_input = 1,
                    3 => changed.min_gor_out = 0,
                    4 => changed.min_gor_out = u64::MAX,
                    5 => changed.max_swap_fee_bps = 0,
                    6 => changed.transfer_fee.epoch += 1,
                    7 => changed.transfer_fee.basis_points += 1,
                    _ => changed.transfer_fee.maximum_fee += 1,
                }
                reject_engine_sell_entry(
                    &ids.engine,
                    ids,
                    &accounts,
                    &changed.engine_instruction().encode().unwrap(),
                );
            }
            for variant in 0..10 {
                match variant {
                    0 => update::<ProtocolState>(&accounts[8], |protocol| {
                        protocol.globally_paused = true
                    }),
                    1 => update::<SovereignV2>(&accounts[0], |sovereign| {
                        sovereign.lifecycle = Lifecycle::Paused
                    }),
                    2 => update::<EnginePoolV2>(&accounts[1], |pool| {
                        pool.pool_state = EngineState::Paused
                    }),
                    3 => {
                        update::<SovereignV2>(&accounts[0], |sovereign| {
                            sovereign.trading_mode =
                                sovereign_protocol_abi::accounts::TradingMode::Restricted
                        });
                        update::<ProtocolState>(&accounts[8], |protocol| {
                            protocol.authorized_trader = WRONG.to_bytes()
                        });
                    }
                    4 => {
                        update::<GorVault>(&accounts[4], |vault| vault.accounted_principal_gor += 1)
                    }
                    5 => update::<EnginePoolV2>(&accounts[1], |pool| pool.fee_policy.revision += 1),
                    6 => update::<SovereignV2>(&accounts[0], |sovereign| {
                        sovereign.event_sequence = u64::MAX
                    }),
                    7 => update_destination(&accounts[6], |source| source.owner = WRONG),
                    8 => update_destination(&accounts[6], |source| source.amount = 0),
                    _ => {
                        update::<SovereignV2>(&accounts[0], |sovereign| {
                            sovereign.trading_mode =
                                sovereign_protocol_abi::accounts::TradingMode::Public
                        });
                        update::<ProtocolState>(&accounts[8], |protocol| {
                            protocol.authorized_trader = [0; 32]
                        });
                    }
                }
                let changed: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                reject_engine_sell_entry(&ids.engine, ids, &accounts, &data);
                assert_eq!(
                    changed,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                for index in [0, 1, 4, 6, 8] {
                    accounts[index]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&before[index].0);
                }
            }
            for account in &accounts {
                if !account.executable {
                    let held = account.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        reject_engine_sell_entry(&ids.engine, ids, &accounts, &data),
                        RuntimeError::Program(ProgramError::AccountBorrowFailed).into()
                    );
                    drop(held);
                }
                let held = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    reject_engine_sell_entry(&ids.engine, ids, &accounts, &data),
                    RuntimeError::Program(ProgramError::AccountBorrowFailed).into()
                );
                drop(held);
            }
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_sell_entry_never_publishes_after_sysvar_transfer_payout_or_commit_failure() {
        for variant in 0..8 {
            with_coordinator_fee_policy_sell_accounts(true, true, |original, ids| {
                let accounts = engine_sell_entry_accounts(original);
                let request = sell_quote_request(41, 250, 7);
                let prepared = prepare_fee_policy_sell_execution_with(
                    engine_fee_policy_sell_accounts(&accounts).unwrap(),
                    &accounts[9..],
                    ids,
                    &request,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    || Ok(41),
                )
                .unwrap();
                let tokens = prepared.sell.quote().tokens();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let mut held_data = None;
                let mut held_lamports = None;
                let mut calls = 0;
                let result = execute_engine_fee_policy_sell_with(
                    &ids.engine,
                    ids,
                    &accounts,
                    &request.engine_instruction().encode().unwrap(),
                    (
                        || {
                            if variant == 0 {
                                Err(RuntimeError::Program(ProgramError::Custom(4321)))
                            } else {
                                Ok(solana_sysvar::rent::Rent::default())
                            }
                        },
                        || {
                            if variant == 1 {
                                Err(RuntimeError::Program(ProgramError::Custom(4321)))
                            } else {
                                Ok(41)
                            }
                        },
                    ),
                    |_, forwarded, _| {
                        calls += 1;
                        if variant == 2 {
                            return Err(ProgramError::Custom(4321));
                        }
                        if variant == 4 {
                            return Ok(());
                        }
                        simulate_buy_token_transfer(forwarded, tokens)?;
                        match variant {
                            3 => return Err(ProgramError::Custom(4321)),
                            5 => accounts[8].try_borrow_mut_data().unwrap()[0] ^= 1,
                            6 => held_lamports = Some(accounts[2].try_borrow_lamports().unwrap()),
                            7 => held_data = Some(accounts[1].try_borrow_data().unwrap()),
                            _ => (),
                        }
                        Ok(())
                    },
                    |_| panic!("Failed Engine sell execution must not publish"),
                );
                let expected = match variant {
                    0..=3 => RuntimeError::Program(ProgramError::Custom(4321)),
                    4 | 5 => RuntimeError::AccountRelationship,
                    _ => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                };
                assert_eq!(result.err(), Some(expected.into()), "variant {variant}");
                drop(held_data);
                drop(held_lamports);
                assert_eq!(calls, usize::from(variant >= 2));
                for index in [0, 1, 4, 9, 10] {
                    assert_eq!(bytes(&accounts[index]), before[index].0);
                }
                let paid = if variant == 7 {
                    prepared.returned.sell.net_gor_received
                } else {
                    0
                };
                assert_eq!(accounts[2].lamports(), before[2].1 + paid);
                assert_eq!(accounts[4].lamports(), before[4].1 - paid);
                let transferred = matches!(variant, 3 | 5 | 6 | 7);
                assert_eq!(bytes(&accounts[5]) != before[5].0, transferred);
                assert_eq!(bytes(&accounts[6]) != before[6].0, transferred);
                if variant <= 2 || variant == 4 {
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                }
            });
        }
    }

    fn prepare_fee_policy_sell_coordinator_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicySellQuoteRequest,
    ) -> Result<PreparedFeePolicySell, FeePolicyPricingError> {
        prepare_coordinator_fee_policy_sell_with(
            sell_transfer_accounts(accounts),
            &accounts[10..12],
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
        )
    }

    fn execute_fee_policy_sell_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicySellQuoteRequest,
    ) -> Result<SettledFeePolicySell, FeePolicyPricingError> {
        let mut infos = accounts.to_vec();
        infos[2].is_signer = true;
        infos[2].is_writable = false;
        let quoted = prepare_sell_fixture(&infos, &infos[10..12], ids, request)?;
        settle_sell_fixture(&infos, &infos[10..12], ids, request, |_, forwarded, _| {
            simulate_buy_token_transfer(forwarded, quoted.quote().tokens())
        })
    }

    #[test]
    fn fee_policy_sell_reconciliation_matches_real_settlement_without_coordinator_writes() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for gross_limit in [120, 1000] {
                with_coordinator_fee_policy_sell_accounts(
                    token_2022,
                    fee_config,
                    |accounts, ids| {
                        if zero_fee {
                            install_quote_transfer_fee(accounts, 0, 0);
                        }
                        let mut request = if fee_config {
                            sell_quote_request(
                                41,
                                if zero_fee { 0 } else { 250 },
                                if zero_fee { 0 } else { 7 },
                            )
                        } else {
                            sell_quote_request(0, 0, 0)
                        };
                        request.token_input = gross_limit;
                        let before: Vec<_> = accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect();
                        let mut rent_reads = 0;
                        let mut epoch_reads = 0;
                        let prepared = prepare_coordinator_fee_policy_sell_with(
                            sell_transfer_accounts(accounts),
                            &accounts[10..12],
                            ids,
                            &request,
                            || {
                                rent_reads += 1;
                                Ok(solana_sysvar::rent::Rent::default())
                            },
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                        )
                        .unwrap();
                        assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                        assert_eq!(
                            before,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .collect::<Vec<_>>()
                        );
                        let expected = prepared.expected_return().clone();
                        let settled =
                            execute_fee_policy_sell_fixture(accounts, ids, &request).unwrap();
                        let after: Vec<_> = accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect();
                        let verified = prepared
                            .reconcile(
                                &ids.coordinator,
                                sell_transfer_accounts(accounts),
                                &accounts[10..12],
                                Some(RuntimeReturn {
                                    program: &ids.engine.to_bytes(),
                                    data: settled.return_data(),
                                }),
                            )
                            .unwrap();
                        assert_eq!(verified.returned(), &expected);
                        assert_eq!(verified.returned(), settled.returned());
                        verified
                            .verify_current_accounts(
                                &ids.coordinator,
                                sell_transfer_accounts(accounts),
                                &accounts[10..12],
                            )
                            .unwrap();
                        assert_eq!(
                            verified.verify_current_accounts(
                                &ids.engine,
                                sell_transfer_accounts(accounts),
                                &accounts[10..12]
                            ),
                            Err(RuntimeError::WrongProgram.into())
                        );
                        assert_eq!(
                            after,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .collect::<Vec<_>>()
                        );
                        assert_eq!(bytes(&accounts[2]), before[2].0);
                        assert!(!accounts[2].is_signer);
                        for account in accounts {
                            drop(account.try_borrow_mut_data().unwrap());
                            drop(account.try_borrow_mut_lamports().unwrap());
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn fee_policy_sell_reconciliation_rejects_return_without_complete_account_changes() {
        for mutation in 0..3 {
            with_coordinator_fee_policy_sell_accounts(false, false, |accounts, ids| {
                let request = sell_quote_request(0, 0, 0);
                let prepared =
                    prepare_fee_policy_sell_coordinator_fixture(accounts, ids, &request).unwrap();
                let data = sovereign_protocol_abi::return_data::encode_engine_return(
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes(),
                    prepared.expected_return(),
                )
                .unwrap();
                if mutation > 0 {
                    accounts[3].try_borrow_mut_data().unwrap().copy_from_slice(
                        prepared.expected_accounts[2].state.data.as_ref().unwrap(),
                    );
                }
                if mutation == 2 {
                    for (role, index) in [(3, 4), (9, 10), (10, 11)] {
                        accounts[index]
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(
                                prepared.expected_accounts[role]
                                    .state
                                    .data
                                    .as_ref()
                                    .unwrap(),
                            );
                    }
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    prepared
                        .reconcile(
                            &ids.coordinator,
                            sell_transfer_accounts(accounts),
                            &accounts[10..12],
                            Some(RuntimeReturn {
                                program: &ids.engine.to_bytes(),
                                data: &data,
                            })
                        )
                        .err(),
                    Some(RuntimeError::AccountRelationship.into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_reconciliation_rejects_every_changed_return_payload_byte() {
        let mut semantic_failures = 0;
        for offset in 76..379 {
            with_coordinator_fee_policy_sell_accounts(true, true, |accounts, ids| {
                let request = sell_quote_request(41, 250, 7);
                let prepared =
                    prepare_fee_policy_sell_coordinator_fixture(accounts, ids, &request).unwrap();
                let settled = execute_fee_policy_sell_fixture(accounts, ids, &request).unwrap();
                let mut changed = settled.return_data().to_vec();
                changed[offset] ^= 1;
                let result = prepared.reconcile(
                    &ids.coordinator,
                    sell_transfer_accounts(accounts),
                    &accounts[10..12],
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: &changed,
                    }),
                );
                match result {
                    Err(FeePolicyPricingError::Runtime(RuntimeError::Return(
                        ReturnError::SnapshotMismatch,
                    ))) => semantic_failures += 1,
                    Err(FeePolicyPricingError::Runtime(RuntimeError::Return(
                        ReturnError::InvalidEncoding,
                    ))) => (),
                    _ => panic!("Unexpected reconciliation outcome for byte {offset}"),
                }
            });
        }
        assert!(semantic_failures > 200);
    }

    #[test]
    fn fee_policy_sell_reconciliation_binds_producer_frame_context_and_page_list() {
        for failure in 0..14 {
            with_coordinator_fee_policy_sell_accounts(false, false, |accounts, ids| {
                let request = sell_quote_request(0, 0, 0);
                let prepared =
                    prepare_fee_policy_sell_coordinator_fixture(accounts, ids, &request).unwrap();
                let settled = execute_fee_policy_sell_fixture(accounts, ids, &request).unwrap();
                let mut data = settled.return_data().to_vec();
                let expected = match failure {
                    0 => RuntimeError::Return(ReturnError::Missing),
                    1 => RuntimeError::Return(ReturnError::ProgramMismatch),
                    2 => {
                        data.pop();
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    3 => {
                        data.push(0);
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    4 => {
                        data[0] ^= 1;
                        RuntimeError::Return(ReturnError::MagicMismatch)
                    }
                    5 => {
                        data[8] = 1;
                        RuntimeError::Return(ReturnError::VersionMismatch)
                    }
                    6 => {
                        data[9] = 14;
                        RuntimeError::Return(ReturnError::OperationMismatch)
                    }
                    7 => {
                        data[10] ^= 1;
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    8 => {
                        data[12] ^= 1;
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    9 => {
                        data[44] ^= 1;
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    10 => RuntimeError::WrongProgram,
                    11 => RuntimeError::Metas(MetaError::AccountCount),
                    12 => RuntimeError::AccountRelationship,
                    _ => RuntimeError::Program(ProgramError::AccountBorrowFailed),
                };
                let producer = if failure == 1 {
                    WRONG.to_bytes()
                } else {
                    ids.engine.to_bytes()
                };
                let returned = if failure == 0 {
                    None
                } else {
                    Some(RuntimeReturn {
                        program: &producer,
                        data: &data,
                    })
                };
                let reversed = [accounts[11].clone(), accounts[10].clone()];
                let pages = match failure {
                    11 => &accounts[10..10],
                    12 => &reversed,
                    _ => &accounts[10..12],
                };
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let held = if failure == 13 {
                    Some(accounts[3].try_borrow_mut_data().unwrap())
                } else {
                    None
                };
                assert_eq!(
                    prepared
                        .reconcile(
                            if failure == 10 {
                                &ids.engine
                            } else {
                                &ids.coordinator
                            },
                            sell_transfer_accounts(accounts),
                            pages,
                            returned
                        )
                        .err(),
                    Some(expected.into())
                );
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_sell_reconciliation_and_recheck_reject_changed_protected_accounts() {
        for index in [0, 1, 2, 3, 4, 5, 9, 10, 11, 12, 13] {
            for mutation in 0..7 {
                with_coordinator_fee_policy_sell_accounts(false, false, |accounts, ids| {
                    let mut infos = accounts.to_vec();
                    let request = sell_quote_request(0, 0, 0);
                    let immediate =
                        prepare_fee_policy_sell_coordinator_fixture(&infos, ids, &request).unwrap();
                    let delayed =
                        prepare_fee_policy_sell_coordinator_fixture(&infos, ids, &request).unwrap();
                    let settled = execute_fee_policy_sell_fixture(&infos, ids, &request).unwrap();
                    let verified = immediate
                        .reconcile(
                            &ids.coordinator,
                            sell_transfer_accounts(&infos),
                            &infos[10..12],
                            Some(RuntimeReturn {
                                program: &ids.engine.to_bytes(),
                                data: settled.return_data(),
                            }),
                        )
                        .unwrap();
                    match mutation {
                        0 => **infos[index].try_borrow_mut_lamports().unwrap() += 1,
                        1 => {
                            let owner = if infos[index].owner == &ids.engine {
                                ids.coordinator
                            } else {
                                ids.engine
                            };
                            infos[index].assign(&owner);
                        }
                        2 => {
                            let mut data = infos[index].try_borrow_mut_data().unwrap();
                            if let Some(first) = data.first_mut() {
                                *first ^= 1;
                            } else {
                                **infos[index].try_borrow_mut_lamports().unwrap() += 1;
                            }
                        }
                        3 => infos[index].key = infos[if index == 0 { 1 } else { 0 }].key,
                        4 => infos[index].is_signer = !infos[index].is_signer,
                        5 => infos[index].is_writable = !infos[index].is_writable,
                        _ => infos[index].executable = !infos[index].executable,
                    }
                    let before: Vec<_> = infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    assert_eq!(
                        delayed
                            .reconcile(
                                &ids.coordinator,
                                sell_transfer_accounts(&infos),
                                &infos[10..12],
                                Some(RuntimeReturn {
                                    program: &ids.engine.to_bytes(),
                                    data: settled.return_data(),
                                })
                            )
                            .err(),
                        Some(RuntimeError::AccountRelationship.into())
                    );
                    assert_eq!(
                        verified.verify_current_accounts(
                            &ids.coordinator,
                            sell_transfer_accounts(&infos),
                            &infos[10..12]
                        ),
                        Err(RuntimeError::AccountRelationship.into())
                    );
                    assert_eq!(
                        before,
                        infos
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_sell_reconciliation_preparation_reloads_authority_state_and_sysvars() {
        for mutation in 0..12 {
            with_coordinator_fee_policy_sell_accounts(true, true, |accounts, ids| {
                let mut infos = accounts.to_vec();
                let mut request = sell_quote_request(41, 250, 7);
                match mutation {
                    0 => infos[2].is_signer = true,
                    1 => infos[2].is_writable = false,
                    2 => infos[0].is_signer = false,
                    3 => request.expected_revision += 1,
                    4 => request.transfer_fee.epoch = 42,
                    5 => request.min_gor_out = u64::MAX,
                    6 => request.max_swap_fee_bps = 0,
                    7 => update::<ProtocolState>(&infos[1], |protocol| {
                        protocol.globally_paused = true
                    }),
                    8 => update::<ProtocolState>(&infos[1], |protocol| {
                        protocol.authorized_trader = WRONG.to_bytes()
                    }),
                    9 => update::<SovereignV2>(&infos[2], |sovereign| {
                        sovereign.event_sequence = u64::MAX
                    }),
                    10 => update_destination(&infos[12], |source| source.owner = WRONG),
                    _ => update::<EnginePoolV2>(&infos[3], |pool| pool.fee_policy.revision += 1),
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert!(
                    prepare_fee_policy_sell_coordinator_fixture(&infos, ids, &request).is_err()
                );
                assert_eq!(
                    prepare_coordinator_fee_policy_sell(
                        &ids.engine,
                        sell_transfer_accounts(&infos),
                        &infos[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
        with_coordinator_fee_policy_sell_accounts(true, true, |accounts, ids| {
            let request = sell_quote_request(41, 250, 7);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for fail_rent in [false, true] {
                assert_eq!(
                    prepare_coordinator_fee_policy_sell_with(
                        sell_transfer_accounts(accounts),
                        &accounts[10..12],
                        ids,
                        &request,
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        }
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
            }
            let held = accounts[12].try_borrow_mut_data().unwrap();
            assert_eq!(
                prepare_fee_policy_sell_coordinator_fixture(accounts, ids, &request).err(),
                Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(held);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    fn sell_quote_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        request: &FeePolicySellQuoteRequest,
        epoch: u64,
    ) -> Result<FeePolicySellQuote, FeePolicyPricingError> {
        quote_fee_policy_sell_with(
            pricing_accounts(accounts),
            pages,
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(epoch),
        )
    }

    #[test]
    fn fee_policy_sell_quote_inverts_exact_credit_and_leaves_unused_input_read_only() {
        use spl_token_2022::extension::transfer_fee::TransferFee;
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(token_2022, fee_config, |accounts, engine, coordinator| {
                with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                    update::<ProtocolState>(&accounts[1], |protocol| {
                        protocol.max_swap_fee_bps = 2000
                    });
                    if fee_config {
                        install_quote_transfer_fee(accounts, 250, 7);
                    }
                    let schedule = TransferFee {
                        epoch: 0.into(),
                        transfer_fee_basis_points: 250.into(),
                        maximum_fee: 7.into(),
                    };
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .chain(
                            pages
                                .iter()
                                .map(|account| (bytes(account), account.lamports())),
                        )
                        .collect();
                    for input in [100, 208, 1000, u64::MAX] {
                        let mut request = if fee_config {
                            sell_quote_request(41, 250, 7)
                        } else {
                            sell_quote_request(0, 0, 0)
                        };
                        request.token_input = input;
                        let mut rent_reads = 0;
                        let mut epoch_reads = 0;
                        let quote = quote_fee_policy_sell_with(
                            pricing_accounts(accounts),
                            pages,
                            &crate::dispatch::ProgramIds {
                                engine: *engine,
                                coordinator: *coordinator,
                            },
                            &request,
                            || {
                                rent_reads += 1;
                                Ok(solana_sysvar::rent::Rent::default())
                            },
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                        )
                        .unwrap();
                        let maximum_net = input
                            - if fee_config {
                                schedule.calculate_fee(input).unwrap()
                            } else {
                                0
                            };
                        let expected = plan_sell_page_fixture(
                            accounts,
                            pages,
                            engine,
                            coordinator,
                            maximum_net,
                            2000,
                        )
                        .unwrap();
                        assert_eq!(quote.plan(), &expected);
                        let tokens = quote.tokens();
                        assert_eq!(tokens.net, expected.net_tokens);
                        assert_eq!(
                            tokens.withheld,
                            if fee_config {
                                schedule.calculate_fee(tokens.gross).unwrap()
                            } else {
                                0
                            }
                        );
                        assert_eq!(tokens.gross, tokens.net + tokens.withheld);
                        assert_eq!(quote.gross_tokens_untransferred(), input - tokens.gross);
                        assert!(tokens.gross <= input);
                        let previous_gross = tokens.gross - 1;
                        let previous_net = previous_gross
                            - if fee_config {
                                schedule.calculate_fee(previous_gross).unwrap()
                            } else {
                                0
                            };
                        assert!(previous_net < tokens.net);
                        assert_eq!(quote.policy_revision(), 7);
                        assert_eq!(quote.effective_swap_fee_bps(), 300);
                        assert_eq!(quote.transfer_fee(), request.transfer_fee);
                        assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                    }
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .chain(
                                pages
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports()))
                            )
                            .collect::<Vec<_>>()
                    );
                });
            });
        }
    }

    #[test]
    fn fee_policy_sell_quote_checks_minimum_and_requires_resolved_cursor() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 128, &[1, 0], |pages, _| {
                let mut request = sell_quote_request(0, 0, 0);
                assert_eq!(
                    sell_quote_fixture(accounts, &pages[..1], engine, coordinator, &request, 41),
                    Err(RuntimeError::SellCursorUnresolved.into())
                );
                request.token_input = 100;
                let partial =
                    sell_quote_fixture(accounts, &pages[..1], engine, coordinator, &request, 41)
                        .unwrap();
                assert_eq!(partial.plan().next_active_bin, Some(128));
                request.token_input = 1000;
                let full =
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                assert_eq!(full.plan().next_active_bin, Some(0));
                request.min_gor_out = full.plan().amounts.net_gor_output;
                assert!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).is_ok()
                );
                request.min_gor_out += 1;
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(RuntimeError::SellSlippageExceeded.into())
                );
                request.min_gor_out = 0;
                assert_eq!(
                    quote_fee_policy_sell_with(
                        pricing_accounts(accounts),
                        pages,
                        &crate::dispatch::ProgramIds {
                            engine: *engine,
                            coordinator: *coordinator
                        },
                        &request,
                        || panic!("Zero minimum must fail before rent"),
                        || panic!("Zero minimum must fail before clock")
                    ),
                    Err(RuntimeError::Program(ProgramError::InvalidArgument).into())
                );
            });
        });
    }

    #[test]
    fn fee_policy_sell_quote_validates_epoch_rollover_and_zero_rate_configuration() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                let request = sell_quote_request(41, 250, 7);
                let old =
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                for variant in 0..3 {
                    let mut changed = request;
                    match variant {
                        0 => changed.transfer_fee.epoch += 1,
                        1 => changed.transfer_fee.basis_points += 1,
                        _ => changed.transfer_fee.maximum_fee += 1,
                    }
                    assert_eq!(
                        sell_quote_fixture(accounts, pages, engine, coordinator, &changed, 41),
                        Err(RuntimeError::TransferFeeQuoteStale.into())
                    );
                }
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 42),
                    Err(RuntimeError::TransferFeeQuoteStale.into())
                );
                let new = sell_quote_fixture(
                    accounts,
                    pages,
                    engine,
                    coordinator,
                    &sell_quote_request(42, 1250, 19),
                    42,
                )
                .unwrap();
                assert_eq!(new.plan(), old.plan());
                assert!(new.tokens().gross > old.tokens().gross);
                assert_eq!(new.transfer_fee().epoch, 42);
                install_quote_transfer_fee(accounts, 0, 0);
                let zero = sell_quote_request(41, 0, 0);
                let mut epoch_reads = 0;
                let quote = quote_fee_policy_sell_with(
                    pricing_accounts(accounts),
                    pages,
                    &crate::dispatch::ProgramIds {
                        engine: *engine,
                        coordinator: *coordinator,
                    },
                    &zero,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    || {
                        epoch_reads += 1;
                        Ok(41)
                    },
                )
                .unwrap();
                assert_eq!(epoch_reads, 1);
                assert_eq!(quote.tokens().gross, quote.tokens().net);
                assert_eq!(quote.transfer_fee(), zero.transfer_fee);
                assert_eq!(
                    sell_quote_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        &sell_quote_request(0, 0, 0),
                        41
                    ),
                    Err(RuntimeError::TransferFeeQuoteStale.into())
                );
            });
        });
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                assert_eq!(
                    sell_quote_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        &sell_quote_request(41, 0, 0),
                        41
                    ),
                    Err(RuntimeError::TransferFeeQuoteStale.into())
                );
            });
        });
    }

    #[test]
    fn fee_policy_sell_quote_reloads_policy_revision_live_cap_and_trading_state() {
        with_update_accounts(|accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 2000);
                let mut request = sell_quote_request(0, 0, 0);
                let original =
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                assert_eq!(original.effective_swap_fee_bps(), 300);
                let pool_before = bytes(&accounts[3]);
                update::<ProtocolState>(&accounts[1], |protocol| protocol.max_swap_fee_bps = 100);
                request.max_swap_fee_bps = 100;
                let clamped =
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                assert_eq!(clamped.effective_swap_fee_bps(), 100);
                assert_eq!(clamped.tokens(), original.tokens());
                assert!(
                    clamped.plan().amounts.net_gor_output > original.plan().amounts.net_gor_output
                );
                assert_eq!(bytes(&accounts[3]), pool_before);
                request.max_swap_fee_bps = 99;
                assert!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).is_err()
                );
                request.max_swap_fee_bps = 2000;
                update::<SovereignV2>(&accounts[2], |state| state.fee_policy.revision += 1);
                update::<EnginePoolV2>(&accounts[3], |state| state.fee_policy.revision += 1);
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(FeePolicyPricingError::RevisionMismatch)
                );
                request.expected_revision = 8;
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41)
                        .unwrap()
                        .policy_revision(),
                    8
                );
                update::<ProtocolState>(&accounts[1], |protocol| protocol.globally_paused = true);
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(FeePolicyPricingError::TradingUnavailable)
                );
            });
        });
    }

    #[test]
    fn fee_policy_sell_quote_handles_fee_boundaries_no_fill_and_sysvar_failures() {
        use sovereign_engine_math::{fee_policy::FeePolicyError, MathError};
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 0, &[0], |pages, _| {
                let mint_before = bytes(&accounts[9]);
                install_quote_transfer_fee(accounts, 10_000, 7);
                assert_eq!(
                    sell_quote_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        &sell_quote_request(41, 10_000, 7),
                        41
                    ),
                    Err(RuntimeError::MintPolicy.into())
                );
                accounts[9]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&mint_before);
                install_quote_transfer_fee(accounts, 9_999, 7);
                let mut request = sell_quote_request(41, 9_999, 7);
                let quote =
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                assert_eq!(
                    quote.tokens(),
                    crate::transfer_fee::TokenTransferAmounts {
                        gross: 207,
                        withheld: 7,
                        net: 200
                    }
                );
                assert_eq!(quote.gross_tokens_untransferred(), 793);
                request.token_input = 7;
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                        MathError::SellNoFill
                    )))
                );
                install_quote_transfer_fee(accounts, 9_999, u64::MAX);
                let mut request = sell_quote_request(41, 9_999, u64::MAX);
                request.token_input = 9_999;
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                        MathError::SellNoFill
                    )))
                );
                install_quote_transfer_fee(accounts, 250, 7);
                let mut request = sell_quote_request(41, 250, 7);
                request.token_input = 0;
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(FeePolicyPricingError::Policy(FeePolicyError::Math(
                        MathError::SellNoFill
                    )))
                );
                request.token_input = 1000;
                let ids = crate::dispatch::ProgramIds {
                    engine: *engine,
                    coordinator: *coordinator,
                };
                let failure = RuntimeError::Program(ProgramError::UnsupportedSysvar);
                assert_eq!(
                    quote_fee_policy_sell_with(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        &request,
                        || Err(failure.clone()),
                        || panic!("Rent failure must precede epoch")
                    ),
                    Err(failure.clone().into())
                );
                assert_eq!(
                    quote_fee_policy_sell_with(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        &request,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        || Err(failure.clone())
                    ),
                    Err(failure.into())
                );
                let held = pages[0].try_borrow_mut_data().unwrap();
                assert_eq!(
                    sell_quote_fixture(accounts, pages, engine, coordinator, &request, 41),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
            });
        });
    }

    fn receipt_request(
        epoch: u64,
        basis_points: u16,
        maximum_fee: u64,
    ) -> FeePolicyBuyQuoteRequest {
        FeePolicyBuyQuoteRequest {
            expected_revision: 7,
            gor_input: 1_000_000_000_000,
            min_tokens_out: 1,
            max_swap_fee_bps: 2000,
            transfer_fee: sovereign_protocol_abi::instructions::TransferFeeQuote {
                epoch,
                basis_points,
                maximum_fee,
            },
        }
    }

    fn receipt_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        request: &FeePolicyBuyQuoteRequest,
        epoch: u64,
    ) -> Result<FeePolicyBuyQuote, FeePolicyPricingError> {
        quote_fee_policy_buy_with(
            pricing_accounts(accounts),
            pages,
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(epoch),
        )
    }

    #[test]
    fn fee_policy_receipt_quote_matches_gross_withheld_and_net_across_token_layouts() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                        if transfer_fee {
                            install_quote_transfer_fee(accounts, 250, 7);
                        }
                        let request = if transfer_fee {
                            receipt_request(41, 250, 7)
                        } else {
                            receipt_request(0, 0, 0)
                        };
                        let before: Vec<_> = accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .chain(
                                pages
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports())),
                            )
                            .collect();
                        let mut epoch_reads = 0;
                        let quote = quote_fee_policy_buy_with(
                            pricing_accounts(accounts),
                            pages,
                            &crate::dispatch::ProgramIds {
                                engine: *engine,
                                coordinator: *coordinator,
                            },
                            &request,
                            || Ok(solana_sysvar::rent::Rent::default()),
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                        )
                        .unwrap();
                        assert_eq!(epoch_reads, usize::from(transfer_fee));
                        let expected_plan =
                            plan_page_fixture(accounts, pages, engine, coordinator).unwrap();
                        let gross = expected_plan.buy.gross_tokens;
                        let withheld = if transfer_fee {
                            ((u128::from(gross) * 250).div_ceil(10_000) as u64).min(7)
                        } else {
                            0
                        };
                        assert_eq!(quote.plan(), &expected_plan);
                        assert_eq!(
                            quote.tokens(),
                            crate::transfer_fee::TokenTransferAmounts {
                                gross,
                                withheld,
                                net: gross - withheld
                            }
                        );
                        assert_eq!(quote.policy_revision(), 7);
                        assert_eq!(quote.transfer_fee(), request.transfer_fee);
                        assert_eq!(
                            before,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .chain(
                                    pages
                                        .iter()
                                        .map(|account| (bytes(account), account.lamports()))
                                )
                                .collect::<Vec<_>>()
                        );
                    });
                },
            );
        }
    }

    #[test]
    fn fee_policy_receipt_quote_applies_one_spl_fee_across_all_tiers_and_bins() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                let quote = receipt_fixture(
                    accounts,
                    pages,
                    engine,
                    coordinator,
                    &receipt_request(41, 250, 7),
                    41,
                )
                .unwrap();
                assert!(quote.plan().tiers.len() > 1);
                assert!(quote.plan().buy.changes.len() > 1);
                let incorrectly_split_fee: u64 = quote
                    .plan()
                    .tiers
                    .iter()
                    .map(|tier| {
                        ((u128::from(tier.gross_tokens) * 250).div_ceil(10_000) as u64).min(7)
                    })
                    .sum();
                assert_eq!(quote.tokens().withheld, 7);
                assert!(incorrectly_split_fee > quote.tokens().withheld);
                assert_eq!(
                    quote.plan().buy.amounts,
                    plan_page_fixture(accounts, pages, engine, coordinator)
                        .unwrap()
                        .buy
                        .amounts
                );
            });
        });
    }

    #[test]
    fn fee_policy_receipt_quote_authenticates_all_schedule_fields_and_epoch_rollover() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                for epoch in [0, 41, 42, 43] {
                    let request = if epoch < 42 {
                        receipt_request(epoch, 250, 7)
                    } else {
                        receipt_request(epoch, 1250, 19)
                    };
                    let quote =
                        receipt_fixture(accounts, pages, engine, coordinator, &request, epoch)
                            .unwrap();
                    assert_eq!(quote.transfer_fee(), request.transfer_fee);
                    assert_eq!(quote.tokens().withheld, request.transfer_fee.maximum_fee);
                    for mutation in 0..3 {
                        let mut stale = request;
                        match mutation {
                            0 => stale.transfer_fee.epoch += 1,
                            1 => stale.transfer_fee.basis_points += 1,
                            _ => stale.transfer_fee.maximum_fee += 1,
                        }
                        assert_eq!(
                            receipt_fixture(accounts, pages, engine, coordinator, &stale, epoch)
                                .err(),
                            Some(RuntimeError::TransferFeeQuoteStale.into())
                        );
                    }
                }
                assert_eq!(
                    receipt_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        &receipt_request(41, 250, 7),
                        42
                    )
                    .err(),
                    Some(RuntimeError::TransferFeeQuoteStale.into())
                );
            });
        });
    }

    #[test]
    fn fee_policy_receipt_quote_enforces_minimum_against_net_not_gross() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                let mut request = receipt_request(41, 250, 7);
                let quote =
                    receipt_fixture(accounts, pages, engine, coordinator, &request, 41).unwrap();
                request.min_tokens_out = quote.tokens().net;
                assert!(
                    receipt_fixture(accounts, pages, engine, coordinator, &request, 41).is_ok()
                );
                for minimum in [quote.tokens().net + 1, quote.tokens().gross, u64::MAX] {
                    request.min_tokens_out = minimum;
                    assert_eq!(
                        receipt_fixture(accounts, pages, engine, coordinator, &request, 41).err(),
                        Some(RuntimeError::BuySlippageExceeded.into())
                    );
                }
                request.min_tokens_out = 0;
                assert_eq!(
                    quote_fee_policy_buy_with(
                        pricing_accounts(accounts),
                        pages,
                        &crate::dispatch::ProgramIds {
                            engine: *engine,
                            coordinator: *coordinator
                        },
                        &request,
                        || panic!("Zero minimum must reject before rent"),
                        || panic!("Zero minimum must reject before epoch"),
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::InvalidArgument).into())
                );
                install_quote_transfer_fee(accounts, 9999, u64::MAX);
                request = receipt_request(41, 9999, u64::MAX);
                request.gor_input = 500;
                let plan = plan_fee_policy_buy_with_rent(
                    pricing_accounts(accounts),
                    pages,
                    &crate::dispatch::ProgramIds {
                        engine: *engine,
                        coordinator: *coordinator,
                    },
                    7,
                    500,
                    2000,
                    || Ok(solana_sysvar::rent::Rent::default()),
                )
                .unwrap();
                assert!((1..10_000).contains(&plan.buy.gross_tokens));
                assert_eq!(
                    receipt_fixture(accounts, pages, engine, coordinator, &request, 41).err(),
                    Some(RuntimeError::Math(sovereign_engine_math::MathError::BuyNoFill).into())
                );
            });
        });
    }

    #[test]
    fn fee_policy_receipt_quote_requires_zero_quote_when_no_transfer_fee_config_exists() {
        for token_2022 in [false, true] {
            with_update_token_accounts(token_2022, false, |accounts, engine, coordinator| {
                with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                    for mutation in 0..3 {
                        let mut request = receipt_request(0, 0, 0);
                        match mutation {
                            0 => request.transfer_fee.epoch = 42,
                            1 => request.transfer_fee.basis_points = 1,
                            _ => request.transfer_fee.maximum_fee = 1,
                        }
                        assert_eq!(
                            quote_fee_policy_buy_with(
                                pricing_accounts(accounts),
                                pages,
                                &crate::dispatch::ProgramIds {
                                    engine: *engine,
                                    coordinator: *coordinator
                                },
                                &request,
                                || Ok(solana_sysvar::rent::Rent::default()),
                                || panic!("Fee-free mint must not read epoch"),
                            )
                            .err(),
                            Some(RuntimeError::TransferFeeQuoteStale.into())
                        );
                    }
                });
            });
        }
    }

    #[test]
    fn fee_policy_receipt_quote_preserves_epoch_binding_for_zero_rate_configurations() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 0, 0);
                let quote = receipt_fixture(
                    accounts,
                    pages,
                    engine,
                    coordinator,
                    &receipt_request(41, 0, 0),
                    41,
                )
                .unwrap();
                assert_eq!(quote.tokens().gross, quote.tokens().net);
                assert_eq!(quote.tokens().withheld, 0);
                assert_eq!(quote.transfer_fee().epoch, 41);
                assert_eq!(
                    receipt_fixture(
                        accounts,
                        pages,
                        engine,
                        coordinator,
                        &receipt_request(0, 0, 0),
                        41
                    )
                    .err(),
                    Some(RuntimeError::TransferFeeQuoteStale.into())
                );
            });
        });
    }

    #[test]
    fn fee_policy_receipt_quote_propagates_freshness_account_and_sysvar_failures() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                let ids = crate::dispatch::ProgramIds {
                    engine: *engine,
                    coordinator: *coordinator,
                };
                let request = receipt_request(41, 250, 7);
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .chain(
                        pages
                            .iter()
                            .map(|account| (bytes(account), account.lamports())),
                    )
                    .collect();
                assert_eq!(
                    quote_fee_policy_buy_with(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        &request,
                        || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                        || panic!("Rent failure precedes epoch"),
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(
                    quote_fee_policy_buy_with(
                        pricing_accounts(accounts),
                        pages,
                        &ids,
                        &request,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                let mut stale = request;
                stale.expected_revision = 6;
                assert_eq!(
                    receipt_fixture(accounts, pages, engine, coordinator, &stale, 41).err(),
                    Some(FeePolicyPricingError::RevisionMismatch)
                );
                stale = request;
                stale.max_swap_fee_bps = 10;
                assert_eq!(
                    receipt_fixture(accounts, pages, engine, coordinator, &stale, 41).err(),
                    Some(FeePolicyPricingError::Policy(
                        sovereign_engine_math::fee_policy::FeePolicyError::TraderFeeExceeded
                    ))
                );
                assert!(receipt_fixture(accounts, &[], engine, coordinator, &request, 41).is_err());
                let held = accounts[9].try_borrow_mut_data().unwrap();
                assert_eq!(
                    receipt_fixture(accounts, pages, engine, coordinator, &request, 41).err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                let held = pages[1].try_borrow_mut_data().unwrap();
                assert_eq!(
                    receipt_fixture(accounts, pages, engine, coordinator, &request, 41).err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .chain(
                            pages
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                        )
                        .collect::<Vec<_>>()
                );
            });
        });
    }

    fn with_buy_token_accounts(
        token_2022: bool,
        transfer_fee: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &Pubkey, &Pubkey),
    ) {
        with_update_token_accounts(token_2022, transfer_fee, |accounts, engine, coordinator| {
            let mut infos = accounts[..10].to_vec();
            infos[5].is_writable = true;
            test(&infos, engine, coordinator);
        });
    }

    fn with_buy_destination(
        accounts: &[AccountInfo<'_>],
        associated: bool,
        test: impl FnOnce(&AccountInfo<'_>),
    ) {
        use solana_program_pack::Pack;
        let token_program = *accounts[5].owner;
        let mint = crate::mint::load_mint(&accounts[9], accounts[9].key, &token_program).unwrap();
        let key = if associated {
            Pubkey::new_from_array(
                sovereign_protocol_abi::pda::associated_token_address(
                    &accounts[0].key.to_bytes(),
                    &accounts[9].key.to_bytes(),
                    &token_program.to_bytes(),
                )
                .unwrap()
                .address,
            )
        } else {
            Pubkey::new_from_array([87; 32])
        };
        let mut base =
            spl_token_2022::state::Account::unpack_from_slice(&bytes(&accounts[5])[..165]).unwrap();
        base.owner = *accounts[0].key;
        base.amount = 100;
        let mut data = crate::token_vault::tests::account_bytes(
            base,
            token_program == sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM,
            mint.transfer_fee_config.is_some().then_some(17),
        );
        let mut lamports = solana_sysvar::rent::Rent::default().minimum_balance(data.len());
        let account = AccountInfo::new(
            &key,
            false,
            true,
            &mut lamports,
            &mut data,
            &token_program,
            false,
            0,
        );
        test(&account);
    }

    fn prepare_tokens_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        destination: &AccountInfo<'_>,
        engine: &Pubkey,
        coordinator: &Pubkey,
        request: &FeePolicyBuyQuoteRequest,
    ) -> Result<PreparedFeePolicyBuyTokens, FeePolicyPricingError> {
        prepare_fee_policy_buy_tokens_with(
            pricing_accounts(accounts),
            pages,
            FeePolicyBuyDestination {
                account: destination,
                authority: *accounts[0].key,
            },
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
        )
    }

    fn update_destination(
        destination: &AccountInfo<'_>,
        change: impl FnOnce(&mut spl_token_2022::state::Account),
    ) {
        use solana_program_pack::Pack;
        let mut data = destination.try_borrow_mut_data().unwrap();
        let mut base = spl_token_2022::state::Account::unpack_from_slice(&data[..165]).unwrap();
        change(&mut base);
        base.pack_into_slice(&mut data[..165]);
    }

    #[test]
    fn fee_policy_token_preflight_binds_exact_debit_credit_and_withheld_balances() {
        use crate::token_vault::TokenVaultBalances;
        use crate::transfer_fee::TokenAccountSnapshot;
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            for associated in [false, true] {
                with_buy_token_accounts(
                    token_2022,
                    transfer_fee,
                    |accounts, engine, coordinator| {
                        with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                            if transfer_fee {
                                install_quote_transfer_fee(accounts, 250, 7);
                            }
                            with_buy_destination(accounts, associated, |destination| {
                                let request = if transfer_fee {
                                    receipt_request(41, 250, 7)
                                } else {
                                    receipt_request(0, 0, 0)
                                };
                                let before: Vec<_> = accounts
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports()))
                                    .chain(
                                        pages
                                            .iter()
                                            .map(|account| (bytes(account), account.lamports())),
                                    )
                                    .chain(core::iter::once((
                                        bytes(destination),
                                        destination.lamports(),
                                    )))
                                    .collect();
                                let prepared = prepare_tokens_fixture(
                                    accounts,
                                    pages,
                                    destination,
                                    engine,
                                    coordinator,
                                    &request,
                                )
                                .unwrap();
                                let quoted = receipt_fixture(
                                    accounts,
                                    pages,
                                    engine,
                                    coordinator,
                                    &request,
                                    41,
                                )
                                .unwrap();
                                assert_eq!(prepared.quote(), &quoted);
                                let amounts = quoted.tokens();
                                assert_eq!(prepared.transfer_plan().amounts(), amounts);
                                let pool = load_fee_policy_accounts(
                                    &accounts[2],
                                    &accounts[3],
                                    engine,
                                    coordinator,
                                )
                                .unwrap()
                                .pool;
                                let source = TokenAccountSnapshot {
                                    address: *accounts[5].key,
                                    balances: TokenVaultBalances {
                                        spendable_tokens: pool.spendable_token_reserve + 7
                                            - amounts.gross,
                                        withheld_tokens: if transfer_fee { 9 } else { 0 },
                                    },
                                };
                                let receiver = TokenAccountSnapshot {
                                    address: *destination.key,
                                    balances: TokenVaultBalances {
                                        spendable_tokens: 100 + amounts.net,
                                        withheld_tokens: if transfer_fee {
                                            17 + amounts.withheld
                                        } else {
                                            0
                                        },
                                    },
                                };
                                assert_eq!(
                                    prepared
                                        .transfer_plan()
                                        .validate_post_transfer(source, receiver),
                                    Ok(amounts)
                                );
                                for mutation in 0..6 {
                                    let mut wrong_source = source;
                                    let mut wrong_receiver = receiver;
                                    match mutation {
                                        0 => wrong_source.address = WRONG,
                                        1 => wrong_source.balances.spendable_tokens += 1,
                                        2 => wrong_source.balances.withheld_tokens += 1,
                                        3 => wrong_receiver.address = WRONG,
                                        4 => wrong_receiver.balances.spendable_tokens += 1,
                                        _ => wrong_receiver.balances.withheld_tokens += 1,
                                    }
                                    assert!(prepared
                                        .transfer_plan()
                                        .validate_post_transfer(wrong_source, wrong_receiver)
                                        .is_err());
                                }
                                assert_eq!(
                                    before,
                                    accounts
                                        .iter()
                                        .map(|account| (bytes(account), account.lamports()))
                                        .chain(
                                            pages.iter().map(|account| (
                                                bytes(account),
                                                account.lamports()
                                            ))
                                        )
                                        .chain(core::iter::once((
                                            bytes(destination),
                                            destination.lamports()
                                        )))
                                        .collect::<Vec<_>>()
                                );
                            });
                        });
                    },
                );
            }
        }
    }

    #[test]
    fn fee_policy_token_preflight_rejects_destination_identity_state_and_privilege_changes() {
        use spl_token_2022::state::AccountState;
        with_buy_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                with_buy_destination(accounts, false, |destination| {
                    let request = receipt_request(41, 250, 7);
                    let original = bytes(destination);
                    for mutation in 0..8 {
                        let mut forged = destination.clone();
                        match mutation {
                            0 => forged.owner = &WRONG,
                            1 => forged.executable = true,
                            2 => forged.is_writable = false,
                            3 => forged.is_signer = true,
                            4 => update_destination(destination, |base| base.owner = WRONG),
                            5 => update_destination(destination, |base| base.mint = WRONG),
                            6 => update_destination(destination, |base| {
                                base.state = AccountState::Frozen
                            }),
                            _ => update_destination(destination, |base| {
                                base.state = AccountState::Uninitialized
                            }),
                        }
                        let before = bytes(destination);
                        assert!(prepare_tokens_fixture(
                            accounts,
                            pages,
                            &forged,
                            engine,
                            coordinator,
                            &request
                        )
                        .is_err());
                        assert_eq!(bytes(destination), before);
                        destination
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(&original);
                    }
                    for mutation in 0..2 {
                        let mut forged = accounts.to_vec();
                        if mutation == 0 {
                            forged[5].is_signer = true;
                        } else {
                            forged[5].is_writable = false;
                        }
                        assert_eq!(
                            prepare_tokens_fixture(
                                &forged,
                                pages,
                                destination,
                                engine,
                                coordinator,
                                &request
                            )
                            .err(),
                            Some(RuntimeError::TokenAccountPolicy.into())
                        );
                    }
                });
            });
        });
    }

    #[test]
    fn fee_policy_token_preflight_rejects_aliases_before_sysvars_and_reuses_wallet_policy() {
        with_buy_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                with_buy_destination(accounts, true, |destination| {
                    let request = receipt_request(41, 250, 7);
                    let ids = crate::dispatch::ProgramIds {
                        engine: *engine,
                        coordinator: *coordinator,
                    };
                    for address in [
                        accounts[1].key,
                        accounts[2].key,
                        accounts[3].key,
                        accounts[4].key,
                        accounts[5].key,
                        accounts[9].key,
                    ] {
                        let mut data = bytes(destination);
                        let mut balance = destination.lamports();
                        let forged = AccountInfo::new(
                            address,
                            false,
                            true,
                            &mut balance,
                            &mut data,
                            destination.owner,
                            false,
                            0,
                        );
                        assert!(prepare_fee_policy_buy_tokens_with(
                            pricing_accounts(accounts),
                            pages,
                            FeePolicyBuyDestination {
                                account: &forged,
                                authority: *accounts[0].key
                            },
                            &ids,
                            &request,
                            || panic!("Alias must reject before rent"),
                            || panic!("Alias must reject before epoch"),
                        )
                        .is_err());
                    }
                    for authority in [*destination.key, *accounts[5].key, *pages[0].key] {
                        assert_eq!(
                            prepare_fee_policy_buy_tokens_with(
                                pricing_accounts(accounts),
                                pages,
                                FeePolicyBuyDestination {
                                    account: destination,
                                    authority
                                },
                                &ids,
                                &request,
                                || panic!("Authority alias must reject before rent"),
                                || panic!("Authority alias must reject before epoch"),
                            )
                            .err(),
                            Some(RuntimeError::AccountRelationship.into())
                        );
                    }
                    assert!(prepare_tokens_fixture(
                        accounts,
                        pages,
                        &pages[0],
                        engine,
                        coordinator,
                        &request
                    )
                    .is_err());
                    update_destination(destination, |base| {
                        base.delegate = solana_program_option::COption::Some(WRONG);
                        base.delegated_amount = 50;
                        base.close_authority = solana_program_option::COption::Some(WRONG);
                    });
                    assert!(prepare_tokens_fixture(
                        accounts,
                        pages,
                        destination,
                        engine,
                        coordinator,
                        &request
                    )
                    .is_ok());
                });
            });
        });
    }

    #[test]
    fn fee_policy_token_preflight_checks_destination_credit_and_withheld_overflow() {
        use solana_program_pack::Pack;
        with_buy_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                with_buy_destination(accounts, false, |destination| {
                    let request = receipt_request(41, 250, 7);
                    let amounts =
                        receipt_fixture(accounts, pages, engine, coordinator, &request, 41)
                            .unwrap()
                            .tokens();
                    update_destination(destination, |base| base.amount = u64::MAX);
                    assert_eq!(
                        prepare_tokens_fixture(
                            accounts,
                            pages,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(RuntimeError::TokenCreditOverflow.into())
                    );
                    update_destination(destination, |base| base.amount = u64::MAX - amounts.net);
                    let base = spl_token_2022::state::Account::unpack_from_slice(
                        &bytes(destination)[..165],
                    )
                    .unwrap();
                    let overflow =
                        crate::token_vault::tests::account_bytes(base, true, Some(u64::MAX));
                    destination
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&overflow);
                    assert_eq!(
                        prepare_tokens_fixture(
                            accounts,
                            pages,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(RuntimeError::TransferFeeCalculationFailed.into())
                    );
                    let boundary = crate::token_vault::tests::account_bytes(
                        base,
                        true,
                        Some(u64::MAX - amounts.withheld),
                    );
                    destination
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&boundary);
                    assert!(prepare_tokens_fixture(
                        accounts,
                        pages,
                        destination,
                        engine,
                        coordinator,
                        &request
                    )
                    .is_ok());
                });
            });
        });
    }

    #[test]
    fn fee_policy_token_preflight_rejects_missing_extensions_lengths_and_destination_borrows() {
        use solana_program_pack::Pack;
        with_buy_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                install_quote_transfer_fee(accounts, 250, 7);
                with_buy_destination(accounts, false, |destination| {
                    let request = receipt_request(41, 250, 7);
                    let original = bytes(destination);
                    let base = spl_token_2022::state::Account::unpack_from_slice(&original[..165])
                        .unwrap();
                    for length in [0, 165, original.len() - 1, original.len() + 1] {
                        let mut data = original.clone();
                        data.resize(length, 0);
                        let mut balance = destination.lamports();
                        let malformed = AccountInfo::new(
                            destination.key,
                            false,
                            true,
                            &mut balance,
                            &mut data,
                            destination.owner,
                            false,
                            0,
                        );
                        assert!(prepare_tokens_fixture(
                            accounts,
                            pages,
                            &malformed,
                            engine,
                            coordinator,
                            &request
                        )
                        .is_err());
                    }
                    let mut data = crate::token_vault::tests::account_bytes(base, true, None);
                    let mut balance = destination.lamports();
                    let missing = AccountInfo::new(
                        destination.key,
                        false,
                        true,
                        &mut balance,
                        &mut data,
                        destination.owner,
                        false,
                        0,
                    );
                    assert!(prepare_tokens_fixture(
                        accounts,
                        pages,
                        &missing,
                        engine,
                        coordinator,
                        &request
                    )
                    .is_err());
                    let held = destination.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        prepare_tokens_fixture(
                            accounts,
                            pages,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                    drop(held);
                    let mut stale = request;
                    stale.transfer_fee.epoch += 1;
                    assert_eq!(
                        prepare_tokens_fixture(
                            accounts,
                            pages,
                            destination,
                            engine,
                            coordinator,
                            &stale
                        )
                        .err(),
                        Some(RuntimeError::TransferFeeQuoteStale.into())
                    );
                    stale = request;
                    stale.expected_revision -= 1;
                    assert_eq!(
                        prepare_tokens_fixture(
                            accounts,
                            pages,
                            destination,
                            engine,
                            coordinator,
                            &stale
                        )
                        .err(),
                        Some(FeePolicyPricingError::RevisionMismatch)
                    );
                    assert_eq!(bytes(destination), original);
                });
            });
        });
    }

    #[test]
    fn fee_policy_token_preflight_reads_sysvars_once_and_propagates_failures() {
        for transfer_fee in [false, true] {
            with_buy_token_accounts(true, transfer_fee, |accounts, engine, coordinator| {
                with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                    if transfer_fee {
                        install_quote_transfer_fee(accounts, 250, 7);
                    }
                    with_buy_destination(accounts, false, |destination| {
                        let ids = crate::dispatch::ProgramIds {
                            engine: *engine,
                            coordinator: *coordinator,
                        };
                        let request = if transfer_fee {
                            receipt_request(41, 250, 7)
                        } else {
                            receipt_request(0, 0, 0)
                        };
                        let mut rent_reads = 0;
                        let mut epoch_reads = 0;
                        let prepared = prepare_fee_policy_buy_tokens_with(
                            pricing_accounts(accounts),
                            pages,
                            FeePolicyBuyDestination {
                                account: destination,
                                authority: *accounts[0].key,
                            },
                            &ids,
                            &request,
                            || {
                                rent_reads += 1;
                                Ok(solana_sysvar::rent::Rent::default())
                            },
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                        )
                        .unwrap();
                        assert_eq!(
                            prepared.transfer_plan().amounts(),
                            prepared.quote().tokens()
                        );
                        assert_eq!(rent_reads, 1);
                        assert_eq!(epoch_reads, usize::from(transfer_fee));
                        let mut zero_minimum = request;
                        zero_minimum.min_tokens_out = 0;
                        assert_eq!(
                            prepare_fee_policy_buy_tokens_with(
                                pricing_accounts(accounts),
                                pages,
                                FeePolicyBuyDestination {
                                    account: destination,
                                    authority: *accounts[0].key
                                },
                                &ids,
                                &zero_minimum,
                                || panic!("Zero minimum before rent"),
                                || panic!("Zero minimum before epoch"),
                            )
                            .err(),
                            Some(RuntimeError::Program(ProgramError::InvalidArgument).into())
                        );
                        assert_eq!(
                            prepare_fee_policy_buy_tokens_with(
                                pricing_accounts(accounts),
                                pages,
                                FeePolicyBuyDestination {
                                    account: destination,
                                    authority: *accounts[0].key
                                },
                                &ids,
                                &request,
                                || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                                || panic!("Rent failure before epoch"),
                            )
                            .err(),
                            Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                        );
                        if transfer_fee {
                            assert_eq!(
                                prepare_fee_policy_buy_tokens_with(
                                    pricing_accounts(accounts),
                                    pages,
                                    FeePolicyBuyDestination {
                                        account: destination,
                                        authority: *accounts[0].key
                                    },
                                    &ids,
                                    &request,
                                    || Ok(solana_sysvar::rent::Rent::default()),
                                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                                )
                                .err(),
                                Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                            );
                        }
                    });
                });
            });
        }
    }

    #[test]
    fn fee_policy_buy_accounting_pool_conserves_inventory_fees_and_principal() {
        with_buy_funding_accounts(false, false, |accounts, ids| {
            let quoted = prepare_tokens_fixture(
                accounts,
                &accounts[10..12],
                &accounts[12],
                &ids.engine,
                &ids.coordinator,
                &receipt_request(0, 0, 0),
            )
            .unwrap();
            let pool =
                load_engine_pool_v2(&accounts[3], &ids.engine, &ids.coordinator, accounts[2].key)
                    .unwrap();
            let plan = quoted.quote().plan();
            let next = prepare_fee_policy_buy_pool(&pool, plan).unwrap();
            assert_eq!(
                next.initial_spendable_inventory - next.spendable_token_reserve,
                next.outstanding_settled_tokens
            );
            assert_eq!(
                next.principal_gor_reserve - pool.principal_gor_reserve,
                plan.buy.amounts.principal_gor_spent
            );
            assert_eq!(
                next.cumulative_creator_fees_accrued - next.cumulative_creator_fees_claimed,
                next.unclaimed_creator_fees
            );
            assert_eq!(next.fee_policy, pool.fee_policy);
            let mut boundary = pool.clone();
            boundary.cumulative_gross_buy_token_debits = u64::MAX;
            assert_eq!(
                prepare_fee_policy_buy_pool(&boundary, plan)
                    .unwrap()
                    .cumulative_gross_buy_token_debits,
                u64::MAX
            );
            boundary.cumulative_creator_fees_claimed = u64::MAX - boundary.unclaimed_creator_fees;
            boundary.cumulative_creator_fees_accrued = u64::MAX;
            assert_eq!(
                prepare_fee_policy_buy_pool(&boundary, plan).err(),
                Some(RuntimeError::Program(ProgramError::ArithmeticOverflow))
            );
        });
    }

    #[test]
    fn fee_policy_buy_return_publication_matches_final_accounts_and_releases_borrows() {
        use sovereign_protocol_abi::return_data::{Buy, BuyInventoryFeePolicyV1};
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            with_buy_funding_accounts(token_2022, fee_config, |accounts, ids| {
                let request = if fee_config {
                    receipt_request(41, 250, 7)
                } else {
                    receipt_request(0, 0, 0)
                };
                let quote = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                let before = load_engine_pool_v2(
                    &accounts[3],
                    &ids.engine,
                    &ids.coordinator,
                    accounts[2].key,
                )
                .unwrap();
                let sovereign_before = bytes(&accounts[2]);
                let mut trace = Vec::new();
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        trace.push(instruction.program_id);
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)
                        } else {
                            simulate_buy_token_transfer(forwarded, quote.quote().tokens())
                        }
                    },
                );
                let mut published = None;
                let settled = publish_fee_policy_buy_with(result, |data| {
                    trace.push(ids.engine);
                    let pool = load_engine_pool_v2(
                        &accounts[3],
                        &ids.engine,
                        &ids.coordinator,
                        accounts[2].key,
                    )
                    .unwrap();
                    assert_eq!(
                        pool.spendable_token_reserve,
                        quote.quote().plan().buy.spendable_token_reserve
                    );
                    for index in [3, 4, 10, 11] {
                        drop(accounts[index].try_borrow_mut_data().unwrap());
                    }
                    published = Some(data.to_vec());
                })
                .unwrap();
                assert_eq!(
                    trace,
                    [
                        solana_system_interface::program::ID,
                        *accounts[13].key,
                        ids.engine
                    ]
                );
                assert_eq!(published.as_deref(), Some(settled.return_data()));
                assert_eq!(settled.return_data().len(), 387);
                let returned = decode_engine_return::<BuyInventoryFeePolicyV1>(
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: settled.return_data(),
                    }),
                    &ids.engine.to_bytes(),
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes(),
                )
                .unwrap();
                assert_eq!(&returned, settled.returned());
                let after = load_fee_policy_vaults_with_rent(
                    &accounts[2],
                    &accounts[3],
                    &accounts[4],
                    &accounts[5],
                    &accounts[9],
                    ids,
                    || Ok(solana_sysvar::rent::Rent::default()),
                )
                .unwrap();
                let pool = &after.accounts.pool;
                let plan = &quote.quote().plan().buy;
                let tokens = quote.quote().tokens();
                assert_eq!(returned.policy, before.fee_policy);
                assert_eq!(returned.policy, pool.fee_policy);
                let protocol: ProtocolState =
                    decode_runtime_account(&accounts[1], accounts[1].key, &ids.coordinator)
                        .unwrap();
                assert_eq!(
                    returned.protocol_max_swap_fee_bps,
                    protocol.max_swap_fee_bps
                );
                assert_eq!(
                    returned.buy,
                    Buy {
                        requested_gor: request.gor_input,
                        gross_gor_transferred: request.gor_input,
                        principal_spent: plan.amounts.principal_gor_spent,
                        engine_fee: plan.amounts.engine_fee,
                        gor_refunded: plan.amounts.refunded_gor_input,
                        net_gor_consumed: plan.amounts.consumed_gor_input,
                        gross_tokens_debited: tokens.gross,
                        token_transfer_fee: tokens.withheld,
                        net_tokens_received: tokens.net,
                        fee_epoch: request.transfer_fee.epoch,
                        fee_bps: request.transfer_fee.basis_points,
                        maximum_fee: request.transfer_fee.maximum_fee,
                        pre_fee_price: settled.pre_fee_price(),
                        effective_price: settled.effective_price(),
                        start_bin: before.active_bin,
                        end_bin: pool.active_bin,
                        start_page: before.active_bin / 128,
                        end_page: pool.active_bin / 128,
                        is_partial: plan.amounts.refunded_gor_input > 0,
                        snapshot: EngineStateSnapshot {
                            principal_gor_reserve: pool.principal_gor_reserve,
                            spendable_token_reserve: pool.spendable_token_reserve,
                            unclaimed_creator_fees: pool.unclaimed_creator_fees,
                            cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
                            cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
                            outstanding_settled_tokens: pool.outstanding_settled_tokens,
                            actual_gor_vault_balance: accounts[4].lamports()
                                - solana_sysvar::rent::Rent::default()
                                    .minimum_balance(GorVault::LEN),
                            actual_spendable_token_vault_balance: after
                                .token_balances
                                .spendable_tokens,
                            token_vault_withheld_amount: after.token_balances.withheld_tokens,
                            active_bin: pool.active_bin,
                            active_page: pool.active_bin / 128,
                            open_bin_array_count: pool.open_bin_array_count,
                            open_vault_count: pool.open_vault_count,
                            pool_state: pool.pool_state,
                        },
                    }
                );
                assert_eq!(
                    returned.buy.snapshot.actual_gor_vault_balance,
                    pool.principal_gor_reserve + pool.unclaimed_creator_fees + after.gor_surplus
                );
                assert_eq!(
                    returned.buy.snapshot.actual_spendable_token_vault_balance,
                    pool.spendable_token_reserve + after.token_surplus
                );
                assert_eq!(bytes(&accounts[2]), sovereign_before);
                assert!(decode_engine_return::<Buy>(
                    Some(RuntimeReturn {
                        program: &ids.engine.to_bytes(),
                        data: settled.return_data()
                    }),
                    &ids.engine.to_bytes(),
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes()
                )
                .is_err());
            });
        }
    }

    #[test]
    fn fee_policy_buy_return_binds_live_cap_zero_rate_fee_config_and_partial_status() {
        for cap in [10, 2_000] {
            for partial in [false, true] {
                with_buy_funding_accounts(true, true, |accounts, ids| {
                    update::<ProtocolState>(&accounts[1], |protocol| {
                        protocol.max_swap_fee_bps = cap
                    });
                    install_quote_transfer_fee(accounts, 0, 0);
                    let mut request = receipt_request(41, 0, 0);
                    if !partial {
                        let quote = prepare_tokens_fixture(
                            accounts,
                            &accounts[10..12],
                            &accounts[12],
                            &ids.engine,
                            &ids.coordinator,
                            &request,
                        )
                        .unwrap();
                        request.gor_input = quote.quote().plan().buy.amounts.consumed_gor_input;
                    }
                    let quote = prepare_tokens_fixture(
                        accounts,
                        &accounts[10..12],
                        &accounts[12],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                    )
                    .unwrap();
                    let policy = load_engine_pool_v2(
                        &accounts[3],
                        &ids.engine,
                        &ids.coordinator,
                        accounts[2].key,
                    )
                    .unwrap()
                    .fee_policy;
                    let result = settle_fee_buy_fixture(
                        accounts,
                        &accounts[10..12],
                        ids,
                        &request,
                        |instruction, forwarded, _| {
                            if instruction.program_id == solana_system_interface::program::ID {
                                simulate_buy_gor_deposit(forwarded, request.gor_input)
                            } else {
                                simulate_buy_token_transfer(forwarded, quote.quote().tokens())
                            }
                        },
                    );
                    let mut publications = 0;
                    let settled =
                        publish_fee_policy_buy_with(result, |_| publications += 1).unwrap();
                    assert_eq!(publications, 1);
                    assert_eq!(settled.returned().policy, policy);
                    assert_eq!(settled.returned().protocol_max_swap_fee_bps, cap);
                    let returned = &settled.returned().buy;
                    assert_eq!(returned.is_partial, partial);
                    assert_eq!(returned.gor_refunded > 0, partial);
                    assert_eq!(
                        (
                            returned.fee_epoch,
                            returned.fee_bps,
                            returned.maximum_fee,
                            returned.token_transfer_fee
                        ),
                        (41, 0, 0, 0)
                    );
                    assert_eq!(
                        returned.net_gor_consumed + returned.gor_refunded,
                        returned.requested_gor
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_return_never_publishes_after_preflight_cpi_or_commit_failure() {
        for failure in 0..5 {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let mut request = receipt_request(0, 0, 0);
                let quote = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                if failure == 0 {
                    request.expected_revision -= 1;
                }
                let mut held = None;
                let mut calls = 0;
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        calls += 1;
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)?;
                            if failure == 1 {
                                return Err(ProgramError::Custom(722));
                            }
                        } else {
                            simulate_buy_token_transfer(forwarded, quote.quote().tokens())?;
                            if failure == 2 {
                                return Err(ProgramError::Custom(723));
                            }
                            if failure == 3 {
                                held = Some(accounts[11].try_borrow_data()?);
                            }
                            if failure == 4 {
                                **accounts[14].try_borrow_mut_lamports()? += 1;
                            }
                        }
                        Ok(())
                    },
                );
                let mut publications = 0;
                let error = publish_fee_policy_buy_with(result, |_| publications += 1).err();
                assert_eq!(publications, 0);
                assert_eq!(
                    calls,
                    if failure == 0 {
                        0
                    } else if failure == 1 {
                        1
                    } else {
                        2
                    }
                );
                assert_eq!(
                    error,
                    Some(match failure {
                        0 => FeePolicyPricingError::RevisionMismatch,
                        1 => RuntimeError::Program(ProgramError::Custom(722)).into(),
                        2 => RuntimeError::Program(ProgramError::Custom(723)).into(),
                        3 => RuntimeError::Program(ProgramError::AccountBorrowFailed).into(),
                        _ => RuntimeError::AccountRelationship.into(),
                    })
                );
                drop(held);
                assert_eq!(
                    execute_fee_policy_buy(
                        &ids.coordinator,
                        FeePolicyBuySettlementAccounts {
                            gor: buy_gor_accounts(accounts),
                            token_program: &accounts[13]
                        },
                        &accounts[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    fn with_coordinator_buy_accounts(
        token_2022: bool,
        transfer_fee: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        with_buy_funding_accounts(token_2022, transfer_fee, |accounts, ids| {
            let mut infos = accounts.to_vec();
            infos[2].is_signer = false;
            test(&infos, ids);
        });
    }

    fn buy_cpi_accounts<'info>(accounts: &[AccountInfo<'info>]) -> Vec<AccountInfo<'info>> {
        [0, 1, 2, 3, 9, 4, 5, 12, 13, 6, 14, 7, 8, 10, 11]
            .iter()
            .map(|index| accounts[*index].clone())
            .collect()
    }

    fn buy_cpi_data(request: &FeePolicyBuyQuoteRequest) -> Vec<u8> {
        CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
            expected_revision: request.expected_revision,
            gor_input: request.gor_input,
            min_tokens_out: request.min_tokens_out,
            max_swap_fee_bps: request.max_swap_fee_bps,
            transfer_fee_quote: request.transfer_fee,
        }
        .encode()
        .unwrap()
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum BuyCpiBehavior {
        Succeed,
        RetainStale,
        SilentWrite,
        Clear,
        WrongProducer,
        WrongRevision,
        WrongCap,
        FalseSuccess,
        PoolDrift,
        ExtraDrift,
        FailBefore,
        FailAfter,
        EventFail,
        EventDrift,
    }

    struct BuyCpi<'info> {
        epoch: u64,
        coordinator: Pubkey,
        engine: Pubkey,
        instruction: solana_instruction::Instruction,
        success_return: Vec<u8>,
        returned: Option<(Pubkey, Vec<u8>)>,
        protected: AccountInfo<'info>,
        sovereign: AccountInfo<'info>,
        events: Vec<BuyInventoryFeePolicyExecutedV1>,
        behavior: BuyCpiBehavior,
        calls: Vec<&'static str>,
    }

    impl<'info> BuyCpi<'info> {
        fn new(
            accounts: &[AccountInfo<'info>],
            ids: &crate::dispatch::ProgramIds,
            request: &FeePolicyBuyQuoteRequest,
            behavior: BuyCpiBehavior,
        ) -> Self {
            Self::new_at_epoch(accounts, ids, request, behavior, 41)
        }

        fn new_at_epoch(
            accounts: &[AccountInfo<'info>],
            ids: &crate::dispatch::ProgramIds,
            request: &FeePolicyBuyQuoteRequest,
            behavior: BuyCpiBehavior,
            epoch: u64,
        ) -> Self {
            let prepared = prepare_coordinator_fee_policy_buy_with(
                coordinator_fee_policy_buy_accounts(accounts).unwrap(),
                &accounts[13..],
                ids,
                request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(epoch),
            )
            .unwrap();
            let success_return = sovereign_protocol_abi::return_data::encode_engine_return(
                &accounts[2].key.to_bytes(),
                &accounts[3].key.to_bytes(),
                prepared.expected_return(),
            )
            .unwrap();
            let metas = [2, 3, 0, 4, 5, 6, 7, 8, 10, 1]
                .iter()
                .map(|index| &accounts[*index])
                .chain(accounts[13..].iter())
                .enumerate()
                .map(|(index, account)| solana_instruction::AccountMeta {
                    pubkey: *account.key,
                    is_signer: matches!(index, 0 | 2),
                    is_writable: matches!(index, 1 | 2 | 4 | 5 | 6) || index >= 10,
                })
                .collect();
            Self {
                epoch,
                coordinator: ids.coordinator,
                engine: ids.engine,
                instruction: solana_instruction::Instruction {
                    program_id: ids.engine,
                    accounts: metas,
                    data: request.engine_instruction().encode().unwrap(),
                },
                returned: Some((ids.engine, success_return.clone())),
                success_return,
                protected: accounts[11].clone(),
                sovereign: accounts[2].clone(),
                events: Vec::new(),
                behavior,
                calls: Vec::new(),
            }
        }
    }

    impl crate::cpi::CpiBackend for BuyCpi<'_> {
        fn current_slot(&mut self) -> Result<u64, RuntimeError> {
            panic!("Buy invocation must not read an event slot");
        }

        fn set_return_data(&mut self, data: &[u8]) {
            self.calls.push("sentinel");
            assert_eq!(data, b"SOVCPI\0\x01");
            self.returned = Some((self.coordinator, data.to_vec()));
        }

        fn invoke_signed(
            &mut self,
            instruction: &solana_instruction::Instruction,
            accounts: &[AccountInfo<'_>],
            signer_seeds: &[&[&[u8]]],
        ) -> Result<(), ProgramError> {
            if instruction.program_id == self.coordinator {
                self.calls.push("event");
                assert_eq!(self.calls, ["sentinel", "invoke", "read", "event"]);
                assert_eq!(accounts.len(), 2);
                assert_eq!(accounts[0].key, self.protected.key);
                assert_eq!(accounts[1].key, &self.coordinator);
                assert!(accounts[1].executable);
                assert!(!accounts[0].is_signer);
                assert!(!accounts[0].is_writable);
                assert_eq!(
                    instruction.accounts,
                    alloc::vec![solana_instruction::AccountMeta::new_readonly(
                        *self.protected.key,
                        true
                    ),]
                );
                assert_eq!(signer_seeds.len(), 1);
                assert_eq!(signer_seeds[0].len(), 2);
                assert_eq!(signer_seeds[0][0], b"__event_authority");
                assert_eq!(
                    Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                    *accounts[0].key
                );
                let mut authority = accounts[0].clone();
                authority.is_signer = true;
                process_fee_policy_buy_event_cpi(
                    &self.coordinator,
                    &self.coordinator,
                    &[authority],
                    &instruction.data,
                )
                .unwrap();
                let event = BuyInventoryFeePolicyExecutedV1::decode_cpi(&instruction.data).unwrap();
                let sovereign = load_financial_sovereign(
                    &self.sovereign,
                    self.sovereign.key,
                    &self.coordinator,
                )
                .unwrap();
                assert_eq!(event.header.sequence, sovereign.event_sequence);
                drop(self.sovereign.try_borrow_mut_data()?);
                self.events.push(event);
                self.returned = Some((self.coordinator, instruction.data.clone()));
                if self.behavior == BuyCpiBehavior::EventFail {
                    return Err(ProgramError::Custom(6789));
                }
                if self.behavior == BuyCpiBehavior::EventDrift {
                    **self.protected.try_borrow_mut_lamports()? += 1;
                }
                return Ok(());
            }
            self.calls.push("invoke");
            assert_eq!(self.calls, ["sentinel", "invoke"]);
            assert_eq!(instruction, &self.instruction);
            assert_eq!(accounts.len(), instruction.accounts.len() + 1);
            assert_eq!(accounts.last().unwrap().key, &self.engine);
            assert!(accounts.last().unwrap().executable);
            assert_eq!(signer_seeds.len(), 1);
            assert_eq!(signer_seeds[0].len(), 3);
            assert_eq!(signer_seeds[0][0], b"sovereign");
            assert_eq!(
                Pubkey::create_program_address(signer_seeds[0], &self.coordinator).unwrap(),
                *accounts[0].key
            );
            assert!(!accounts[0].is_signer);
            assert!(accounts[0].is_writable);
            let mut callee = accounts[..instruction.accounts.len()].to_vec();
            for (account, meta) in callee.iter_mut().zip(&instruction.accounts) {
                assert_eq!(account.key, &meta.pubkey);
                assert!(!meta.is_writable || account.is_writable);
                assert!(!meta.is_signer || account.is_signer || account.key == accounts[0].key);
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
            }
            let addresses: Vec<_> = callee
                .iter()
                .map(|account| account.key.to_bytes())
                .collect();
            let decoded = EngineFeePolicyBuyInstruction::decode(&instruction.data).unwrap();
            crate::validate_runtime_metas(decoded.account_schema(), &callee, &addresses).unwrap();
            if self.behavior == BuyCpiBehavior::FailBefore {
                return Err(ProgramError::Custom(4321));
            }
            if self.behavior == BuyCpiBehavior::RetainStale {
                return Ok(());
            }
            if self.behavior == BuyCpiBehavior::FalseSuccess {
                self.returned = Some((self.engine, self.success_return.clone()));
                return Ok(());
            }
            let request = FeePolicyBuyQuoteRequest::from(&decoded);
            let ids = crate::dispatch::ProgramIds {
                coordinator: self.coordinator,
                engine: self.engine,
            };
            let named = engine_fee_policy_buy_accounts(&callee).unwrap();
            let prepared = prepare_fee_policy_buy_execution_with(
                named,
                &callee[10..],
                &ids,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(self.epoch),
            )
            .unwrap();
            let tokens = prepared.buy.token_preflight().quote().tokens();
            let epoch = self.epoch;
            let settled = execute_engine_fee_policy_buy_with(
                &self.engine,
                &ids,
                &callee,
                &instruction.data,
                (|| Ok(solana_sysvar::rent::Rent::default()), || Ok(epoch)),
                |instruction, forwarded, _| {
                    if instruction.program_id == solana_system_interface::program::ID {
                        simulate_buy_gor_deposit(forwarded, request.gor_input)
                    } else {
                        simulate_buy_token_transfer(forwarded, tokens)
                    }
                },
                |data| {
                    if self.behavior != BuyCpiBehavior::SilentWrite {
                        self.returned = Some((self.engine, data.to_vec()));
                    }
                },
            )
            .unwrap();
            assert_eq!(settled.return_data(), self.success_return);
            match self.behavior {
                BuyCpiBehavior::Clear => self.returned = None,
                BuyCpiBehavior::WrongProducer => self.returned.as_mut().unwrap().0 = WRONG,
                BuyCpiBehavior::WrongRevision => self.returned.as_mut().unwrap().1[80] ^= 1,
                BuyCpiBehavior::WrongCap => self.returned.as_mut().unwrap().1[176] ^= 1,
                BuyCpiBehavior::PoolDrift => {
                    update::<EnginePoolV2>(&callee[1], |pool| pool.active_bin += 1)
                }
                BuyCpiBehavior::ExtraDrift => **self.protected.try_borrow_mut_lamports()? += 1,
                BuyCpiBehavior::FailAfter => return Err(ProgramError::Custom(4321)),
                _ => {}
            }
            Ok(())
        }

        fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
            self.calls.push("read");
            self.returned.clone()
        }
    }

    #[cfg(any(
        feature = "production-lifecycle",
        all(feature = "eligibility-sbf-fixture", feature = "approval-sbf-fixture")
    ))]
    pub(crate) fn execute_validator_fee_policy(
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
        clock: solana_sysvar::clock::Clock,
        buy: bool,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), RuntimeError> {
        // Prepare a successful CPI oracle, but execute the original (possibly stale) bytes.
        let active_quote = crate::transfer_fee::load_transfer_fee_with_epoch(
            &accounts[4],
            accounts[4].key,
            accounts[4].owner,
            || Ok(clock.epoch),
        )?
        .quote();
        if buy {
            let decoded =
                CoordinatorFeePolicyBuyInstruction::decode(data).map_err(RuntimeError::Abi)?;
            let mut request = FeePolicyBuyQuoteRequest::from(&decoded);
            request.transfer_fee = active_quote;
            let mut backend = BuyCpi::new_at_epoch(
                accounts,
                ids,
                &request,
                BuyCpiBehavior::Succeed,
                clock.epoch,
            );
            let result = execute_coordinator_fee_policy_buy_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok((solana_sysvar::rent::Rent::default(), clock)),
                &mut backend,
            );
            if result.is_err() {
                assert!(backend.calls.is_empty(), "Rejected quote must precede CPI");
            }
            let event = result.map_err(RuntimeError::from)?;
            assert_eq!(backend.events, vec![event]);
            let (program, event_data) = backend.returned.unwrap();
            assert_eq!(program, ids.coordinator);
            Ok((event_data, Some(backend.success_return)))
        } else {
            let decoded =
                CoordinatorFeePolicySellInstruction::decode(data).map_err(RuntimeError::Abi)?;
            let mut request = FeePolicySellQuoteRequest::from(&decoded);
            request.transfer_fee = active_quote;
            let mut backend = SellCpi::new_at_epoch(
                accounts,
                ids,
                &request,
                SellCpiBehavior::Succeed,
                clock.epoch,
            );
            let result = execute_coordinator_fee_policy_sell_with(
                &ids.coordinator,
                ids,
                accounts,
                data,
                || Ok((solana_sysvar::rent::Rent::default(), clock)),
                &mut backend,
            );
            if result.is_err() {
                assert!(backend.calls.is_empty(), "Rejected quote must precede CPI");
            }
            let event = result.map_err(RuntimeError::from)?;
            assert_eq!(backend.events, vec![event]);
            let (program, event_data) = backend.returned.unwrap();
            assert_eq!(program, ids.coordinator);
            Ok((event_data, Some(backend.success_return)))
        }
    }

    fn invoke_buy_fixture(
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
        backend: &mut BuyCpi<'_>,
    ) -> Result<InvokedFeePolicyBuy, FeePolicyPricingError> {
        invoke_and_reconcile_fee_policy_buy_with(
            executing_program,
            ids,
            accounts,
            data,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            backend,
        )
    }

    #[test]
    fn fee_policy_buy_cpi_forwards_exact_signed_contract_and_reconciles_real_settlement() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            with_coordinator_buy_accounts(token_2022, fee_config, |original, ids| {
                let accounts = buy_cpi_accounts(original);
                let request = if fee_config {
                    receipt_request(41, 250, 7)
                } else {
                    receipt_request(0, 0, 0)
                };
                let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
                let sovereign = bytes(&accounts[2]);
                let mut rent_reads = 0;
                let mut epoch_reads = 0;
                let invoked = invoke_and_reconcile_fee_policy_buy_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&request),
                    || {
                        rent_reads += 1;
                        Ok(solana_sysvar::rent::Rent::default())
                    },
                    || {
                        epoch_reads += 1;
                        Ok(41)
                    },
                    &mut backend,
                )
                .unwrap();
                assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                assert_eq!(
                    invoked.verify_current_accounts(&ids.coordinator, &accounts),
                    Ok(())
                );
                assert_eq!(sovereign, bytes(&accounts[2]));
                assert!(!accounts[2].is_signer);
                assert!(accounts[2].is_writable);
                assert_eq!(
                    sovereign_protocol_abi::return_data::encode_engine_return(
                        &accounts[2].key.to_bytes(),
                        &accounts[3].key.to_bytes(),
                        invoked.returned(),
                    )
                    .unwrap(),
                    backend.success_return
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_cpi_rejects_stale_spoofed_false_success_and_post_write_failures() {
        for behavior in [
            BuyCpiBehavior::RetainStale,
            BuyCpiBehavior::SilentWrite,
            BuyCpiBehavior::Clear,
            BuyCpiBehavior::WrongProducer,
            BuyCpiBehavior::WrongRevision,
            BuyCpiBehavior::WrongCap,
            BuyCpiBehavior::FalseSuccess,
            BuyCpiBehavior::PoolDrift,
            BuyCpiBehavior::ExtraDrift,
            BuyCpiBehavior::FailBefore,
            BuyCpiBehavior::FailAfter,
        ] {
            with_coordinator_buy_accounts(true, true, |original, ids| {
                let accounts = buy_cpi_accounts(original);
                let request = receipt_request(41, 250, 7);
                let mut backend = BuyCpi::new(&accounts, ids, &request, behavior);
                let before = accounts[0].lamports();
                let result = invoke_buy_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&request),
                    &mut backend,
                );
                assert!(result.is_err(), "{behavior:?}");
                if matches!(
                    behavior,
                    BuyCpiBehavior::FailBefore | BuyCpiBehavior::FailAfter
                ) {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::Custom(4321)).into())
                    );
                    assert_eq!(backend.calls, ["sentinel", "invoke"]);
                } else {
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                }
                assert_eq!(
                    accounts[0].lamports() == before,
                    matches!(
                        behavior,
                        BuyCpiBehavior::RetainStale
                            | BuyCpiBehavior::FalseSuccess
                            | BuyCpiBehavior::FailBefore
                    )
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_cpi_rejects_invalid_wire_context_accounts_and_quotes_before_invocation() {
        with_coordinator_buy_accounts(true, true, |original, ids| {
            let accounts = buy_cpi_accounts(original);
            let request = receipt_request(41, 250, 7);
            let data = buy_cpi_data(&request);
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                invoke_buy_fixture(&ids.engine, ids, &accounts, &data, &mut backend).err(),
                Some(RuntimeError::WrongProgram.into())
            );
            for length in 0..52 {
                assert!(invoke_buy_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data[..length],
                    &mut backend
                )
                .is_err());
            }
            let mut trailing = data.clone();
            trailing.push(0);
            for invalid in [trailing, request.engine_instruction().encode().unwrap()] {
                assert!(invoke_buy_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &invalid,
                    &mut backend
                )
                .is_err());
            }
            for length in 0..13 {
                assert_eq!(
                    invoke_buy_fixture(
                        &ids.coordinator,
                        ids,
                        &accounts[..length],
                        &data,
                        &mut backend
                    )
                    .err(),
                    Some(RuntimeError::Metas(MetaError::AccountCount).into())
                );
            }
            let mut oversized = accounts[..13].to_vec();
            oversized.extend(core::iter::repeat_n(accounts[13].clone(), 50));
            assert_eq!(
                invoke_buy_fixture(&ids.coordinator, ids, &oversized, &data, &mut backend).err(),
                Some(RuntimeError::Metas(MetaError::AccountCount).into())
            );
            for index in 0..accounts.len() {
                let mut changed = accounts.clone();
                changed[index].key = &WRONG;
                if index != 7 {
                    assert!(
                        invoke_buy_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                            .is_err(),
                        "key {index}"
                    );
                }
                let mut changed = accounts.clone();
                changed[index].is_signer = !changed[index].is_signer;
                assert!(
                    invoke_buy_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                        .is_err(),
                    "signer {index}"
                );
                let mut changed = accounts.clone();
                changed[index].is_writable = !changed[index].is_writable;
                assert!(
                    invoke_buy_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                        .is_err(),
                    "writable {index}"
                );
                let mut changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert!(
                    invoke_buy_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                        .is_err(),
                    "executable {index}"
                );
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed[other] = changed[index].clone();
                    assert!(
                        invoke_buy_fixture(&ids.coordinator, ids, &changed, &data, &mut backend)
                            .is_err(),
                        "alias {index} {other}"
                    );
                }
            }
            for variant in 0..5 {
                let mut changed = request;
                match variant {
                    0 => changed.expected_revision += 1,
                    1 => changed.gor_input = accounts[0].lamports() + 1,
                    2 => changed.min_tokens_out = u64::MAX,
                    3 => changed.max_swap_fee_bps = 0,
                    _ => changed.transfer_fee.epoch += 1,
                }
                assert!(invoke_buy_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&changed),
                    &mut backend
                )
                .is_err());
            }
            let held = accounts[11].try_borrow_mut_data().unwrap();
            assert_eq!(
                invoke_buy_fixture(&ids.coordinator, ids, &accounts, &data, &mut backend).err(),
                Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(held);
            assert!(backend.calls.is_empty());
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_buy_cpi_receipt_rechecks_extra_roles_and_full_account_order() {
        with_coordinator_buy_accounts(false, false, |original, ids| {
            let accounts = buy_cpi_accounts(original);
            let request = receipt_request(0, 0, 0);
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let invoked = invoke_buy_fixture(
                &ids.coordinator,
                ids,
                &accounts,
                &buy_cpi_data(&request),
                &mut backend,
            )
            .unwrap();
            assert_eq!(
                invoked.verify_current_accounts(&ids.engine, &accounts),
                Err(RuntimeError::WrongProgram.into())
            );
            for length in 0..accounts.len() {
                assert!(invoked
                    .verify_current_accounts(&ids.coordinator, &accounts[..length])
                    .is_err());
            }
            for index in [9, 11, 12] {
                for mutation in 0..4 {
                    let mut changed = accounts.clone();
                    match mutation {
                        0 => {
                            changed[index].owner = if changed[index].owner == &WRONG {
                                &solana_system_interface::program::ID
                            } else {
                                &WRONG
                            }
                        }
                        1 => changed[index].is_signer = !changed[index].is_signer,
                        2 => changed[index].is_writable = !changed[index].is_writable,
                        _ => changed[index].executable = !changed[index].executable,
                    }
                    assert!(invoked
                        .verify_current_accounts(&ids.coordinator, &changed)
                        .is_err());
                }
                **accounts[index].try_borrow_mut_lamports().unwrap() += 1;
                assert!(invoked
                    .verify_current_accounts(&ids.coordinator, &accounts)
                    .is_err());
                **accounts[index].try_borrow_mut_lamports().unwrap() -= 1;
                let held = accounts[index].try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    invoked.verify_current_accounts(&ids.coordinator, &accounts),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
            }
            let mut changed = accounts.clone();
            changed.swap(13, 14);
            assert!(invoked
                .verify_current_accounts(&ids.coordinator, &changed)
                .is_err());
            let held = accounts[11].try_borrow_mut_data().unwrap();
            assert_eq!(
                invoked.verify_current_accounts(&ids.coordinator, &accounts),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(held);
            assert_eq!(
                invoked.verify_current_accounts(&ids.coordinator, &accounts),
                Ok(())
            );
        });
    }

    #[test]
    fn fee_policy_buy_cpi_guard_rejects_wrong_target_duplicate_executable_and_other_dialects() {
        with_coordinator_buy_accounts(false, false, |original, ids| {
            let accounts = buy_cpi_accounts(original);
            let request = receipt_request(0, 0, 0);
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let instruction = backend.instruction.clone();
            let executable = &accounts[9];
            let mut wrong = instruction.clone();
            wrong.program_id = WRONG;
            assert!(crate::cpi::invoke_fee_policy_buy_with(
                &mut backend,
                &wrong,
                core::slice::from_ref(executable),
                &[],
                &ids.engine
            )
            .is_err());
            assert!(crate::cpi::invoke_fee_policy_buy_with(
                &mut backend,
                &instruction,
                &[],
                &[],
                &ids.engine
            )
            .is_err());
            assert!(crate::cpi::invoke_fee_policy_buy_with(
                &mut backend,
                &instruction,
                &[executable.clone(), executable.clone()],
                &[],
                &ids.engine
            )
            .is_err());
            let mut nonexecutable = executable.clone();
            nonexecutable.executable = false;
            assert!(crate::cpi::invoke_fee_policy_buy_with(
                &mut backend,
                &instruction,
                &[nonexecutable],
                &[],
                &ids.engine
            )
            .is_err());
            let frozen = sovereign_protocol_abi::instructions::EngineInstruction::Buy {
                gor_input: request.gor_input,
                min_tokens_out: request.min_tokens_out,
                effective_fee_bps: 10,
                transfer_fee_quote: request.transfer_fee,
            }
            .encode()
            .unwrap();
            let named = coordinator_fee_policy_buy_accounts(&accounts).unwrap();
            let prepared = prepare_coordinator_fee_policy_buy_with(
                named,
                &accounts[13..],
                ids,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                || Ok(41),
            )
            .unwrap();
            let update = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: request.expected_revision,
                policy: prepared.expected_return().policy.clone(),
            }
            .encode()
            .unwrap();
            let mut truncated = instruction.data.clone();
            truncated.pop();
            for data in [frozen, update, buy_cpi_data(&request), truncated] {
                let mut wrong = instruction.clone();
                wrong.data = data;
                assert!(crate::cpi::invoke_fee_policy_buy_with(
                    &mut backend,
                    &wrong,
                    core::slice::from_ref(executable),
                    &[],
                    &ids.engine
                )
                .is_err());
            }
            assert!(backend.calls.is_empty());
        });
    }

    #[test]
    fn fee_policy_buy_cpi_accepts_selected_destinations_and_page_prefixes() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for page_count in [1, 2] {
                with_coordinator_buy_accounts(token_2022, fee_config, |original, ids| {
                    let mut accounts = buy_cpi_accounts(original);
                    accounts.truncate(13 + page_count);
                    accounts[7].key = &WRONG;
                    let request = if fee_config {
                        receipt_request(41, 250, 7)
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    let mut backend =
                        BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
                    let invoked = invoke_buy_fixture(
                        &ids.coordinator,
                        ids,
                        &accounts,
                        &buy_cpi_data(&request),
                        &mut backend,
                    )
                    .unwrap();
                    assert_eq!(
                        invoked.verify_current_accounts(&ids.coordinator, &accounts),
                        Ok(())
                    );
                    assert_eq!(backend.instruction.accounts.len(), 10 + page_count);
                    assert_eq!(backend.instruction.accounts[6].pubkey, WRONG);
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                });
            }
        }
    }

    fn engine_buy_entry_accounts<'info>(
        accounts: &[AccountInfo<'info>],
    ) -> Vec<AccountInfo<'info>> {
        let mut engine: Vec<_> = [2, 3, 0, 9, 4, 5, 12, 13, 14, 1, 10, 11]
            .iter()
            .map(|index| accounts[*index].clone())
            .collect();
        engine[0].is_signer = true;
        engine[0].is_writable = false;
        engine
    }

    fn reject_engine_buy_entry(
        executing_program: &Pubkey,
        ids: &crate::dispatch::ProgramIds,
        accounts: &[AccountInfo<'_>],
        data: &[u8],
    ) -> FeePolicyPricingError {
        match execute_engine_fee_policy_buy_with(
            executing_program,
            ids,
            accounts,
            data,
            (|| Ok(solana_sysvar::rent::Rent::default()), || Ok(41)),
            |_, _, _| panic!("Invalid Engine entry must not transfer assets"),
            |_| panic!("Invalid Engine entry must not publish a return"),
        ) {
            Err(error) => error,
            Ok(_) => panic!("invalid Engine entry must fail"),
        }
    }

    #[test]
    fn fee_policy_buy_entry_decodes_settles_and_publishes_after_releasing_account_borrows() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for page_count in [1, 2] {
                with_buy_funding_accounts(token_2022, fee_config, |original, ids| {
                    let mut accounts = engine_buy_entry_accounts(original);
                    accounts.truncate(10 + page_count);
                    let request = if fee_config {
                        receipt_request(41, 250, 7)
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    let prepared = prepare_fee_policy_buy_execution_with(
                        engine_fee_policy_buy_accounts(&accounts).unwrap(),
                        &accounts[10..],
                        ids,
                        &request,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        || Ok(41),
                    )
                    .unwrap();
                    let tokens = prepared.buy.token_preflight().quote().tokens();
                    let calls = core::cell::RefCell::new(Vec::new());
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let sovereign = bytes(&accounts[0]);
                    let settled = execute_engine_fee_policy_buy_with(
                        &ids.engine,
                        ids,
                        &accounts,
                        &request.engine_instruction().encode().unwrap(),
                        (
                            || {
                                rent_reads += 1;
                                Ok(solana_sysvar::rent::Rent::default())
                            },
                            || {
                                epoch_reads += 1;
                                Ok(41)
                            },
                        ),
                        |instruction, forwarded, _| {
                            if instruction.program_id == solana_system_interface::program::ID {
                                calls.borrow_mut().push("deposit");
                                simulate_buy_gor_deposit(forwarded, request.gor_input)
                            } else {
                                calls.borrow_mut().push("tokens");
                                simulate_buy_token_transfer(forwarded, tokens)
                            }
                        },
                        |data| {
                            calls.borrow_mut().push("publish");
                            assert_eq!(data, prepared.return_data);
                            for account in &accounts {
                                drop(account.try_borrow_mut_data().unwrap());
                                drop(account.try_borrow_mut_lamports().unwrap());
                            }
                        },
                    )
                    .unwrap();
                    assert_eq!(settled.return_data(), prepared.return_data);
                    assert_eq!(*calls.borrow(), ["deposit", "tokens", "publish"]);
                    assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                    assert_eq!(bytes(&accounts[0]), sovereign);
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_entry_rejects_wrong_context_dialects_lengths_and_account_roles() {
        with_buy_funding_accounts(true, true, |original, ids| {
            let accounts = engine_buy_entry_accounts(original);
            let request = receipt_request(41, 250, 7);
            let data = request.engine_instruction().encode().unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                reject_engine_buy_entry(&ids.coordinator, ids, &accounts, &data),
                RuntimeError::WrongProgram.into()
            );
            for length in 0..data.len() {
                assert_eq!(
                    reject_engine_buy_entry(&ids.engine, ids, &accounts, &data[..length]),
                    RuntimeError::Abi(sovereign_protocol_abi::AbiError::LengthMismatch).into()
                );
            }
            let mut trailing = data.clone();
            trailing.push(0);
            let frozen = sovereign_protocol_abi::instructions::EngineInstruction::Buy {
                gor_input: request.gor_input,
                min_tokens_out: request.min_tokens_out,
                effective_fee_bps: 10,
                transfer_fee_quote: request.transfer_fee,
            }
            .encode()
            .unwrap();
            for invalid in [trailing, frozen, buy_cpi_data(&request)] {
                reject_engine_buy_entry(&ids.engine, ids, &accounts, &invalid);
            }
            for length in 0..10 {
                assert_eq!(
                    reject_engine_buy_entry(&ids.engine, ids, &accounts[..length], &data),
                    RuntimeError::Metas(MetaError::AccountCount).into()
                );
            }
            let mut extra = accounts[..10].to_vec();
            extra.extend(core::iter::repeat_n(accounts[10].clone(), 50));
            assert_eq!(
                reject_engine_buy_entry(&ids.engine, ids, &extra, &data),
                RuntimeError::Metas(MetaError::AccountCount).into()
            );
            for index in 0..accounts.len() {
                for mutation in 0..5 {
                    if (mutation == 0 && index == 6) || (mutation == 4 && matches!(index, 7 | 8)) {
                        continue;
                    }
                    let mut changed = accounts.clone();
                    match mutation {
                        0 => changed[index].key = &WRONG,
                        1 => changed[index].is_signer = !changed[index].is_signer,
                        2 => changed[index].is_writable = !changed[index].is_writable,
                        3 => changed[index].executable = !changed[index].executable,
                        _ => changed[index].owner = &WRONG,
                    }
                    reject_engine_buy_entry(&ids.engine, ids, &changed, &data);
                }
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed[other] = changed[index].clone();
                    reject_engine_buy_entry(&ids.engine, ids, &changed, &data);
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    reject_engine_buy_entry(&ids.engine, ids, &changed, &data);
                }
            }
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_buy_entry_reauthenticates_limits_lifecycle_and_trader_access() {
        with_buy_funding_accounts(true, true, |original, ids| {
            let accounts = engine_buy_entry_accounts(original);
            let request = receipt_request(41, 250, 7);
            let data = request.engine_instruction().encode().unwrap();
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for variant in 0..9 {
                let mut changed = request;
                match variant {
                    0 => changed.expected_revision += 1,
                    1 => changed.gor_input = 0,
                    2 => changed.gor_input = accounts[2].lamports() + 1,
                    3 => changed.min_tokens_out = 0,
                    4 => changed.min_tokens_out = u64::MAX,
                    5 => changed.max_swap_fee_bps = 0,
                    6 => changed.transfer_fee.epoch += 1,
                    7 => changed.transfer_fee.basis_points += 1,
                    _ => changed.transfer_fee.maximum_fee += 1,
                }
                reject_engine_buy_entry(
                    &ids.engine,
                    ids,
                    &accounts,
                    &changed.engine_instruction().encode().unwrap(),
                );
            }
            for variant in 0..4 {
                match variant {
                    0 => update::<ProtocolState>(&accounts[9], |protocol| {
                        protocol.globally_paused = true
                    }),
                    1 => update::<SovereignV2>(&accounts[0], |sovereign| {
                        sovereign.lifecycle = Lifecycle::Paused
                    }),
                    2 => update::<EnginePoolV2>(&accounts[1], |pool| {
                        pool.pool_state = EngineState::Paused
                    }),
                    _ => {
                        update::<SovereignV2>(&accounts[0], |sovereign| {
                            sovereign.trading_mode =
                                sovereign_protocol_abi::accounts::TradingMode::Restricted
                        });
                        update::<ProtocolState>(&accounts[9], |protocol| {
                            protocol.authorized_trader = WRONG.to_bytes()
                        });
                    }
                }
                reject_engine_buy_entry(&ids.engine, ids, &accounts, &data);
                for index in [0, 1, 9] {
                    accounts[index]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&before[index].0);
                }
            }
            let held = accounts[1].try_borrow_mut_data().unwrap();
            assert_eq!(
                reject_engine_buy_entry(&ids.engine, ids, &accounts, &data),
                RuntimeError::Program(ProgramError::AccountBorrowFailed).into()
            );
            drop(held);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_buy_entry_propagates_sysvar_and_transfer_failures_without_publication() {
        for variant in 0..6 {
            with_buy_funding_accounts(true, true, |original, ids| {
                let accounts = engine_buy_entry_accounts(original);
                let request = receipt_request(41, 250, 7);
                let prepared = prepare_fee_policy_buy_execution_with(
                    engine_fee_policy_buy_accounts(&accounts).unwrap(),
                    &accounts[10..],
                    ids,
                    &request,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    || Ok(41),
                )
                .unwrap();
                let tokens = prepared.buy.token_preflight().quote().tokens();
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let mut calls = 0;
                let result = execute_engine_fee_policy_buy_with(
                    &ids.engine,
                    ids,
                    &accounts,
                    &request.engine_instruction().encode().unwrap(),
                    (
                        || {
                            if variant == 0 {
                                Err(RuntimeError::Program(ProgramError::Custom(4321)))
                            } else {
                                Ok(solana_sysvar::rent::Rent::default())
                            }
                        },
                        || {
                            if variant == 1 {
                                Err(RuntimeError::Program(ProgramError::Custom(4321)))
                            } else {
                                Ok(41)
                            }
                        },
                    ),
                    |instruction, forwarded, _| {
                        calls += 1;
                        if instruction.program_id == solana_system_interface::program::ID {
                            if variant == 2 {
                                return Err(ProgramError::Custom(4321));
                            }
                            simulate_buy_gor_deposit(forwarded, request.gor_input)?;
                            if variant == 3 {
                                return Err(ProgramError::Custom(4321));
                            }
                            Ok(())
                        } else {
                            if variant == 5 {
                                simulate_buy_token_transfer(forwarded, tokens)?;
                            }
                            Err(ProgramError::Custom(4321))
                        }
                    },
                    |_| panic!("Failed Engine execution must not publish"),
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Program(ProgramError::Custom(4321)).into())
                );
                assert_eq!(
                    calls,
                    match variant {
                        0 | 1 => 0,
                        2 | 3 => 1,
                        _ => 2,
                    }
                );
                for index in [0, 1, 4, 9, 10, 11] {
                    assert_eq!(bytes(&accounts[index]), before[index].0);
                }
                assert_eq!(
                    accounts[2].lamports(),
                    if variant >= 3 {
                        before[2].1 - request.gor_input
                    } else {
                        before[2].1
                    }
                );
                assert_eq!(bytes(&accounts[5]) != before[5].0, variant == 5);
            });
        }
    }

    fn buy_event_clock() -> solana_sysvar::clock::Clock {
        solana_sysvar::clock::Clock {
            slot: 123_456,
            epoch: 41,
            unix_timestamp: -123,
            ..solana_sysvar::clock::Clock::default()
        }
    }

    #[test]
    fn fee_policy_buy_completion_commits_only_sequence_and_emits_exact_reconciled_event() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for page_count in [1, 2] {
                with_coordinator_buy_accounts(token_2022, fee_config, |original, ids| {
                    let mut accounts = buy_cpi_accounts(original);
                    accounts.truncate(13 + page_count);
                    update::<ProtocolState>(&accounts[1], |protocol| {
                        protocol.max_swap_fee_bps = 1_000
                    });
                    let mut request = if fee_config {
                        receipt_request(41, 250, 7)
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    request.min_tokens_out = 7;
                    request.max_swap_fee_bps = 1_500;
                    let mut backend =
                        BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
                    let mut expected_sovereign: SovereignV2 =
                        decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                            .unwrap();
                    expected_sovereign.event_sequence += 1;
                    let mut sysvar_reads = 0;
                    let event = execute_coordinator_fee_policy_buy_with(
                        &ids.coordinator,
                        ids,
                        &accounts,
                        &buy_cpi_data(&request),
                        || {
                            sysvar_reads += 1;
                            Ok((solana_sysvar::rent::Rent::default(), buy_event_clock()))
                        },
                        &mut backend,
                    )
                    .unwrap();
                    assert_eq!(sysvar_reads, 1);
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
                    assert_eq!(backend.events.as_slice(), core::slice::from_ref(&event));
                    assert_eq!(
                        bytes(&accounts[2]),
                        sovereign_protocol_abi::encode_account(&expected_sovereign).unwrap()
                    );
                    assert_eq!(
                        event.header,
                        SovereignEventHeader {
                            event_version: 2,
                            sovereign_id: expected_sovereign.sovereign_id,
                            sovereign: accounts[2].key.to_bytes(),
                            engine_pool: expected_sovereign.engine_pool,
                            sequence: expected_sovereign.event_sequence,
                            slot: buy_event_clock().slot,
                            unix_timestamp: buy_event_clock().unix_timestamp,
                        }
                    );
                    assert_eq!(event.trader, accounts[0].key.to_bytes());
                    assert_eq!(event.token_mint, expected_sovereign.token_mint);
                    assert_eq!(event.token_program, expected_sovereign.token_program);
                    assert_eq!(event.trading_mode, expected_sovereign.trading_mode);
                    assert_eq!(event.min_tokens_out, 7);
                    assert_eq!(event.max_swap_fee_bps, 1_500);
                    assert_eq!(event.policy, expected_sovereign.fee_policy);
                    assert_eq!(event.protocol_max_swap_fee_bps, 1_000);
                    let encoded = event.encode().unwrap();
                    let returned = &backend.success_return;
                    assert_eq!(encoded[202..210], returned[178..186]);
                    assert_eq!(encoded[220..302], returned[186..268]);
                    assert_eq!(encoded[302..404], returned[76..178]);
                    assert_eq!(encoded[404..436], returned[268..300]);
                    assert_eq!(encoded[436..508], returned[301..373]);
                    assert_eq!(encoded[508], returned[300]);
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_completion_rejects_engine_and_event_failures_without_masking_errors() {
        for behavior in [
            BuyCpiBehavior::FailBefore,
            BuyCpiBehavior::FailAfter,
            BuyCpiBehavior::RetainStale,
            BuyCpiBehavior::WrongProducer,
            BuyCpiBehavior::FalseSuccess,
            BuyCpiBehavior::EventFail,
            BuyCpiBehavior::EventDrift,
        ] {
            with_coordinator_buy_accounts(true, true, |original, ids| {
                let accounts = buy_cpi_accounts(original);
                let request = receipt_request(41, 250, 7);
                let mut backend = BuyCpi::new(&accounts, ids, &request, behavior);
                let sovereign: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                let result = execute_coordinator_fee_policy_buy_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&request),
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                );
                assert!(result.is_err(), "{behavior:?}");
                if matches!(
                    behavior,
                    BuyCpiBehavior::FailBefore | BuyCpiBehavior::FailAfter
                ) {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::Custom(4321)).into())
                    );
                } else if behavior == BuyCpiBehavior::EventFail {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::Custom(6789)).into())
                    );
                }
                let after: SovereignV2 =
                    decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                let event_reached = matches!(
                    behavior,
                    BuyCpiBehavior::EventFail | BuyCpiBehavior::EventDrift
                );
                assert_eq!(
                    after.event_sequence,
                    sovereign.event_sequence + u64::from(event_reached)
                );
                assert_eq!(backend.events.len(), usize::from(event_reached));
                assert_eq!(backend.calls.contains(&"event"), event_reached);
            });
        }
    }

    #[test]
    fn fee_policy_buy_completion_checks_context_sysvars_and_sequence_before_engine_cpi() {
        with_coordinator_buy_accounts(false, false, |original, ids| {
            let accounts = buy_cpi_accounts(original);
            let request = receipt_request(0, 0, 0);
            let data = buy_cpi_data(&request);
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                execute_coordinator_fee_policy_buy_with(
                    &ids.engine,
                    ids,
                    &accounts,
                    &data,
                    || panic!("Wrong context must fail before sysvars"),
                    &mut backend
                )
                .err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                execute_coordinator_fee_policy_buy_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    &mut backend
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
            let old: SovereignV2 =
                decode_runtime_account(&accounts[2], accounts[2].key, &ids.coordinator).unwrap();
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = u64::MAX
            });
            assert_eq!(
                execute_coordinator_fee_policy_buy_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &data,
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend
                )
                .err(),
                Some(
                    RuntimeError::Coordinator(
                        sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow
                    )
                    .into()
                )
            );
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = old.event_sequence
            });
            assert!(backend.calls.is_empty());
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
            update::<SovereignV2>(&accounts[2], |sovereign| {
                sovereign.event_sequence = u64::MAX - 1
            });
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let event = execute_coordinator_fee_policy_buy_with(
                &ids.coordinator,
                ids,
                &accounts,
                &data,
                || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                &mut backend,
            )
            .unwrap();
            assert_eq!(event.header.sequence, u64::MAX);
        });
    }

    #[test]
    fn fee_policy_buy_completion_rechecks_receipt_and_write_borrow_before_emission() {
        for variant in 0..6 {
            with_coordinator_buy_accounts(false, false, |original, ids| {
                let mut accounts = buy_cpi_accounts(original);
                let request = receipt_request(0, 0, 0);
                let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
                let invoked = invoke_buy_fixture(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&request),
                    &mut backend,
                )
                .unwrap();
                match variant {
                    1 => {
                        accounts.pop();
                    }
                    2 => **accounts[11].try_borrow_mut_lamports().unwrap() += 1,
                    3 => accounts[3].try_borrow_mut_data().unwrap()[0] ^= 1,
                    4 => accounts[2].is_writable = false,
                    _ => {}
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let held = if variant == 5 {
                    Some(accounts[2].try_borrow_data().unwrap())
                } else {
                    None
                };
                let result = complete_fee_policy_buy_event(
                    if variant == 0 {
                        &ids.engine
                    } else {
                        &ids.coordinator
                    },
                    &accounts,
                    invoked,
                    &buy_event_clock(),
                    |_, _, _| {
                        panic!("Invalid receipt or held write borrow must prevent event emission")
                    },
                );
                assert!(result.is_err(), "variant {variant}");
                if variant == 5 {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                }
                drop(held);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_completion_event_receiver_requires_canonical_signer_and_draft_frame() {
        with_coordinator_buy_accounts(false, false, |original, ids| {
            let accounts = buy_cpi_accounts(original);
            let request = receipt_request(0, 0, 0);
            let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
            let event = execute_coordinator_fee_policy_buy_with(
                &ids.coordinator,
                ids,
                &accounts,
                &buy_cpi_data(&request),
                || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                &mut backend,
            )
            .unwrap();
            let data = event.encode_cpi().unwrap();
            let mut authority = accounts[11].clone();
            authority.is_signer = true;
            assert_eq!(
                process_fee_policy_buy_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &data
                ),
                Ok(())
            );
            assert_eq!(
                process_fee_policy_buy_event_cpi(
                    &ids.engine,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &data
                ),
                Err(RuntimeError::WrongProgram)
            );
            assert!(process_fee_policy_buy_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                &[],
                &data
            )
            .is_err());
            assert!(process_fee_policy_buy_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                &[authority.clone(), authority.clone()],
                &data
            )
            .is_err());
            for variant in 0..4 {
                let mut changed = authority.clone();
                match variant {
                    0 => changed.is_signer = false,
                    1 => changed.is_writable = true,
                    2 => changed.executable = true,
                    _ => changed.key = &WRONG,
                }
                assert!(process_fee_policy_buy_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    &[changed],
                    &data
                )
                .is_err());
            }
            for offset in [0, 8, 16] {
                let mut changed = data.clone();
                changed[offset] ^= 1;
                assert!(process_fee_policy_buy_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    &changed
                )
                .is_err());
            }
            let mut trailing = data.clone();
            trailing.push(0);
            for changed in [
                &data[..data.len() - 1],
                trailing.as_slice(),
                backend.success_return.as_slice(),
            ] {
                assert!(process_fee_policy_buy_event_cpi(
                    &ids.coordinator,
                    &ids.coordinator,
                    core::slice::from_ref(&authority),
                    changed
                )
                .is_err());
            }
        });
    }

    fn coordinator_buy_accounts<'borrow, 'info>(
        accounts: &'borrow [AccountInfo<'info>],
    ) -> FeePolicyBuySettlementAccounts<'borrow, 'info> {
        FeePolicyBuySettlementAccounts {
            gor: buy_gor_accounts(accounts),
            token_program: &accounts[13],
        }
    }

    fn prepare_coordinator_buy_fixture<'info>(
        accounts: &[AccountInfo<'info>],
        pages: &[AccountInfo<'info>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicyBuyQuoteRequest,
    ) -> Result<PreparedFeePolicyBuy, FeePolicyPricingError> {
        prepare_coordinator_fee_policy_buy_with(
            coordinator_buy_accounts(accounts),
            pages,
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
        )
    }

    fn execute_coordinator_buy_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicyBuyQuoteRequest,
    ) -> SettledFeePolicyBuy {
        let mut callee = accounts.to_vec();
        callee[2].is_signer = true;
        let quote = prepare_tokens_fixture(
            &callee,
            &callee[10..12],
            &callee[12],
            &ids.engine,
            &ids.coordinator,
            request,
        )
        .unwrap();
        settle_fee_buy_fixture(
            &callee,
            &callee[10..12],
            ids,
            request,
            |instruction, forwarded, _| {
                if instruction.program_id == solana_system_interface::program::ID {
                    simulate_buy_gor_deposit(forwarded, request.gor_input)
                } else {
                    simulate_buy_token_transfer(forwarded, quote.quote().tokens())
                }
            },
        )
        .unwrap()
    }

    #[test]
    fn coordinator_fee_policy_buy_prepares_read_only_and_reconciles_signed_engine_results() {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            with_coordinator_buy_accounts(token_2022, fee_config, |accounts, ids| {
                let request = if fee_config {
                    receipt_request(41, 250, 7)
                } else {
                    receipt_request(0, 0, 0)
                };
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let mut rent_reads = 0;
                let mut epoch_reads = 0;
                let prepared = prepare_coordinator_fee_policy_buy_with(
                    coordinator_buy_accounts(accounts),
                    &accounts[10..12],
                    ids,
                    &request,
                    || {
                        rent_reads += 1;
                        Ok(solana_sysvar::rent::Rent::default())
                    },
                    || {
                        epoch_reads += 1;
                        Ok(41)
                    },
                )
                .unwrap();
                assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    settle_fee_buy_fixture(
                        accounts,
                        &accounts[10..12],
                        ids,
                        &request,
                        |_, _, _| panic!("Missing Sovereign signature")
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::MissingRequiredSignature).into())
                );
                let expected = prepared.expected_return().clone();
                let settled = execute_coordinator_buy_fixture(accounts, ids, &request);
                assert_eq!(settled.returned(), &expected);
                let after: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let verified = prepared
                    .reconcile(
                        &ids.coordinator,
                        coordinator_buy_accounts(accounts),
                        &accounts[10..12],
                        Some(RuntimeReturn {
                            program: &ids.engine.to_bytes(),
                            data: settled.return_data(),
                        }),
                    )
                    .unwrap();
                assert_eq!(verified.returned(), &expected);
                assert_eq!(
                    verified.verify_current_accounts(
                        &ids.coordinator,
                        coordinator_buy_accounts(accounts),
                        &accounts[10..12]
                    ),
                    Ok(())
                );
                assert_eq!(
                    after,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(bytes(&accounts[2]), before[2].0);
                assert!(!accounts[2].is_signer);
            });
        }
    }

    #[test]
    fn coordinator_fee_policy_buy_rejects_missing_spoofed_stale_and_false_success_returns() {
        for mutation in 0..7 {
            with_coordinator_buy_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let prepared =
                    prepare_coordinator_buy_fixture(accounts, &accounts[10..12], ids, &request)
                        .unwrap();
                let mut data = if mutation == 6 {
                    sovereign_protocol_abi::return_data::encode_engine_return(
                        &accounts[2].key.to_bytes(),
                        &accounts[3].key.to_bytes(),
                        prepared.expected_return(),
                    )
                    .unwrap()
                } else {
                    execute_coordinator_buy_fixture(accounts, ids, &request)
                        .return_data()
                        .to_vec()
                };
                let expected = match mutation {
                    0 => RuntimeError::Return(ReturnError::Missing),
                    1 => RuntimeError::Return(ReturnError::ProgramMismatch),
                    2 => {
                        data = b"SOVCPI\0\x01".to_vec();
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    3 => {
                        data[8] = 1;
                        RuntimeError::Return(ReturnError::VersionMismatch)
                    }
                    4 => {
                        data[12] ^= 1;
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    5 => {
                        data[44] ^= 1;
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    _ => RuntimeError::AccountRelationship,
                };
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let producer = if mutation == 1 {
                    WRONG.to_bytes()
                } else {
                    ids.engine.to_bytes()
                };
                let returned = if mutation == 0 {
                    None
                } else {
                    Some(RuntimeReturn {
                        program: &producer,
                        data: &data,
                    })
                };
                assert_eq!(
                    prepared
                        .reconcile(
                            &ids.coordinator,
                            coordinator_buy_accounts(accounts),
                            &accounts[10..12],
                            returned
                        )
                        .err(),
                    Some(expected.into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn coordinator_fee_policy_buy_checks_policy_cap_every_movement_and_snapshot_field() {
        for offset in [
            80, 94, 176, 178, 186, 194, 202, 210, 218, 226, 234, 242, 250, 258, 260, 268, 276, 284,
            288, 292, 296, 300, 301, 309, 317, 325, 333, 341, 349, 357, 365, 373, 377, 381, 385,
            386,
        ] {
            with_coordinator_buy_accounts(true, true, |accounts, ids| {
                let request = receipt_request(41, 250, 7);
                let prepared =
                    prepare_coordinator_buy_fixture(accounts, &accounts[10..12], ids, &request)
                        .unwrap();
                let settled = execute_coordinator_buy_fixture(accounts, ids, &request);
                let mut data = settled.return_data().to_vec();
                data[offset] ^= 1;
                assert_eq!(
                    prepared
                        .reconcile(
                            &ids.coordinator,
                            coordinator_buy_accounts(accounts),
                            &accounts[10..12],
                            Some(RuntimeReturn {
                                program: &ids.engine.to_bytes(),
                                data: &data
                            })
                        )
                        .err(),
                    Some(RuntimeError::Return(ReturnError::SnapshotMismatch).into())
                );
            });
        }
    }

    #[test]
    fn coordinator_fee_policy_buy_rejects_post_state_bytes_balances_privileges_and_page_changes() {
        for index in [0, 1, 2, 3, 4, 5, 9, 10, 11, 12, 13, 14] {
            for mutation in 0..4 {
                with_coordinator_buy_accounts(false, false, |accounts, ids| {
                    let request = receipt_request(0, 0, 0);
                    let prepared =
                        prepare_coordinator_buy_fixture(accounts, &accounts[10..12], ids, &request)
                            .unwrap();
                    let settled = execute_coordinator_buy_fixture(accounts, ids, &request);
                    let mut infos = accounts.to_vec();
                    match mutation {
                        0 => **infos[index].try_borrow_mut_lamports().unwrap() += 1,
                        1 => infos[index].is_writable = !infos[index].is_writable,
                        2 => infos[index].is_signer = !infos[index].is_signer,
                        _ => {
                            let mut data = infos[index].try_borrow_mut_data().unwrap();
                            if let Some(first) = data.first_mut() {
                                *first ^= 1;
                            } else {
                                drop(data);
                                infos[index].owner = if infos[index].owner == &WRONG {
                                    &solana_system_interface::program::ID
                                } else {
                                    &WRONG
                                };
                            }
                        }
                    }
                    assert_eq!(
                        prepared
                            .reconcile(
                                &ids.coordinator,
                                coordinator_buy_accounts(&infos),
                                &infos[10..12],
                                Some(RuntimeReturn {
                                    program: &ids.engine.to_bytes(),
                                    data: settled.return_data()
                                })
                            )
                            .err(),
                        Some(RuntimeError::AccountRelationship.into())
                    );
                });
            }
        }
    }

    #[test]
    fn coordinator_fee_policy_buy_rechecks_verified_state_and_rejects_wrong_context_or_borrows() {
        for mutation in 0..5 {
            with_coordinator_buy_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let prepared =
                    prepare_coordinator_buy_fixture(accounts, &accounts[10..12], ids, &request)
                        .unwrap();
                let settled = execute_coordinator_buy_fixture(accounts, ids, &request);
                let verified = prepared
                    .reconcile(
                        &ids.coordinator,
                        coordinator_buy_accounts(accounts),
                        &accounts[10..12],
                        Some(RuntimeReturn {
                            program: &ids.engine.to_bytes(),
                            data: settled.return_data(),
                        }),
                    )
                    .unwrap();
                let mut held = None;
                let mut pages = accounts[10..12].to_vec();
                let expected = match mutation {
                    0 => RuntimeError::WrongProgram,
                    1 => {
                        update::<SovereignV2>(&accounts[2], |state| state.event_sequence += 1);
                        RuntimeError::AccountRelationship
                    }
                    2 => {
                        pages.pop();
                        RuntimeError::Metas(MetaError::AccountCount)
                    }
                    3 => {
                        pages.swap(0, 1);
                        RuntimeError::AccountRelationship
                    }
                    _ => {
                        held = Some(accounts[3].try_borrow_mut_data().unwrap());
                        RuntimeError::Program(ProgramError::AccountBorrowFailed)
                    }
                };
                assert_eq!(
                    verified
                        .verify_current_accounts(
                            if mutation == 0 {
                                &ids.engine
                            } else {
                                &ids.coordinator
                            },
                            coordinator_buy_accounts(accounts),
                            &pages
                        )
                        .err(),
                    Some(expected.into())
                );
                drop(held);
            });
        }
    }

    #[test]
    fn coordinator_fee_policy_buy_preflight_rejects_invalid_authority_funding_revision_and_sequence(
    ) {
        for mutation in 0..9 {
            with_coordinator_buy_accounts(false, false, |accounts, ids| {
                let mut infos = accounts.to_vec();
                let mut request = receipt_request(0, 0, 0);
                let expected = match mutation {
                    0 => {
                        infos[2].is_signer = true;
                        RuntimeError::AccountRelationship.into()
                    }
                    1 => {
                        infos[2].is_writable = false;
                        RuntimeError::AccountRelationship.into()
                    }
                    2 => {
                        **infos[0].try_borrow_mut_lamports().unwrap() = request.gor_input - 1;
                        RuntimeError::Program(ProgramError::InsufficientFunds).into()
                    }
                    3 => {
                        infos[0].owner = &WRONG;
                        RuntimeError::Abi(sovereign_protocol_abi::AbiError::OwnerMismatch).into()
                    }
                    4 => {
                        request.expected_revision -= 1;
                        FeePolicyPricingError::RevisionMismatch
                    }
                    5 => {
                        update::<SovereignV2>(&infos[2], |state| state.event_sequence = u64::MAX);
                        RuntimeError::Coordinator(
                            sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
                        )
                        .into()
                    }
                    6 => {
                        update::<ProtocolState>(&infos[1], |state| {
                            state.authorized_trader = WRONG.to_bytes()
                        });
                        RuntimeError::Coordinator(
                            sovereign_protocol_abi::errors::CoordinatorError::UnauthorizedTrader,
                        )
                        .into()
                    }
                    7 => {
                        infos[14].is_writable = true;
                        RuntimeError::WrongProgram.into()
                    }
                    _ => {
                        **infos[4].try_borrow_mut_lamports().unwrap() = u64::MAX;
                        RuntimeError::Program(ProgramError::ArithmeticOverflow).into()
                    }
                };
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    prepare_coordinator_buy_fixture(&infos, &infos[10..12], ids, &request).err(),
                    Some(expected)
                );
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    prepare_coordinator_fee_policy_buy(
                        &ids.engine,
                        coordinator_buy_accounts(&infos),
                        &infos[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    fn settle_fee_buy_fixture<'info>(
        accounts: &[AccountInfo<'info>],
        pages: &[AccountInfo<'info>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicyBuyQuoteRequest,
        invoke: impl FnMut(
            &solana_instruction::Instruction,
            &[AccountInfo<'_>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<SettledFeePolicyBuy, FeePolicyPricingError> {
        settle_fee_policy_buy_with(
            FeePolicyBuySettlementAccounts {
                gor: buy_gor_accounts(accounts),
                token_program: &accounts[13],
            },
            pages,
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            invoke,
        )
    }

    #[test]
    fn fee_policy_buy_settlement_commits_exact_pool_vault_and_page_changes() {
        use sovereign_protocol_abi::accounts::BinArray;
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for page_end in [11, 12] {
                with_buy_funding_accounts(token_2022, fee_config, |accounts, ids| {
                    update::<EnginePoolV2>(&accounts[3], |pool| {
                        pool.cumulative_gross_buy_token_debits = u64::MAX - 1
                    });
                    let request = if fee_config {
                        receipt_request(41, 250, 7)
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    let pages = &accounts[10..page_end];
                    let quoted = prepare_tokens_fixture(
                        accounts,
                        pages,
                        &accounts[12],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                    )
                    .unwrap();
                    let old = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let old_pages: Vec<BinArray> = pages
                        .iter()
                        .map(|page| decode_runtime_account(page, page.key, &ids.engine).unwrap())
                        .collect();
                    let mut calls = Vec::new();
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let settled = settle_fee_policy_buy_with(
                        FeePolicyBuySettlementAccounts {
                            gor: buy_gor_accounts(accounts),
                            token_program: &accounts[13],
                        },
                        pages,
                        ids,
                        &request,
                        || {
                            rent_reads += 1;
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            epoch_reads += 1;
                            Ok(41)
                        },
                        |instruction, forwarded, seeds| {
                            calls.push(instruction.program_id);
                            if instruction.program_id == solana_system_interface::program::ID {
                                assert!(seeds.is_empty());
                                simulate_buy_gor_deposit(forwarded, request.gor_input)
                            } else {
                                simulate_buy_token_transfer(forwarded, quoted.quote().tokens())
                            }
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        calls,
                        [solana_system_interface::program::ID, *accounts[13].key]
                    );
                    assert_eq!((rent_reads, epoch_reads), (1, usize::from(fee_config)));
                    assert_eq!(settled.movements().token_transfer().quote(), quoted.quote());
                    let plan = quoted.quote().plan();
                    let mut expected_pool = old.accounts.pool.clone();
                    expected_pool.spendable_token_reserve -= plan.buy.gross_tokens;
                    expected_pool.outstanding_settled_tokens += plan.buy.gross_tokens;
                    expected_pool.principal_gor_reserve += plan.buy.amounts.principal_gor_spent;
                    expected_pool.unclaimed_creator_fees += plan.buy.amounts.engine_fee;
                    expected_pool.cumulative_creator_fees_accrued += plan.buy.amounts.engine_fee;
                    expected_pool.cumulative_gross_buy_token_debits = u64::MAX;
                    expected_pool.active_bin = u32::from(plan.buy.next_active_bin);
                    assert_eq!(
                        bytes(&accounts[3]),
                        sovereign_protocol_abi::encode_account(&expected_pool).unwrap()
                    );
                    let mut expected_vault = old.gor_vault;
                    expected_vault.accounted_principal_gor = expected_pool.principal_gor_reserve;
                    expected_vault.accounted_creator_fees = expected_pool.unclaimed_creator_fees;
                    assert_eq!(
                        bytes(&accounts[4]),
                        sovereign_protocol_abi::encode_account(&expected_vault).unwrap()
                    );
                    for (account, mut expected_page) in pages.iter().zip(old_pages) {
                        for change in &plan.buy.changes {
                            if u32::from(change.before.index) / 128 == expected_page.page_index {
                                let bin =
                                    &mut expected_page.bins[usize::from(change.before.index % 128)];
                                bin.tokens_remaining = change.after.tokens_remaining;
                                bin.gor_locked = change.after.gor_locked;
                            }
                        }
                        assert_eq!(
                            bytes(account),
                            sovereign_protocol_abi::encode_account(&expected_page).unwrap()
                        );
                    }
                    let after = load_fee_policy_vaults_with_rent(
                        &accounts[2],
                        &accounts[3],
                        &accounts[4],
                        &accounts[5],
                        &accounts[9],
                        ids,
                        || Ok(solana_sysvar::rent::Rent::default()),
                    )
                    .unwrap();
                    assert_eq!(
                        (
                            after.gor_surplus,
                            after.token_surplus,
                            after.token_balances.withheld_tokens
                        ),
                        (
                            old.gor_surplus,
                            old.token_surplus,
                            old.token_balances.withheld_tokens
                        )
                    );
                    assert_eq!(
                        accounts[0].lamports(),
                        before[0].1 - plan.buy.amounts.consumed_gor_input
                    );
                    assert_eq!(
                        accounts[4].lamports(),
                        before[4].1 + plan.buy.amounts.consumed_gor_input
                    );
                    assert!(settled.effective_price() >= settled.pre_fee_price());
                    for index in [0, 1, 2, 6, 7, 8, 9, 12, 13, 14] {
                        if index != 12 {
                            assert_eq!(bytes(&accounts[index]), before[index].0);
                        }
                        if index != 0 {
                            assert_eq!(accounts[index].lamports(), before[index].1);
                        }
                    }
                    if page_end == 11 {
                        assert_eq!(bytes(&accounts[11]), before[11].0);
                    }
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_settlement_checks_accrued_fee_boundary_before_any_cpi() {
        for overflow in [false, true] {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let quoted = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                let fee = quoted.quote().plan().buy.amounts.engine_fee;
                update::<EnginePoolV2>(&accounts[3], |pool| {
                    pool.cumulative_creator_fees_accrued =
                        if overflow { u64::MAX } else { u64::MAX - fee };
                    pool.cumulative_creator_fees_claimed =
                        pool.cumulative_creator_fees_accrued - pool.unclaimed_creator_fees;
                });
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        assert!(!overflow, "Overflow must reject before moving funds");
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)
                        } else {
                            simulate_buy_token_transfer(forwarded, quoted.quote().tokens())
                        }
                    },
                );
                if overflow {
                    assert_eq!(
                        result.err(),
                        Some(RuntimeError::Program(ProgramError::ArithmeticOverflow).into())
                    );
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                } else {
                    assert!(result.is_ok());
                    assert_eq!(
                        load_engine_pool_v2(
                            &accounts[3],
                            &ids.engine,
                            &ids.coordinator,
                            accounts[2].key
                        )
                        .unwrap()
                        .cumulative_creator_fees_accrued,
                        u64::MAX
                    );
                }
            });
        }
    }

    #[test]
    fn fee_policy_buy_settlement_rejects_invalid_preflight_without_cpi_or_writes() {
        for mutation in 0..8 {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let mut infos = accounts.to_vec();
                let mut request = receipt_request(0, 0, 0);
                match mutation {
                    0 => request.expected_revision -= 1,
                    1 => request.min_tokens_out = 0,
                    2 => infos[13].executable = false,
                    3 => infos[14].is_writable = true,
                    4 => infos[3].is_writable = false,
                    5 => infos[2].is_signer = false,
                    6 => update::<sovereign_protocol_abi::accounts::BinArray>(&infos[11], |page| {
                        page.bins[100].original_capacity += 1
                    }),
                    _ => **infos[0].try_borrow_mut_lamports().unwrap() = 0,
                }
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert!(settle_fee_buy_fixture(
                    &infos,
                    &infos[10..12],
                    ids,
                    &request,
                    |_, _, _| panic!("Invalid preflight must not invoke")
                )
                .is_err());
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    settle_fee_policy_buy(
                        &ids.coordinator,
                        FeePolicyBuySettlementAccounts {
                            gor: buy_gor_accounts(&infos),
                            token_program: &infos[13]
                        },
                        &infos[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_settlement_propagates_cpi_errors_without_committing_accounting() {
        for failing_step in [1, 2] {
            with_buy_funding_accounts(true, true, |accounts, ids| {
                let request = receipt_request(41, 250, 7);
                let quoted = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                let trader_before = accounts[0].lamports();
                let mut calls = 0;
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        calls += 1;
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)?;
                        } else {
                            simulate_buy_token_transfer(forwarded, quoted.quote().tokens())?;
                        }
                        if calls == failing_step {
                            Err(ProgramError::Custom(721))
                        } else {
                            Ok(())
                        }
                    },
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Program(ProgramError::Custom(721)).into())
                );
                assert_eq!(calls, failing_step);
                for index in [1, 2, 3, 4, 10, 11] {
                    assert_eq!(bytes(&accounts[index]), before[index]);
                }
                assert_eq!(accounts[0].lamports(), trader_before - request.gor_input);
            });
        }
    }

    #[test]
    fn fee_policy_buy_settlement_acquires_all_write_borrows_before_committing_any_account() {
        for index in [3, 4, 10, 11] {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let quoted = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                let trader_before = accounts[0].lamports();
                let mut held = None;
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)
                        } else {
                            simulate_buy_token_transfer(forwarded, quoted.quote().tokens())?;
                            held = Some(accounts[index].try_borrow_data()?);
                            Ok(())
                        }
                    },
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                for checked in [2, 3, 4, 10, 11] {
                    assert_eq!(bytes(&accounts[checked]), before[checked]);
                }
                assert_eq!(
                    accounts[0].lamports(),
                    trader_before - quoted.quote().plan().buy.amounts.consumed_gor_input
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_settlement_rejects_external_state_changes_and_sysvar_failures() {
        for mutation in 0..5 {
            with_buy_funding_accounts(true, true, |accounts, ids| {
                let request = receipt_request(41, 250, 7);
                let quoted = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap();
                let pool_before = bytes(&accounts[3]);
                let result = settle_fee_buy_fixture(
                    accounts,
                    &accounts[10..12],
                    ids,
                    &request,
                    |instruction, forwarded, _| {
                        if instruction.program_id == solana_system_interface::program::ID {
                            simulate_buy_gor_deposit(forwarded, request.gor_input)
                        } else {
                            simulate_buy_token_transfer(forwarded, quoted.quote().tokens())?;
                            let index = [1, 2, 9, 13, 14][mutation];
                            **accounts[index].try_borrow_mut_lamports()? += 1;
                            Ok(())
                        }
                    },
                );
                assert_eq!(result.err(), Some(RuntimeError::AccountRelationship.into()));
                assert_eq!(bytes(&accounts[3]), pool_before);
            });
        }
        for fail_rent in [false, true] {
            with_buy_funding_accounts(true, true, |accounts, ids| {
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    settle_fee_policy_buy_with(
                        FeePolicyBuySettlementAccounts {
                            gor: buy_gor_accounts(accounts),
                            token_program: &accounts[13]
                        },
                        &accounts[10..12],
                        ids,
                        &receipt_request(41, 250, 7),
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        },
                        |_, _, _| panic!("Sysvar failure before CPI")
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    fn with_buy_funding_accounts(
        token_2022: bool,
        transfer_fee: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        with_buy_transfer_accounts(token_2022, transfer_fee, false, |accounts, ids| {
            let mut records = accounts
                .iter()
                .map(ExpectedPolicyAccount::capture)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            records[0].state.owner = solana_system_interface::program::ID;
            records[0].state.lamports = 2_000_000_000_000;
            records[0].state.data = Some(Vec::new());
            records[4].writable = true;
            records.push(ExpectedPolicyAccount {
                address: solana_system_interface::program::ID,
                signer: false,
                writable: false,
                data_digest: None,
                state: crate::coordinator_sell::ExpectedAccount {
                    owner: WRONG,
                    executable: true,
                    lamports: 1,
                    data: None,
                },
            });
            for record in &mut records {
                record.state.data.get_or_insert_with(Vec::new);
            }
            let infos: Vec<_> = records
                .iter_mut()
                .map(|record| {
                    AccountInfo::new(
                        &record.address,
                        record.signer,
                        record.writable,
                        &mut record.state.lamports,
                        record.state.data.as_mut().unwrap(),
                        &record.state.owner,
                        record.state.executable,
                        0,
                    )
                })
                .collect();
            test(&infos, ids);
        });
    }

    fn buy_gor_accounts<'borrow, 'info>(
        accounts: &'borrow [AccountInfo<'info>],
    ) -> FeePolicyBuyGorAccounts<'borrow, 'info> {
        FeePolicyBuyGorAccounts {
            pricing: pricing_accounts(accounts),
            parties: FeePolicyBuyParties {
                trader: &accounts[0],
                destination: &accounts[12],
            },
            system_program: &accounts[14],
        }
    }

    fn fund_buy_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicyBuyQuoteRequest,
        invoke: impl FnOnce(
            &solana_instruction::Instruction,
            &[AccountInfo<'_>],
        ) -> Result<(), ProgramError>,
    ) -> Result<FundedFeePolicyBuy, FeePolicyPricingError> {
        fund_fee_policy_buy_with(
            buy_gor_accounts(accounts),
            &accounts[10..12],
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            invoke,
        )
    }

    fn simulate_buy_gor_deposit(
        accounts: &[AccountInfo<'_>],
        amount: u64,
    ) -> Result<(), ProgramError> {
        let mut trader = accounts[0].try_borrow_mut_lamports()?;
        let mut vault = accounts[1].try_borrow_mut_lamports()?;
        **trader -= amount;
        **vault += amount;
        Ok(())
    }

    #[test]
    fn fee_policy_buy_funding_deposits_full_input_and_refunds_exact_tiered_remainder_after_tokens()
    {
        for (token_2022, fee_config) in [(false, false), (true, false), (true, true)] {
            for input in [1_000_000, 1_000_000_000_000] {
                with_buy_funding_accounts(token_2022, fee_config, |accounts, ids| {
                    let mut request = if fee_config {
                        receipt_request(41, 250, 7)
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    request.gor_input = input;
                    let expected = prepare_tokens_fixture(
                        accounts,
                        &accounts[10..12],
                        &accounts[12],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                    )
                    .unwrap();
                    let amounts = expected.quote().plan().buy.amounts;
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let mut deposits = 0;
                    let funded =
                        fund_buy_fixture(accounts, ids, &request, |instruction, forwarded| {
                            deposits += 1;
                            let mut data = 2_u32.to_le_bytes().to_vec();
                            data.extend_from_slice(&input.to_le_bytes());
                            assert_eq!(
                                instruction.program_id,
                                solana_system_interface::program::ID
                            );
                            assert_eq!(instruction.data, data);
                            assert_eq!(
                                instruction.accounts,
                                alloc::vec![
                                    solana_instruction::AccountMeta::new(*accounts[0].key, true),
                                    solana_instruction::AccountMeta::new(*accounts[4].key, false),
                                ]
                            );
                            assert_eq!(
                                forwarded
                                    .iter()
                                    .map(|account| *account.key)
                                    .collect::<Vec<_>>(),
                                [0, 4, 14].map(|index| *accounts[index].key)
                            );
                            simulate_buy_gor_deposit(forwarded, input)
                        })
                        .unwrap();
                    assert_eq!(funded.quote(), expected.quote());
                    assert_eq!(funded.amounts(), &amounts);
                    assert_eq!(accounts[0].lamports(), before[0].1 - input);
                    assert_eq!(accounts[4].lamports(), before[4].1 + input);
                    let mut transfers = 0;
                    let transfer =
                        transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                            transfers += 1;
                            simulate_buy_token_transfer(forwarded, expected.quote().tokens())
                        })
                        .unwrap();
                    let movements = funded
                        .refund_after_tokens(
                            &ids.engine,
                            &buy_gor_accounts(accounts),
                            &accounts[10..12],
                            transfer,
                        )
                        .unwrap();
                    assert_eq!((deposits, transfers), (1, 1));
                    assert_eq!(movements.token_transfer().quote(), expected.quote());
                    assert_eq!(movements.gor_transfer().amounts, amounts);
                    assert_eq!(movements.gor_transfer().gross_gor_transferred, input);
                    assert_eq!(
                        accounts[0].lamports(),
                        before[0].1 - amounts.consumed_gor_input
                    );
                    assert_eq!(
                        accounts[4].lamports(),
                        before[4].1 + amounts.consumed_gor_input
                    );
                    assert_eq!(
                        amounts.consumed_gor_input + amounts.refunded_gor_input,
                        input
                    );
                    if input == 1_000_000_000_000 {
                        assert!(amounts.refunded_gor_input > 0);
                    }
                    for (index, account) in accounts.iter().enumerate() {
                        if index != 5 && index != 12 {
                            assert_eq!(bytes(account), before[index].0);
                        }
                        if index != 0 && index != 4 {
                            assert_eq!(account.lamports(), before[index].1);
                        }
                    }
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_funding_rejects_unfunded_invalid_roles_and_stale_quotes_before_cpi() {
        for mutation in 0..11 {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let mut infos = accounts.to_vec();
                let mut request = receipt_request(0, 0, 0);
                let expected = match mutation {
                    0 => {
                        **infos[0].try_borrow_mut_lamports().unwrap() = request.gor_input - 1;
                        RuntimeError::Program(ProgramError::InsufficientFunds).into()
                    }
                    1 => {
                        infos[0].owner = &WRONG;
                        RuntimeError::Abi(sovereign_protocol_abi::AbiError::OwnerMismatch).into()
                    }
                    2 => {
                        infos[4].is_writable = false;
                        RuntimeError::Program(ProgramError::InvalidAccountData).into()
                    }
                    3 => {
                        infos[3].is_writable = false;
                        RuntimeError::Program(ProgramError::InvalidAccountData).into()
                    }
                    4 => {
                        infos[0].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    5 => {
                        infos[2].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    6 => {
                        infos[14].executable = false;
                        RuntimeError::WrongProgram.into()
                    }
                    7 => {
                        infos[14].is_writable = true;
                        RuntimeError::WrongProgram.into()
                    }
                    8 => {
                        request.expected_revision -= 1;
                        FeePolicyPricingError::RevisionMismatch
                    }
                    9 => {
                        **infos[4].try_borrow_mut_lamports().unwrap() = u64::MAX;
                        RuntimeError::Program(ProgramError::ArithmeticOverflow).into()
                    }
                    _ => {
                        request.min_tokens_out = u64::MAX;
                        RuntimeError::BuySlippageExceeded.into()
                    }
                };
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    fund_buy_fixture(&infos, ids, &request, |_, _| panic!(
                        "Rejected before deposit"
                    ))
                    .err(),
                    Some(expected)
                );
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    fund_fee_policy_buy(
                        &ids.coordinator,
                        buy_gor_accounts(&infos),
                        &infos[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_funding_rejects_false_success_and_protected_state_drift() {
        for mutation in 0..13 {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let result = fund_buy_fixture(accounts, ids, &request, |_, forwarded| {
                    if mutation == 0 {
                        return Ok(());
                    }
                    simulate_buy_gor_deposit(
                        forwarded,
                        request.gor_input - u64::from(mutation == 1),
                    )?;
                    if mutation >= 2 {
                        let index = [0, 1, 2, 3, 4, 5, 9, 10, 11, 12, 14][mutation - 2];
                        if [0, 4, 14].contains(&index) {
                            **accounts[index].try_borrow_mut_lamports()? += 1;
                        } else {
                            accounts[index].try_borrow_mut_data()?[0] ^= 1;
                        }
                    }
                    Ok(())
                });
                assert!(result.is_err());
            });
        }
    }

    #[test]
    fn fee_policy_buy_funding_refund_requires_matching_receipt_and_unchanged_accounts() {
        for mutation in 0..14 {
            with_buy_funding_accounts(true, true, |accounts, ids| {
                let request = receipt_request(41, 250, 7);
                let funded = fund_buy_fixture(accounts, ids, &request, |_, forwarded| {
                    simulate_buy_gor_deposit(forwarded, request.gor_input)
                })
                .unwrap();
                let tokens = funded.quote().tokens();
                let mut transfer =
                    transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                        simulate_buy_token_transfer(forwarded, tokens)
                    })
                    .unwrap();
                let expected = if mutation == 0 {
                    transfer.buy.tokens.quote.policy_revision += 1;
                    RuntimeError::TokenSettlementMismatch.into()
                } else if mutation == 1 {
                    RuntimeError::WrongProgram.into()
                } else if mutation == 2 {
                    RuntimeError::Metas(MetaError::AccountCount).into()
                } else {
                    let index = [0, 1, 2, 3, 4, 5, 9, 10, 11, 12, 14][mutation - 3];
                    if [0, 4, 14].contains(&index) {
                        **accounts[index].try_borrow_mut_lamports().unwrap() += 1;
                    } else {
                        accounts[index].try_borrow_mut_data().unwrap()[0] ^= 1;
                    }
                    RuntimeError::AccountRelationship.into()
                };
                let balances = (accounts[0].lamports(), accounts[4].lamports());
                let result = funded.refund_after_tokens(
                    if mutation == 1 {
                        &ids.coordinator
                    } else {
                        &ids.engine
                    },
                    &buy_gor_accounts(accounts),
                    if mutation == 2 {
                        &accounts[10..11]
                    } else {
                        &accounts[10..12]
                    },
                    transfer,
                );
                assert_eq!(result.err(), Some(expected));
                assert_eq!((accounts[0].lamports(), accounts[4].lamports()), balances);
            });
        }
    }

    #[test]
    fn fee_policy_buy_funding_refund_borrow_failure_does_not_apply_half_a_refund() {
        for index in [0, 4] {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let funded = fund_buy_fixture(accounts, ids, &request, |_, forwarded| {
                    simulate_buy_gor_deposit(forwarded, request.gor_input)
                })
                .unwrap();
                assert!(funded.amounts().refunded_gor_input > 0);
                let tokens = funded.quote().tokens();
                let transfer = transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, tokens)
                })
                .unwrap();
                let balances = (accounts[0].lamports(), accounts[4].lamports());
                let held = accounts[index].try_borrow_lamports().unwrap();
                assert_eq!(
                    funded
                        .refund_after_tokens(
                            &ids.engine,
                            &buy_gor_accounts(accounts),
                            &accounts[10..12],
                            transfer
                        )
                        .err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(held);
                assert_eq!((accounts[0].lamports(), accounts[4].lamports()), balances);
            });
        }
    }

    #[test]
    fn fee_policy_buy_funding_propagates_cpi_failures_without_simulating_rollback() {
        for fail_deposit in [false, true] {
            with_buy_funding_accounts(false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let before = (accounts[0].lamports(), accounts[4].lamports());
                let funded = fund_buy_fixture(accounts, ids, &request, |_, forwarded| {
                    simulate_buy_gor_deposit(forwarded, request.gor_input)?;
                    if fail_deposit {
                        Err(ProgramError::Custom(719))
                    } else {
                        Ok(())
                    }
                });
                if fail_deposit {
                    assert_eq!(
                        funded.err(),
                        Some(RuntimeError::Program(ProgramError::Custom(719)).into())
                    );
                } else {
                    let funded = funded.unwrap();
                    let tokens = funded.quote().tokens();
                    assert_eq!(
                        transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                            simulate_buy_token_transfer(forwarded, tokens)?;
                            Err(ProgramError::Custom(720))
                        })
                        .err(),
                        Some(RuntimeError::Program(ProgramError::Custom(720)).into())
                    );
                }
                assert_eq!(
                    (accounts[0].lamports(), accounts[4].lamports()),
                    (before.0 - request.gor_input, before.1 + request.gor_input)
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_funding_handles_zero_refund_and_single_sysvar_reads() {
        with_buy_funding_accounts(true, true, |accounts, ids| {
            let mut request = receipt_request(41, 250, 7);
            let quoted = prepare_tokens_fixture(
                accounts,
                &accounts[10..12],
                &accounts[12],
                &ids.engine,
                &ids.coordinator,
                &request,
            )
            .unwrap();
            request.gor_input = quoted.quote().plan().buy.amounts.consumed_gor_input;
            let mut rent_reads = 0;
            let mut epoch_reads = 0;
            let funded = fund_fee_policy_buy_with(
                buy_gor_accounts(accounts),
                &accounts[10..12],
                ids,
                &request,
                || {
                    rent_reads += 1;
                    Ok(solana_sysvar::rent::Rent::default())
                },
                || {
                    epoch_reads += 1;
                    Ok(41)
                },
                |_, forwarded| simulate_buy_gor_deposit(forwarded, request.gor_input),
            )
            .unwrap();
            assert_eq!((rent_reads, epoch_reads), (1, 1));
            assert_eq!(funded.amounts().refunded_gor_input, 0);
            let tokens = funded.quote().tokens();
            let transfer = transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                simulate_buy_token_transfer(forwarded, tokens)
            })
            .unwrap();
            let balances = (accounts[0].lamports(), accounts[4].lamports());
            let movements = funded
                .refund_after_tokens(
                    &ids.engine,
                    &buy_gor_accounts(accounts),
                    &accounts[10..12],
                    transfer,
                )
                .unwrap();
            assert_eq!(movements.gor_transfer().amounts.refunded_gor_input, 0);
            assert_eq!((accounts[0].lamports(), accounts[4].lamports()), balances);
        });
        for fail_rent in [false, true] {
            with_buy_funding_accounts(true, true, |accounts, ids| {
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    fund_fee_policy_buy_with(
                        buy_gor_accounts(accounts),
                        &accounts[10..12],
                        ids,
                        &receipt_request(41, 250, 7),
                        || if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            assert!(!fail_rent);
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        },
                        |_, _| panic!("Sysvar failure before funding")
                    )
                    .err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    fn with_buy_transfer_accounts(
        token_2022: bool,
        transfer_fee: bool,
        associated: bool,
        test: impl FnOnce(&[AccountInfo<'_>], &crate::dispatch::ProgramIds),
    ) {
        with_buy_token_accounts(token_2022, transfer_fee, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                authorize_buy_fixture(accounts);
                if transfer_fee {
                    install_quote_transfer_fee(accounts, 250, 7);
                }
                with_buy_destination(accounts, associated, |destination| {
                    let mut records = accounts
                        .iter()
                        .map(ExpectedPolicyAccount::capture)
                        .chain(pages.iter().map(ExpectedPolicyAccount::capture))
                        .chain(core::iter::once(ExpectedPolicyAccount::capture(
                            destination,
                        )))
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                    records.push(ExpectedPolicyAccount {
                        address: *accounts[5].owner,
                        signer: false,
                        writable: false,
                        data_digest: None,
                        state: crate::coordinator_sell::ExpectedAccount {
                            owner: WRONG,
                            executable: true,
                            lamports: 1,
                            data: None,
                        },
                    });
                    records[0].writable = true;
                    records[2].signer = true;
                    records[4].writable = true;
                    for record in &mut records {
                        record.state.data.get_or_insert_with(Vec::new);
                    }
                    let infos: Vec<_> = records
                        .iter_mut()
                        .map(|record| {
                            AccountInfo::new(
                                &record.address,
                                record.signer,
                                record.writable,
                                &mut record.state.lamports,
                                record.state.data.as_mut().unwrap(),
                                &record.state.owner,
                                record.state.executable,
                                0,
                            )
                        })
                        .collect();
                    test(
                        &infos,
                        &crate::dispatch::ProgramIds {
                            engine: *engine,
                            coordinator: *coordinator,
                        },
                    );
                });
            });
        });
    }

    fn buy_transfer_accounts<'borrow, 'info>(
        accounts: &'borrow [AccountInfo<'info>],
    ) -> FeePolicyBuyTransferAccounts<'borrow, 'info> {
        FeePolicyBuyTransferAccounts {
            pricing: pricing_accounts(accounts),
            parties: FeePolicyBuyParties {
                trader: &accounts[0],
                destination: &accounts[12],
            },
            token_program: &accounts[13],
        }
    }

    fn transfer_buy_fixture(
        accounts: &[AccountInfo<'_>],
        ids: &crate::dispatch::ProgramIds,
        request: &FeePolicyBuyQuoteRequest,
        invoke: impl FnOnce(
            &solana_instruction::Instruction,
            &[AccountInfo<'_>],
            &[&[&[u8]]],
        ) -> Result<(), ProgramError>,
    ) -> Result<VerifiedFeePolicyBuyTransfer, FeePolicyPricingError> {
        transfer_fee_policy_buy_tokens_with(
            buy_transfer_accounts(accounts),
            &accounts[10..12],
            ids,
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
            invoke,
        )
    }

    fn simulate_buy_token_transfer(
        accounts: &[AccountInfo<'_>],
        amounts: crate::transfer_fee::TokenTransferAmounts,
    ) -> Result<(), ProgramError> {
        use solana_program_pack::Pack;
        use spl_token_2022::{
            extension::{
                transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
            },
            state::Account,
        };
        let source = Account::unpack(&accounts[0].try_borrow_data()?[..Account::LEN])?.amount;
        let destination = Account::unpack(&accounts[2].try_borrow_data()?[..Account::LEN])?.amount;
        crate::token_transfer::tests::set_token_amount(&accounts[0], source - amounts.gross)?;
        crate::token_transfer::tests::set_token_amount(&accounts[2], destination + amounts.net)?;
        if amounts.withheld != 0 {
            let mut data = accounts[2].try_borrow_mut_data()?;
            let mut state = StateWithExtensionsMut::<Account>::unpack(&mut data)?;
            let fee = state.get_extension_mut::<TransferFeeAmount>()?;
            fee.withheld_amount = (u64::from(fee.withheld_amount) + amounts.withheld).into();
        }
        Ok(())
    }

    #[test]
    fn fee_policy_buy_transfer_signs_one_aggregate_checked_transfer_and_preserves_other_state() {
        for (token_2022, fee_config, zero_fee) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            for associated in [false, true] {
                with_buy_transfer_accounts(token_2022, fee_config, associated, |accounts, ids| {
                    if zero_fee {
                        install_quote_transfer_fee(accounts, 0, 0);
                    }
                    update_destination(&accounts[12], |base| {
                        base.delegate = Some(WRONG).into();
                        base.delegated_amount = 9;
                        base.close_authority = Some(WRONG).into();
                    });
                    let request = if fee_config {
                        receipt_request(
                            41,
                            if zero_fee { 0 } else { 250 },
                            if zero_fee { 0 } else { 7 },
                        )
                    } else {
                        receipt_request(0, 0, 0)
                    };
                    let expected = prepare_tokens_fixture(
                        accounts,
                        &accounts[10..12],
                        &accounts[12],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                    )
                    .unwrap();
                    let amounts = expected.quote().tokens();
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let pool = load_engine_pool_v2(
                        &accounts[3],
                        &ids.engine,
                        &ids.coordinator,
                        accounts[2].key,
                    )
                    .unwrap();
                    let mut calls = 0;
                    let mut rent_reads = 0;
                    let mut epoch_reads = 0;
                    let verified = transfer_fee_policy_buy_tokens_with(
                        buy_transfer_accounts(accounts),
                        &accounts[10..12],
                        ids,
                        &request,
                        || {
                            rent_reads += 1;
                            Ok(solana_sysvar::rent::Rent::default())
                        },
                        || {
                            epoch_reads += 1;
                            Ok(41)
                        },
                        |instruction, forwarded, seeds| {
                            calls += 1;
                            assert_eq!(instruction.program_id, *accounts[13].key);
                            assert_eq!(
                                instruction.accounts,
                                alloc::vec![
                                    solana_instruction::AccountMeta::new(*accounts[5].key, false),
                                    solana_instruction::AccountMeta::new_readonly(
                                        *accounts[9].key,
                                        false
                                    ),
                                    solana_instruction::AccountMeta::new(*accounts[12].key, false),
                                    solana_instruction::AccountMeta::new_readonly(
                                        *accounts[3].key,
                                        true
                                    ),
                                ]
                            );
                            assert_eq!(
                                forwarded
                                    .iter()
                                    .map(|account| *account.key)
                                    .collect::<Vec<_>>(),
                                [5, 9, 12, 3, 13].map(|index| *accounts[index].key)
                            );
                            let bump = [pool.bump];
                            let expected_seeds: &[&[u8]] =
                                &[b"engine_pool", &pool.sovereign, &bump];
                            assert_eq!(seeds, &[expected_seeds]);
                            let mut data = if fee_config {
                                alloc::vec![26, 1]
                            } else {
                                alloc::vec![12]
                            };
                            data.extend_from_slice(&amounts.gross.to_le_bytes());
                            data.push(pool.token_decimals);
                            if fee_config {
                                data.extend_from_slice(&amounts.withheld.to_le_bytes());
                            }
                            assert_eq!(instruction.data, data);
                            simulate_buy_token_transfer(forwarded, amounts)
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        (calls, rent_reads, epoch_reads),
                        (1, 1, usize::from(fee_config))
                    );
                    assert_eq!(verified.trader(), accounts[0].key);
                    assert_eq!(verified.quote(), expected.quote());
                    for (index, account) in accounts.iter().enumerate() {
                        assert_eq!(account.lamports(), before[index].1);
                        if index != 5 && index != 12 {
                            assert_eq!(bytes(account), before[index].0);
                        }
                    }
                    let destination = crate::token_vault::load_wallet_token_snapshot(
                        &accounts[12],
                        &accounts[9],
                        &crate::token_vault::ExpectedWalletTokenAccount {
                            address: *accounts[12].key,
                            mint: *accounts[9].key,
                            authority: *accounts[0].key,
                            token_program: *accounts[13].key,
                            kind: crate::token_vault::WalletTokenAccountKind::Trader,
                        },
                    )
                    .unwrap();
                    assert_eq!(destination.balances.spendable_tokens, 100 + amounts.net);
                    assert_eq!(
                        destination.balances.withheld_tokens,
                        if fee_config { 17 + amounts.withheld } else { 0 }
                    );
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_transfer_rejects_false_success_and_inexact_token_changes() {
        for mutation in 0..8 {
            with_buy_transfer_accounts(true, true, false, |accounts, ids| {
                let request = receipt_request(41, 250, 7);
                let amounts = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap()
                .quote()
                .tokens();
                let result = transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                    if mutation == 0 {
                        return Ok(());
                    }
                    let mut incorrect = amounts;
                    match mutation {
                        1 => incorrect.gross -= 1,
                        2 => incorrect.net = amounts.gross,
                        3 => incorrect.withheld = 0,
                        4 => incorrect.net -= 1,
                        _ => (),
                    }
                    simulate_buy_token_transfer(forwarded, incorrect)?;
                    match mutation {
                        5 => update_destination(&forwarded[2], |base| base.owner = WRONG),
                        6 => update_destination(&forwarded[2], |base| {
                            base.close_authority = Some(WRONG).into()
                        }),
                        7 => update_destination(&forwarded[0], |base| {
                            base.delegate = Some(WRONG).into();
                            base.delegated_amount = 1;
                        }),
                        _ => (),
                    }
                    Ok(())
                });
                assert_eq!(result.err(), Some(RuntimeError::AccountRelationship.into()));
            });
        }
    }

    #[test]
    fn fee_policy_buy_transfer_rejects_protected_bytes_lamports_and_owners_after_cpi() {
        for index in [0, 1, 2, 3, 4, 5, 9, 10, 11, 12, 13] {
            for mutation in 0..3 {
                with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                    let request = receipt_request(0, 0, 0);
                    let amounts = prepare_tokens_fixture(
                        accounts,
                        &accounts[10..12],
                        &accounts[12],
                        &ids.engine,
                        &ids.coordinator,
                        &request,
                    )
                    .unwrap()
                    .quote()
                    .tokens();
                    let result =
                        transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                            simulate_buy_token_transfer(forwarded, amounts)?;
                            match mutation {
                                0 => **accounts[index].try_borrow_mut_lamports()? += 1,
                                1 => {
                                    let owner = if accounts[index].owner == &ids.engine {
                                        ids.coordinator
                                    } else {
                                        ids.engine
                                    };
                                    accounts[index].assign(&owner);
                                }
                                _ => {
                                    let mut data = accounts[index].try_borrow_mut_data()?;
                                    if let Some(first) = data.first_mut() {
                                        *first ^= 1;
                                    } else {
                                        **accounts[index].try_borrow_mut_lamports()? += 1;
                                    }
                                }
                            }
                            Ok(())
                        });
                    assert_eq!(result.err(), Some(RuntimeError::AccountRelationship.into()));
                });
            }
        }
    }

    #[test]
    fn fee_policy_buy_transfer_rejects_invalid_authority_program_and_stale_preflight_before_cpi() {
        for mutation in 0..12 {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                let mut infos = accounts.to_vec();
                let mut request = receipt_request(0, 0, 0);
                let expected = match mutation {
                    0 => {
                        infos[2].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    1 => {
                        infos[0].is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                    }
                    2 => {
                        infos[13].executable = false;
                        RuntimeError::WrongProgram.into()
                    }
                    3 => {
                        infos[13].key = &WRONG;
                        RuntimeError::WrongProgram.into()
                    }
                    4 => {
                        infos[13].is_writable = true;
                        RuntimeError::WrongProgram.into()
                    }
                    5 => {
                        infos[5].is_writable = false;
                        RuntimeError::TokenAccountPolicy.into()
                    }
                    6 => {
                        infos[12].is_signer = true;
                        RuntimeError::TokenAccountPolicy.into()
                    }
                    7 => {
                        request.expected_revision -= 1;
                        FeePolicyPricingError::RevisionMismatch
                    }
                    8 => {
                        request.transfer_fee.epoch = 41;
                        RuntimeError::TransferFeeQuoteStale.into()
                    }
                    9 => {
                        update::<ProtocolState>(&infos[1], |state| {
                            state.authorized_trader = WRONG.to_bytes()
                        });
                        RuntimeError::Coordinator(
                            sovereign_protocol_abi::errors::CoordinatorError::UnauthorizedTrader,
                        )
                        .into()
                    }
                    10 => {
                        request.min_tokens_out = u64::MAX;
                        RuntimeError::BuySlippageExceeded.into()
                    }
                    _ => {
                        update_destination(&infos[12], |base| base.owner = WRONG);
                        RuntimeError::AccountRelationship.into()
                    }
                };
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    transfer_buy_fixture(&infos, ids, &request, |_, _, _| panic!(
                        "Invalid preflight must not invoke"
                    ))
                    .err(),
                    Some(expected)
                );
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    transfer_fee_policy_buy_tokens(
                        &ids.coordinator,
                        buy_transfer_accounts(&infos),
                        &infos[10..12],
                        ids,
                        &request
                    )
                    .err(),
                    Some(RuntimeError::WrongProgram.into())
                );
            });
        }
    }

    #[test]
    fn fee_policy_buy_transfer_propagates_cpi_errors_and_post_cpi_borrow_failures_without_mock_rollback(
    ) {
        for borrow_failure in [false, true] {
            with_buy_transfer_accounts(false, false, false, |accounts, ids| {
                let request = receipt_request(0, 0, 0);
                let amounts = prepare_tokens_fixture(
                    accounts,
                    &accounts[10..12],
                    &accounts[12],
                    &ids.engine,
                    &ids.coordinator,
                    &request,
                )
                .unwrap()
                .quote()
                .tokens();
                let source_before = bytes(&accounts[5]);
                let mut held = None;
                let result = transfer_buy_fixture(accounts, ids, &request, |_, forwarded, _| {
                    simulate_buy_token_transfer(forwarded, amounts)?;
                    if borrow_failure {
                        held = Some(accounts[1].try_borrow_mut_data()?);
                        Ok(())
                    } else {
                        Err(ProgramError::Custom(712))
                    }
                });
                assert_eq!(
                    result.err(),
                    Some(
                        RuntimeError::Program(if borrow_failure {
                            ProgramError::AccountBorrowFailed
                        } else {
                            ProgramError::Custom(712)
                        })
                        .into()
                    )
                );
                drop(held);
                assert_ne!(bytes(&accounts[5]), source_before);
            });
        }
    }

    #[test]
    fn fee_policy_buy_transfer_propagates_sysvar_failures_without_invocation_or_writes() {
        for fail_rent in [false, true] {
            with_buy_transfer_accounts(true, true, false, |accounts, ids| {
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                let result = transfer_fee_policy_buy_tokens_with(
                    buy_transfer_accounts(accounts),
                    &accounts[10..12],
                    ids,
                    &receipt_request(41, 250, 7),
                    || {
                        if fail_rent {
                            Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                        } else {
                            Ok(solana_sysvar::rent::Rent::default())
                        }
                    },
                    || {
                        assert!(!fail_rent);
                        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    },
                    |_, _, _| panic!("Sysvar failure must not invoke"),
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                );
                assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
            });
        }
    }

    fn authorize_buy_fixture(accounts: &[AccountInfo<'_>]) {
        update::<ProtocolState>(&accounts[1], |state| {
            state.authorized_trader = accounts[0].key.to_bytes()
        });
        update::<SovereignV2>(&accounts[2], |state| {
            state.trading_mode = sovereign_protocol_abi::accounts::TradingMode::Restricted
        });
    }

    fn authorized_buy_fixture(
        accounts: &[AccountInfo<'_>],
        pages: &[AccountInfo<'_>],
        trader: &AccountInfo<'_>,
        destination: &AccountInfo<'_>,
        engine: &Pubkey,
        coordinator: &Pubkey,
        request: &FeePolicyBuyQuoteRequest,
    ) -> Result<AuthorizedFeePolicyBuy, FeePolicyPricingError> {
        prepare_authorized_fee_policy_buy_with(
            pricing_accounts(accounts),
            pages,
            FeePolicyBuyParties {
                trader,
                destination,
            },
            &crate::dispatch::ProgramIds {
                engine: *engine,
                coordinator: *coordinator,
            },
            request,
            || Ok(solana_sysvar::rent::Rent::default()),
            || Ok(41),
        )
    }

    #[test]
    fn fee_policy_authorized_buy_binds_signer_to_destination_without_mutation() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_buy_token_accounts(token_2022, transfer_fee, |accounts, engine, coordinator| {
                with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                    authorize_buy_fixture(accounts);
                    if transfer_fee {
                        install_quote_transfer_fee(accounts, 250, 7);
                    }
                    with_buy_destination(accounts, true, |destination| {
                        let mut trader = accounts[0].clone();
                        trader.is_writable = true;
                        let request = if transfer_fee {
                            receipt_request(41, 250, 7)
                        } else {
                            receipt_request(0, 0, 0)
                        };
                        let before: Vec<_> = accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .chain(
                                pages
                                    .iter()
                                    .map(|account| (bytes(account), account.lamports())),
                            )
                            .chain(core::iter::once((
                                bytes(destination),
                                destination.lamports(),
                            )))
                            .collect();
                        let authorized = authorized_buy_fixture(
                            accounts,
                            pages,
                            &trader,
                            destination,
                            engine,
                            coordinator,
                            &request,
                        )
                        .unwrap();
                        assert_eq!(authorized.trader(), trader.key);
                        assert_eq!(
                            authorized.token_preflight(),
                            &prepare_tokens_fixture(
                                accounts,
                                pages,
                                destination,
                                engine,
                                coordinator,
                                &request
                            )
                            .unwrap()
                        );
                        assert_eq!(
                            before,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .chain(
                                    pages
                                        .iter()
                                        .map(|account| (bytes(account), account.lamports()))
                                )
                                .chain(core::iter::once((
                                    bytes(destination),
                                    destination.lamports()
                                )))
                                .collect::<Vec<_>>()
                        );
                    });
                });
            });
        }
    }

    #[test]
    fn fee_policy_authorized_buy_matches_frozen_public_and_restricted_access_rules() {
        use sovereign_protocol_abi::{accounts::TradingMode, errors::CoordinatorError};
        with_buy_token_accounts(false, false, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                with_buy_destination(accounts, false, |destination| {
                    let mut trader = accounts[0].clone();
                    trader.is_writable = true;
                    for mode in [TradingMode::Public, TradingMode::Restricted] {
                        for configured in [[0; 32], WRONG.to_bytes(), trader.key.to_bytes()] {
                            update::<ProtocolState>(&accounts[1], |state| {
                                state.authorized_trader = configured
                            });
                            update::<SovereignV2>(&accounts[2], |state| state.trading_mode = mode);
                            let mut rent_reads = 0;
                            let result = prepare_authorized_fee_policy_buy_with(
                                pricing_accounts(accounts),
                                pages,
                                FeePolicyBuyParties {
                                    trader: &trader,
                                    destination,
                                },
                                &crate::dispatch::ProgramIds {
                                    engine: *engine,
                                    coordinator: *coordinator,
                                },
                                &receipt_request(0, 0, 0),
                                || {
                                    rent_reads += 1;
                                    Ok(solana_sysvar::rent::Rent::default())
                                },
                                || panic!("Fee-free mint"),
                            );
                            if configured == [0; 32] {
                                assert_eq!(
                                    result.err(),
                                    Some(
                                        RuntimeError::Coordinator(
                                            CoordinatorError::InvalidAuthorizedTrader
                                        )
                                        .into()
                                    )
                                );
                                assert_eq!(rent_reads, 0);
                            } else if mode == TradingMode::Restricted
                                && configured != trader.key.to_bytes()
                            {
                                assert_eq!(
                                    result.err(),
                                    Some(
                                        RuntimeError::Coordinator(
                                            CoordinatorError::UnauthorizedTrader
                                        )
                                        .into()
                                    )
                                );
                                assert_eq!(rent_reads, 0);
                            } else {
                                assert!(result.is_ok());
                                assert_eq!(rent_reads, 1);
                            }
                        }
                    }
                });
            });
        });
    }

    #[test]
    fn fee_policy_authorized_buy_rejects_wrong_program_unsigned_and_redirected_traders() {
        with_buy_token_accounts(false, false, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                authorize_buy_fixture(accounts);
                with_buy_destination(accounts, false, |destination| {
                    let mut trader = accounts[0].clone();
                    trader.is_writable = true;
                    let ids = crate::dispatch::ProgramIds {
                        engine: *engine,
                        coordinator: *coordinator,
                    };
                    let request = receipt_request(0, 0, 0);
                    assert_eq!(
                        prepare_authorized_fee_policy_buy(
                            &WRONG,
                            pricing_accounts(accounts),
                            pages,
                            FeePolicyBuyParties {
                                trader: &trader,
                                destination
                            },
                            &ids,
                            &request,
                        )
                        .err(),
                        Some(RuntimeError::WrongProgram.into())
                    );
                    for mutation in 0..3 {
                        let mut forged = trader.clone();
                        match mutation {
                            0 => forged.is_signer = false,
                            1 => forged.is_writable = false,
                            _ => forged.executable = true,
                        }
                        let result = prepare_authorized_fee_policy_buy_with(
                            pricing_accounts(accounts),
                            pages,
                            FeePolicyBuyParties {
                                trader: &forged,
                                destination,
                            },
                            &ids,
                            &request,
                            || panic!("Invalid trader before rent"),
                            || panic!("Invalid trader before epoch"),
                        );
                        assert_eq!(
                            result.err(),
                            Some(if mutation == 0 {
                                RuntimeError::Program(ProgramError::MissingRequiredSignature).into()
                            } else {
                                RuntimeError::AccountRelationship.into()
                            })
                        );
                    }
                    update::<SovereignV2>(&accounts[2], |state| {
                        state.trading_mode = sovereign_protocol_abi::accounts::TradingMode::Public
                    });
                    let mut other = trader.clone();
                    other.key = &WRONG;
                    assert_eq!(
                        authorized_buy_fixture(
                            accounts,
                            pages,
                            &other,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(RuntimeError::AccountRelationship.into())
                    );
                    update_destination(destination, |base| base.owner = WRONG);
                    assert_eq!(
                        authorized_buy_fixture(
                            accounts,
                            pages,
                            &trader,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(RuntimeError::AccountRelationship.into())
                    );
                });
            });
        });
    }

    #[test]
    fn fee_policy_authorized_buy_rechecks_permission_pause_lifecycle_and_event_capacity() {
        use sovereign_protocol_abi::errors::CoordinatorError;
        with_buy_token_accounts(false, false, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                authorize_buy_fixture(accounts);
                with_buy_destination(accounts, false, |destination| {
                    let mut trader = accounts[0].clone();
                    trader.is_writable = true;
                    let request = receipt_request(0, 0, 0);
                    let prepared = authorized_buy_fixture(
                        accounts,
                        pages,
                        &trader,
                        destination,
                        engine,
                        coordinator,
                        &request,
                    )
                    .unwrap();
                    let original: Vec<_> = accounts.iter().map(bytes).collect();
                    for mutation in 0..6 {
                        let expected = match mutation {
                            0 => {
                                update::<ProtocolState>(&accounts[1], |state| {
                                    state.authorized_trader = WRONG.to_bytes()
                                });
                                CoordinatorError::UnauthorizedTrader
                            }
                            1 => {
                                update::<ProtocolState>(&accounts[1], |state| {
                                    state.globally_paused = true
                                });
                                CoordinatorError::ProtocolPaused
                            }
                            2 => {
                                update::<SovereignV2>(&accounts[2], |state| {
                                    state.lifecycle = Lifecycle::Paused
                                });
                                CoordinatorError::SovereignPaused
                            }
                            3 => {
                                update::<SovereignV2>(&accounts[2], |state| {
                                    state.lifecycle = Lifecycle::Closed
                                });
                                CoordinatorError::SovereignClosed
                            }
                            4 => {
                                update::<SovereignV2>(&accounts[2], |state| {
                                    state.event_sequence = u64::MAX
                                });
                                CoordinatorError::EventSequenceOverflow
                            }
                            _ => {
                                update::<ProtocolState>(&accounts[1], |state| {
                                    state.authorized_trader = [0; 32]
                                });
                                CoordinatorError::InvalidAuthorizedTrader
                            }
                        };
                        let before: Vec<_> = accounts.iter().map(bytes).collect();
                        assert_eq!(
                            authorized_buy_fixture(
                                accounts,
                                pages,
                                &trader,
                                destination,
                                engine,
                                coordinator,
                                &request
                            )
                            .err(),
                            Some(RuntimeError::Coordinator(expected).into())
                        );
                        assert_eq!(before, accounts.iter().map(bytes).collect::<Vec<_>>());
                        for (account, data) in accounts.iter().zip(&original) {
                            account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                        }
                    }
                    update::<SovereignV2>(&accounts[2], |state| {
                        state.creator_control_renounced = true;
                        state.event_sequence = u64::MAX - 1;
                    });
                    assert!(authorized_buy_fixture(
                        accounts,
                        pages,
                        &trader,
                        destination,
                        engine,
                        coordinator,
                        &request
                    )
                    .is_ok());
                    let sovereign: SovereignV2 =
                        decode_runtime_account(&accounts[2], accounts[2].key, coordinator).unwrap();
                    assert_eq!(sovereign.event_sequence, u64::MAX - 1);
                    assert_eq!(prepared.trader(), trader.key);
                    update::<EnginePoolV2>(&accounts[3], |state| {
                        state.pool_state = EngineState::Paused
                    });
                    assert_eq!(
                        authorized_buy_fixture(
                            accounts,
                            pages,
                            &trader,
                            destination,
                            engine,
                            coordinator,
                            &request
                        )
                        .err(),
                        Some(FeePolicyPricingError::TradingUnavailable)
                    );
                });
            });
        });
    }

    #[test]
    fn fee_policy_authorized_buy_preserves_quote_and_account_failure_checks() {
        with_buy_token_accounts(true, true, |accounts, engine, coordinator| {
            with_pricing_pages(accounts, engine, 127, &[0, 1], |pages, _| {
                authorize_buy_fixture(accounts);
                install_quote_transfer_fee(accounts, 250, 7);
                with_buy_destination(accounts, false, |destination| {
                    let mut trader = accounts[0].clone();
                    trader.is_writable = true;
                    let request = receipt_request(41, 250, 7);
                    for mutation in 0..4 {
                        let mut invalid = request;
                        let expected = match mutation {
                            0 => {
                                invalid.expected_revision = 6;
                                FeePolicyPricingError::RevisionMismatch
                            }
                            1 => {
                                invalid.transfer_fee.epoch = 42;
                                RuntimeError::TransferFeeQuoteStale.into()
                            }
                            2 => {
                                invalid.min_tokens_out = u64::MAX;
                                RuntimeError::BuySlippageExceeded.into()
                            }
                            _ => {
                                invalid.max_swap_fee_bps = 10;
                                FeePolicyPricingError::Policy(sovereign_engine_math::fee_policy::FeePolicyError::TraderFeeExceeded)
                            }
                        };
                        assert_eq!(
                            authorized_buy_fixture(
                                accounts,
                                pages,
                                &trader,
                                destination,
                                engine,
                                coordinator,
                                &invalid
                            )
                            .err(),
                            Some(expected)
                        );
                    }
                    for index in [1, 2, 3] {
                        let held = accounts[index].try_borrow_mut_data().unwrap();
                        assert_eq!(
                            authorized_buy_fixture(
                                accounts,
                                pages,
                                &trader,
                                destination,
                                engine,
                                coordinator,
                                &request
                            )
                            .err(),
                            Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                        );
                        drop(held);
                    }
                    assert_eq!(
                        prepare_authorized_fee_policy_buy_with(
                            pricing_accounts(accounts),
                            pages,
                            FeePolicyBuyParties {
                                trader: &trader,
                                destination
                            },
                            &crate::dispatch::ProgramIds {
                                engine: *engine,
                                coordinator: *coordinator
                            },
                            &request,
                            || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                            || panic!("Rent failure before epoch"),
                        )
                        .err(),
                        Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
                    );
                });
            });
        });
    }

    fn policy_clock() -> solana_sysvar::clock::Clock {
        solana_sysvar::clock::Clock {
            slot: 123,
            unix_timestamp: -17,
            ..Default::default()
        }
    }

    fn invoke_policy_fixture(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
    ) -> VerifiedFeePolicyUpdate {
        let mut backend = PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
        invoke_and_reconcile_fee_policy_update_with(
            coordinator,
            coordinator,
            engine,
            accounts,
            &update_request(accounts),
            || Ok(solana_sysvar::rent::Rent::default()),
            &mut backend,
        )
        .unwrap()
    }

    #[test]
    fn fee_policy_owner_update_preserves_lock_and_invalidates_sale_after_resale() {
        use sovereign_protocol_abi::accounts::{EngineOwnershipV1, SovereignOwnershipV1};
        const BUYER: Pubkey = Pubkey::new_from_array([89; 32]);
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            for paused in [false, true] {
                for resold in [false, true] {
                    with_update_token_accounts(
                        token_2022,
                        transfer_fee,
                        |accounts, engine, coordinator| {
                            let mut infos = accounts.to_vec();
                            let creator = *infos[0].key;
                            let owner = if resold { BUYER } else { creator };
                            infos[0].key = if resold { &BUYER } else { accounts[0].key };
                            update::<SovereignOwnershipV1>(&infos[10], |state| {
                                state.authority.current_owner = owner.to_bytes();
                                state.authority.ownership_revision = 1 + u64::from(resold);
                                state.authority.permanently_locked = true;
                                state.sale_nonce = 41;
                                state.offer.active = true;
                                state.offer.price_lamports = 1_000;
                                state.offer.expires_at_slot = 1_000;
                            });
                            update::<EngineOwnershipV1>(&infos[11], |state| {
                                state.authority.current_owner = owner.to_bytes();
                                state.authority.ownership_revision = 1 + u64::from(resold);
                                state.authority.permanently_locked = true;
                            });
                            if paused {
                                update::<SovereignV2>(&infos[2], |state| {
                                    state.lifecycle = Lifecycle::Paused
                                });
                                update::<EnginePoolV2>(&infos[3], |state| {
                                    state.pool_state = EngineState::Paused
                                });
                            }
                            update::<ProtocolState>(&infos[1], |state| {
                                state.globally_paused = true
                            });
                            let request = update_request(&infos);
                            if resold {
                                assert_eq!(
                                    validate_coordinator_fee_policy_update_with_rent(
                                        coordinator,
                                        coordinator,
                                        engine,
                                        accounts,
                                        &request,
                                        || Ok(solana_sysvar::rent::Rent::default()),
                                    )
                                    .err(),
                                    Some(FeePolicyUpdateError::UnauthorizedOwner)
                                );
                            }
                            let before: Vec<_> = infos
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .collect();
                            let mut backend = PolicyCpi::new(
                                &infos,
                                engine,
                                coordinator,
                                PolicyCpiBehavior::Execute,
                            );
                            let event = execute_coordinator_fee_policy_update_with(
                                coordinator,
                                coordinator,
                                engine,
                                &infos,
                                &request,
                                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                                &mut backend,
                            )
                            .unwrap();
                            let ownership = crate::ownership::load_ownership_accounts(
                                coordinator,
                                &crate::dispatch::ProgramIds {
                                    coordinator: *coordinator,
                                    engine: *engine,
                                },
                                &[
                                    infos[2].clone(),
                                    infos[3].clone(),
                                    infos[10].clone(),
                                    infos[11].clone(),
                                ],
                            )
                            .unwrap();
                            assert_eq!(
                                ownership.coordinator().authority.current_owner,
                                owner.to_bytes()
                            );
                            assert_eq!(
                                ownership.coordinator().authority.original_creator,
                                creator.to_bytes()
                            );
                            assert_eq!(
                                ownership.coordinator().authority.ownership_revision,
                                1 + u64::from(resold)
                            );
                            assert!(ownership.coordinator().authority.permanently_locked);
                            assert_eq!(ownership.coordinator().sale_nonce, 42);
                            assert!(!ownership.coordinator().offer.active);
                            assert_eq!(ownership.coordinator().offer.price_lamports, 0);
                            assert_eq!(ownership.coordinator().offer.expires_at_slot, 0);
                            assert!(!ownership.coordinator().offer.designated_buyer.present);
                            assert_eq!(event.creator, creator.to_bytes());
                            assert_eq!(event.current_owner, owner.to_bytes());
                            assert_eq!(event.ownership_revision, 1 + u64::from(resold));
                            assert_eq!(event.sale_nonce, 42);
                            assert_eq!(
                                event.new_policy.revision,
                                event.previous_policy.revision + 1
                            );
                            for (role, account) in infos.iter().enumerate() {
                                assert_eq!(account.lamports(), before[role].1);
                                if ![2, 3, 10].contains(&role) {
                                    assert_eq!(bytes(account), before[role].0);
                                }
                            }
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn fee_policy_owner_update_rejects_missing_divergent_and_exhausted_ownership() {
        use sovereign_protocol_abi::accounts::{EngineOwnershipV1, SovereignOwnershipV1};
        with_update_accounts(|accounts, engine, coordinator| {
            let request = update_request(accounts);
            let engine_request = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 7,
                policy: replacement(accounts),
            }
            .encode()
            .unwrap();
            assert!(validate_coordinator_fee_policy_update_with_rent(
                coordinator,
                coordinator,
                engine,
                &accounts[..10],
                &request,
                || panic!("missing ownership before rent"),
            )
            .is_err());
            assert!(validate_engine_fee_policy_update_with_rent(
                engine,
                engine,
                coordinator,
                &engine_accounts(accounts)[..6],
                &engine_request,
                || panic!("missing ownership before rent"),
            )
            .is_err());
            let original = bytes(&accounts[11]);
            for mutation in 0..4 {
                update::<EngineOwnershipV1>(&accounts[11], |state| match mutation {
                    0 => {
                        state.authority.current_owner = WRONG.to_bytes();
                        state.authority.permanently_locked = true;
                        state.authority.ownership_revision = 2;
                    }
                    1 => {
                        state.authority.permanently_locked = true;
                        state.authority.ownership_revision = 2;
                    }
                    2 => {
                        state.authority.permanently_locked = true;
                        state.authority.ownership_revision = 1;
                    }
                    _ => state.bump ^= 1,
                });
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                assert!(
                    validate_both(accounts, engine, coordinator, 7, replacement(accounts))
                        .iter()
                        .all(Result::is_err)
                );
                assert_eq!(accounts.iter().map(bytes).collect::<Vec<_>>(), before);
                accounts[11]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
            update::<SovereignOwnershipV1>(&accounts[10], |state| state.sale_nonce = u64::MAX);
            for result in validate_both(accounts, engine, coordinator, 7, replacement(accounts)) {
                assert_eq!(
                    result.err(),
                    Some(FeePolicyUpdateError::OwnershipNonceExhausted)
                );
            }
        });
    }

    #[test]
    fn fee_policy_owner_commit_acquires_both_borrows_and_rejects_stale_ownership() {
        use sovereign_protocol_abi::accounts::SovereignOwnershipV1;
        for stale in [false, true] {
            with_update_accounts(|accounts, engine, coordinator| {
                let verified = invoke_policy_fixture(accounts, engine, coordinator);
                if stale {
                    update::<SovereignOwnershipV1>(&accounts[10], |state| state.sale_nonce += 1);
                }
                let before: Vec<_> = accounts.iter().map(bytes).collect();
                let held = (!stale).then(|| accounts[10].try_borrow_data().unwrap());
                let result = complete_fee_policy_event(
                    coordinator,
                    accounts,
                    verified,
                    &policy_clock(),
                    |_, _, _| panic!("failed ownership commit must not emit"),
                );
                assert!(result.is_err());
                drop(held);
                assert_eq!(accounts.iter().map(bytes).collect::<Vec<_>>(), before);
            });
        }
    }

    #[test]
    fn fee_policy_complete_update_commits_both_policies_and_one_exact_signed_event() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            for paused in [false, true] {
                for sequence in [0, u64::MAX - 1] {
                    with_update_token_accounts(
                        token_2022,
                        transfer_fee,
                        |accounts, engine, coordinator| {
                            update::<SovereignV2>(&accounts[2], |state| {
                                state.event_sequence = sequence;
                                if paused {
                                    state.lifecycle = Lifecycle::Paused;
                                }
                            });
                            if paused {
                                update::<EnginePoolV2>(&accounts[3], |state| {
                                    state.pool_state = EngineState::Paused
                                });
                                update::<ProtocolState>(&accounts[1], |state| {
                                    state.globally_paused = true
                                });
                            }
                            let mut backend = PolicyCpi::new(
                                accounts,
                                engine,
                                coordinator,
                                PolicyCpiBehavior::Execute,
                            );
                            let request = update_request(accounts);
                            let before: Vec<_> = accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .collect();
                            let old = load_fee_policy_accounts(
                                &accounts[2],
                                &accounts[3],
                                engine,
                                coordinator,
                            )
                            .unwrap();
                            let policy = replacement(accounts);
                            let event = execute_coordinator_fee_policy_update_with(
                                coordinator,
                                coordinator,
                                engine,
                                accounts,
                                &request,
                                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                                &mut backend,
                            )
                            .unwrap();
                            assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
                            assert_eq!(backend.events.as_slice(), core::slice::from_ref(&event));
                            assert_eq!(
                                event.header,
                                SovereignEventHeader {
                                    event_version: 2,
                                    sovereign_id: old.sovereign.sovereign_id,
                                    sovereign: accounts[2].key.to_bytes(),
                                    engine_pool: accounts[3].key.to_bytes(),
                                    sequence: sequence + 1,
                                    slot: 123,
                                    unix_timestamp: -17,
                                }
                            );
                            assert_eq!(event.creator, old.sovereign.creator);
                            assert_eq!(event.token_mint, old.sovereign.token_mint);
                            assert_eq!(event.token_program, old.sovereign.token_program);
                            assert_eq!(event.previous_policy, old.sovereign.fee_policy);
                            assert_eq!(event.new_policy, policy);
                            let protocol: ProtocolState =
                                decode_runtime_account(&accounts[1], accounts[1].key, coordinator)
                                    .unwrap();
                            assert_eq!(event.protocol_max_swap_fee_bps, protocol.max_swap_fee_bps);
                            let current = load_fee_policy_accounts(
                                &accounts[2],
                                &accounts[3],
                                engine,
                                coordinator,
                            )
                            .unwrap();
                            let mut expected_sovereign = old.sovereign;
                            expected_sovereign.fee_policy = policy.clone();
                            expected_sovereign.event_sequence += 1;
                            let mut expected_pool = old.pool;
                            expected_pool.fee_policy = policy;
                            assert_eq!(current.sovereign, expected_sovereign);
                            assert_eq!(current.pool, expected_pool);
                            let mut ownership: sovereign_protocol_abi::accounts::SovereignOwnershipV1 =
                                decode_runtime_account(&accounts[10], accounts[10].key, coordinator).unwrap();
                            assert_eq!(ownership.sale_nonce, 1);
                            ownership.sale_nonce = 0;
                            assert_eq!(
                                sovereign_protocol_abi::encode_account(&ownership).unwrap(),
                                before[10].0
                            );
                            for (index, account) in accounts.iter().enumerate() {
                                assert_eq!(account.lamports(), before[index].1);
                                if index != 2 && index != 3 && index != 10 {
                                    assert_eq!(bytes(account), before[index].0);
                                }
                            }
                            assert!(execute_coordinator_fee_policy_update_with(
                                coordinator,
                                coordinator,
                                engine,
                                accounts,
                                &request,
                                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                                &mut backend,
                            )
                            .is_err());
                            assert_eq!(backend.calls.len(), 4);
                            assert_eq!(backend.events.len(), 1);
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn fee_policy_complete_update_rejects_overflow_and_sysvar_failures_before_cpi() {
        with_update_accounts(|accounts, engine, coordinator| {
            let request = update_request(accounts);
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            assert_eq!(
                execute_coordinator_fee_policy_update_with(
                    &WRONG,
                    coordinator,
                    engine,
                    accounts,
                    &request,
                    || panic!("Wrong program must reject before sysvars"),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                execute_coordinator_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &request,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
            update::<SovereignV2>(&accounts[2], |state| state.event_sequence = u64::MAX);
            let overflow_state = bytes(&accounts[2]);
            assert_eq!(
                execute_coordinator_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &request,
                    || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                    &mut backend,
                )
                .err(),
                Some(
                    RuntimeError::Coordinator(
                        sovereign_protocol_abi::errors::CoordinatorError::EventSequenceOverflow,
                    )
                    .into()
                )
            );
            assert!(backend.calls.is_empty());
            assert!(backend.events.is_empty());
            assert_eq!(bytes(&accounts[2]), overflow_state);
            let state: SovereignV2 =
                decode_runtime_account(&accounts[2], accounts[2].key, coordinator).unwrap();
            assert_eq!(state.event_sequence, u64::MAX);
            accounts[2]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before[2].0);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_complete_update_never_commits_or_emits_on_engine_failure() {
        for behavior in [
            PolicyCpiBehavior::FailBefore,
            PolicyCpiBehavior::FailAfter,
            PolicyCpiBehavior::FalseSuccess,
            PolicyCpiBehavior::WrongCap,
            PolicyCpiBehavior::CoordinatorOwnershipDrift,
            PolicyCpiBehavior::EngineOwnershipDrift,
        ] {
            with_update_accounts(|accounts, engine, coordinator| {
                let mut backend = PolicyCpi::new(accounts, engine, coordinator, behavior);
                let before = bytes(&accounts[2]);
                assert!(execute_coordinator_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &update_request(accounts),
                    || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                    &mut backend,
                )
                .is_err());
                assert_eq!(bytes(&accounts[2]), before);
                assert!(!backend.calls.contains(&"event"));
                assert!(backend.events.is_empty());
            });
        }
    }

    #[test]
    fn fee_policy_complete_update_propagates_event_failure_for_runtime_rollback() {
        with_update_accounts(|accounts, engine, coordinator| {
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::EventFail);
            assert_eq!(
                execute_coordinator_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &update_request(accounts),
                    || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::Custom(6789)).into())
            );
            assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
            let native_state =
                load_fee_policy_accounts(&accounts[2], &accounts[3], engine, coordinator).unwrap();
            assert_eq!(native_state.sovereign.event_sequence, 1);
            assert_eq!(native_state.sovereign.fee_policy.revision, 8);
            assert_eq!(native_state.pool.fee_policy.revision, 8);
        });
    }

    #[test]
    fn fee_policy_completion_rechecks_every_supplied_account_before_committing() {
        for index in 0..12 {
            with_update_accounts(|accounts, engine, coordinator| {
                let verified = invoke_policy_fixture(accounts, engine, coordinator);
                match index {
                    10 => update::<SovereignV2>(&accounts[2], |state| state.event_sequence += 1),
                    11 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.fee_policy.sell_fee_bps += 10
                    }),
                    _ => **accounts[index].try_borrow_mut_lamports().unwrap() += 1,
                }
                let before: Vec<_> = accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                let mut emitted = false;
                assert_eq!(
                    complete_fee_policy_event(
                        coordinator,
                        accounts,
                        verified,
                        &policy_clock(),
                        |_, _, _| {
                            emitted = true;
                            Ok(())
                        },
                    )
                    .err(),
                    Some(RuntimeError::AccountRelationship.into())
                );
                assert!(!emitted);
                assert_eq!(
                    before,
                    accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn fee_policy_completion_final_borrow_failure_leaves_coordinator_unchanged() {
        with_update_accounts(|accounts, engine, coordinator| {
            let verified = invoke_policy_fixture(accounts, engine, coordinator);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            let held = accounts[2].try_borrow_data().unwrap();
            let mut emitted = false;
            assert_eq!(
                complete_fee_policy_event(
                    coordinator,
                    accounts,
                    verified,
                    &policy_clock(),
                    |_, _, _| {
                        emitted = true;
                        Ok(())
                    },
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(held);
            assert!(!emitted);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_completion_commits_before_emission_and_rejects_post_event_drift() {
        for mutation in 0..3 {
            with_update_accounts(|accounts, engine, coordinator| {
                let verified = invoke_policy_fixture(accounts, engine, coordinator);
                let mut emitted = false;
                assert_eq!(
                    complete_fee_policy_event(
                        coordinator,
                        accounts,
                        verified,
                        &policy_clock(),
                        |instruction, _, _| {
                            emitted = true;
                            let event =
                                InventoryFeePolicyUpdatedV1::decode_cpi(&instruction.data).unwrap();
                            let state = load_fee_policy_accounts(
                                &accounts[2],
                                &accounts[3],
                                engine,
                                coordinator,
                            )
                            .unwrap();
                            assert_eq!(state.sovereign.event_sequence, event.header.sequence);
                            assert_eq!(state.sovereign.fee_policy, event.new_policy);
                            assert_eq!(state.pool.fee_policy, event.new_policy);
                            match mutation {
                                0 => update::<SovereignV2>(&accounts[2], |state| {
                                    state.event_sequence += 1
                                }),
                                1 => update::<EnginePoolV2>(&accounts[3], |state| {
                                    state.active_bin += 1
                                }),
                                _ => **accounts[4].try_borrow_mut_lamports().unwrap() += 1,
                            }
                            Ok(())
                        },
                    )
                    .err(),
                    Some(RuntimeError::AccountRelationship.into())
                );
                assert!(emitted);
            });
        }
    }

    #[test]
    fn fee_policy_event_processor_requires_canonical_signed_authority_and_exact_draft_event() {
        with_update_accounts(|accounts, engine, coordinator| {
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            let event = execute_coordinator_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                accounts,
                &update_request(accounts),
                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                &mut backend,
            )
            .unwrap();
            let data = event.encode_cpi().unwrap();
            let mut authority = accounts[7].clone();
            authority.is_signer = true;
            assert_eq!(
                process_fee_policy_event_cpi(coordinator, coordinator, &[authority.clone()], &data),
                Ok(())
            );
            assert!(
                process_fee_policy_event_cpi(&WRONG, coordinator, &[authority.clone()], &data)
                    .is_err()
            );
            assert!(
                process_fee_policy_event_cpi(coordinator, &WRONG, &[authority.clone()], &data)
                    .is_err()
            );
            assert!(process_fee_policy_event_cpi(coordinator, coordinator, &[], &data).is_err());
            assert!(process_fee_policy_event_cpi(
                coordinator,
                coordinator,
                &[authority.clone(), authority.clone()],
                &data
            )
            .is_err());
            for mutation in 0..4 {
                let mut forged = authority.clone();
                match mutation {
                    0 => forged.key = &WRONG,
                    1 => forged.is_signer = false,
                    2 => forged.is_writable = true,
                    _ => forged.executable = true,
                }
                assert!(
                    process_fee_policy_event_cpi(coordinator, coordinator, &[forged], &data)
                        .is_err()
                );
            }
            for length in 0..data.len() {
                assert!(process_fee_policy_event_cpi(
                    coordinator,
                    coordinator,
                    &[authority.clone()],
                    &data[..length]
                )
                .is_err());
            }
            for offset in [0, 8, 16] {
                let mut malformed = data.clone();
                malformed[offset] ^= 1;
                assert!(process_fee_policy_event_cpi(
                    coordinator,
                    coordinator,
                    &[authority.clone()],
                    &malformed
                )
                .is_err());
            }
            let mut extra = data.clone();
            extra.push(0);
            assert!(process_fee_policy_event_cpi(
                coordinator,
                coordinator,
                &[authority.clone()],
                &extra
            )
            .is_err());
            assert!(process_fee_policy_event_cpi(
                coordinator,
                coordinator,
                &[authority.clone()],
                &update_request(accounts)
            )
            .is_err());
            assert!(crate::coordinator_sell::process_sell_event_cpi(
                coordinator,
                coordinator,
                &[authority],
                &data
            )
            .is_err());
        });
    }

    #[test]
    fn fee_policy_signed_cpi_forwards_exact_accounts_and_seeds_then_reconciles() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    let mut backend =
                        PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let verified = invoke_and_reconcile_fee_policy_update_with(
                        coordinator,
                        coordinator,
                        engine,
                        accounts,
                        &update_request(accounts),
                        || Ok(solana_sysvar::rent::Rent::default()),
                        &mut backend,
                    )
                    .unwrap();
                    assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                    assert_eq!(verified.returned().previous_policy.revision, 7);
                    assert_eq!(verified.returned().new_policy.revision, 8);
                    assert_eq!(verified.returned().snapshot.actual_gor_vault_balance, 63);
                    assert_eq!(
                        verified
                            .returned()
                            .snapshot
                            .actual_spendable_token_vault_balance,
                        807
                    );
                    assert_eq!(
                        verified.returned().snapshot.token_vault_withheld_amount,
                        if transfer_fee { 9 } else { 0 }
                    );
                    assert_eq!(
                        verified.verify_current_accounts(coordinator, accounts),
                        Ok(())
                    );
                    for (index, account) in accounts.iter().enumerate() {
                        assert_eq!(account.lamports(), before[index].1);
                        if index != 3 {
                            assert_eq!(bytes(account), before[index].0);
                        } else {
                            assert_eq!(&bytes(account)[..390], &before[index].0[..390]);
                        }
                    }
                    update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps -= 10);
                    assert!(verified
                        .verify_current_accounts(coordinator, accounts)
                        .is_err());
                },
            );
        }
    }

    #[test]
    fn fee_policy_signed_cpi_rejects_stale_spoofed_false_success_and_drifting_results() {
        for (behavior, expected) in [
            (
                PolicyCpiBehavior::RetainStale,
                RuntimeError::Return(ReturnError::ProgramMismatch),
            ),
            (
                PolicyCpiBehavior::SilentWrite,
                RuntimeError::Return(ReturnError::ProgramMismatch),
            ),
            (
                PolicyCpiBehavior::Clear,
                RuntimeError::Return(ReturnError::Missing),
            ),
            (
                PolicyCpiBehavior::WrongProducer,
                RuntimeError::Return(ReturnError::ProgramMismatch),
            ),
            (
                PolicyCpiBehavior::Truncate,
                RuntimeError::Return(ReturnError::LengthMismatch),
            ),
            (
                PolicyCpiBehavior::WrongVersion,
                RuntimeError::Return(ReturnError::VersionMismatch),
            ),
            (
                PolicyCpiBehavior::WrongOperation,
                RuntimeError::Return(ReturnError::OperationMismatch),
            ),
            (
                PolicyCpiBehavior::WrongIdentity,
                RuntimeError::Return(ReturnError::IdentityMismatch),
            ),
            (
                PolicyCpiBehavior::WrongCap,
                RuntimeError::Return(ReturnError::SnapshotMismatch),
            ),
            (
                PolicyCpiBehavior::FalseSuccess,
                RuntimeError::AccountRelationship,
            ),
            (
                PolicyCpiBehavior::PoolDrift,
                RuntimeError::AccountRelationship,
            ),
            (
                PolicyCpiBehavior::ProtocolDrift,
                RuntimeError::AccountRelationship,
            ),
        ] {
            with_update_accounts(|accounts, engine, coordinator| {
                let mut backend = PolicyCpi::new(accounts, engine, coordinator, behavior);
                let sovereign_before = bytes(&accounts[2]);
                let result = invoke_and_reconcile_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &update_request(accounts),
                    || Ok(solana_sysvar::rent::Rent::default()),
                    &mut backend,
                );
                assert_eq!(result.err(), Some(expected.into()));
                assert_eq!(backend.calls, ["sentinel", "invoke", "read"]);
                assert_eq!(bytes(&accounts[2]), sovereign_before);
            });
        }
    }

    #[test]
    fn fee_policy_signed_cpi_propagates_engine_errors_without_reading_or_committing() {
        for behavior in [PolicyCpiBehavior::FailBefore, PolicyCpiBehavior::FailAfter] {
            with_update_accounts(|accounts, engine, coordinator| {
                let mut backend = PolicyCpi::new(accounts, engine, coordinator, behavior);
                let sovereign_before = bytes(&accounts[2]);
                let result = invoke_and_reconcile_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &update_request(accounts),
                    || Ok(solana_sysvar::rent::Rent::default()),
                    &mut backend,
                );
                assert_eq!(
                    result.err(),
                    Some(RuntimeError::Program(ProgramError::Custom(4321)).into())
                );
                assert_eq!(backend.calls, ["sentinel", "invoke"]);
                assert_eq!(bytes(&accounts[2]), sovereign_before);
                let pool = load_engine_pool_v2(&accounts[3], engine, coordinator, accounts[2].key)
                    .unwrap();
                assert_eq!(
                    pool.fee_policy.revision,
                    if behavior == PolicyCpiBehavior::FailAfter {
                        8
                    } else {
                        7
                    }
                );
            });
        }
    }

    #[test]
    fn fee_policy_signed_cpi_never_invokes_on_failed_current_account_preflight() {
        with_update_accounts(|accounts, engine, coordinator| {
            let request = update_request(accounts);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            for count in 0..accounts.len() {
                assert!(invoke_and_reconcile_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    &accounts[..count],
                    &request,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    &mut backend,
                )
                .is_err());
            }
            for index in 0..accounts.len() {
                let mut forged = accounts.to_vec();
                forged[index].is_signer = !forged[index].is_signer;
                assert!(invoke_and_reconcile_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    &forged,
                    &request,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    &mut backend,
                )
                .is_err());
            }
            assert_eq!(
                invoke_and_reconcile_fee_policy_update_with(
                    &WRONG,
                    coordinator,
                    engine,
                    accounts,
                    &request,
                    || panic!("Wrong program must reject before rent"),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::WrongProgram.into())
            );
            assert_eq!(
                invoke_and_reconcile_fee_policy_update_with(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &request,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    &mut backend,
                )
                .err(),
                Some(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
            let held = accounts[3].try_borrow_mut_data().unwrap();
            assert!(invoke_and_reconcile_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                accounts,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                &mut backend,
            )
            .is_err());
            drop(held);
            update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 10);
            assert!(invoke_and_reconcile_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                accounts,
                &request,
                || Ok(solana_sysvar::rent::Rent::default()),
                &mut backend,
            )
            .is_err());
            accounts[1]
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&before[1].0);
            assert!(backend.calls.is_empty());
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_cpi_target_and_instruction_checks_precede_sentinel_and_invocation() {
        with_update_accounts(|accounts, engine, coordinator| {
            let mut backend =
                PolicyCpi::new(accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            let instruction = backend.instruction.clone();
            let mut inner: Vec<_> = [2, 3, 4, 5, 1, 9, 6]
                .iter()
                .map(|index| accounts[*index].clone())
                .collect();
            let mut wrong = instruction.clone();
            wrong.program_id = WRONG;
            assert!(
                crate::cpi::invoke_fee_policy_with(&mut backend, &wrong, &inner, &[], engine)
                    .is_err()
            );
            assert!(crate::cpi::invoke_fee_policy_with(
                &mut backend,
                &instruction,
                &inner[..6],
                &[],
                engine
            )
            .is_err());
            inner[6].executable = false;
            assert!(crate::cpi::invoke_fee_policy_with(
                &mut backend,
                &instruction,
                &inner,
                &[],
                engine
            )
            .is_err());
            inner[6].executable = true;
            inner.push(inner[6].clone());
            assert!(crate::cpi::invoke_fee_policy_with(
                &mut backend,
                &instruction,
                &inner,
                &[],
                engine
            )
            .is_err());
            inner.pop();
            wrong = instruction.clone();
            wrong.data =
                sovereign_protocol_abi::instructions::EngineInstruction::ClaimCreatorFees {}
                    .encode()
                    .unwrap();
            assert!(
                crate::cpi::invoke_fee_policy_with(&mut backend, &wrong, &inner, &[], engine)
                    .is_err()
            );
            wrong.data = update_request(accounts);
            assert!(
                crate::cpi::invoke_fee_policy_with(&mut backend, &wrong, &inner, &[], engine)
                    .is_err()
            );
            wrong.data = instruction.data[..115].to_vec();
            assert!(
                crate::cpi::invoke_fee_policy_with(&mut backend, &wrong, &inner, &[], engine)
                    .is_err()
            );
            assert!(backend.calls.is_empty());
        });
    }

    #[test]
    fn fee_policy_engine_execution_commits_only_policy_then_publishes_reconcilable_return() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    let prepared = prepare_update_fixture(accounts, engine, coordinator);
                    let instruction = prepared.engine_cpi_instruction().unwrap();
                    let expected_policy = prepared.validated.replacement.clone();
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let mut published = None;
                    let returned = execute_engine_fee_policy_update_with(
                        engine,
                        engine,
                        coordinator,
                        &engine_accounts(accounts),
                        &instruction.data,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        |data| {
                            let pool = load_engine_pool_v2(
                                &accounts[3],
                                engine,
                                coordinator,
                                accounts[2].key,
                            )
                            .unwrap();
                            assert_eq!(pool.fee_policy, expected_policy);
                            assert_eq!(before[2].0, bytes(&accounts[2]));
                            published = Some(data.to_vec());
                        },
                    )
                    .unwrap();
                    let published = published.unwrap();
                    assert_eq!(published.len(), 364);
                    assert_eq!(returned.snapshot.actual_gor_vault_balance, 63);
                    assert_eq!(returned.snapshot.actual_spendable_token_vault_balance, 807);
                    assert_eq!(
                        returned.snapshot.token_vault_withheld_amount,
                        if transfer_fee { 9 } else { 0 }
                    );
                    for (index, account) in accounts.iter().enumerate() {
                        assert_eq!(account.lamports(), before[index].1);
                        if index != 3 {
                            assert_eq!(bytes(account), before[index].0);
                        } else {
                            assert_eq!(&bytes(account)[..390], &before[index].0[..390]);
                        }
                    }
                    let verified = prepared
                        .reconcile(
                            coordinator,
                            accounts,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &published,
                            }),
                        )
                        .unwrap();
                    assert_eq!(verified.returned(), &returned);
                    assert_eq!(
                        verified.verify_current_accounts(coordinator, accounts),
                        Ok(())
                    );
                },
            );
        }
    }

    fn assert_engine_update_rejected(
        accounts: &[AccountInfo<'_>],
        engine: &Pubkey,
        coordinator: &Pubkey,
        data: &[u8],
    ) {
        let before: Vec<_> = accounts
            .iter()
            .map(|account| (bytes(account), account.lamports()))
            .collect();
        let mut published = false;
        assert!(execute_engine_fee_policy_update_with(
            engine,
            engine,
            coordinator,
            accounts,
            data,
            || Ok(solana_sysvar::rent::Rent::default()),
            |_| published = true,
        )
        .is_err());
        assert!(!published);
        assert_eq!(
            before,
            accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn fee_policy_engine_execution_rejects_every_account_substitution_without_write_or_publication()
    {
        with_update_accounts(|accounts, engine, coordinator| {
            let prepared = prepare_update_fixture(accounts, engine, coordinator);
            let data = prepared.engine_cpi_instruction().unwrap().data;
            let infos = engine_accounts(accounts);
            for index in 0..infos.len() {
                assert_engine_update_rejected(&infos[..index], engine, coordinator, &data);
                for mutation in 0..5 {
                    let mut forged = infos.clone();
                    match mutation {
                        0 => forged[index].key = &WRONG,
                        1 => forged[index].owner = &WRONG,
                        2 => forged[index].is_signer = !forged[index].is_signer,
                        3 => forged[index].is_writable = !forged[index].is_writable,
                        _ => forged[index].executable = !forged[index].executable,
                    }
                    assert_engine_update_rejected(&forged, engine, coordinator, &data);
                }
            }
            let mut extra = infos.clone();
            extra.push(infos[0].clone());
            assert_engine_update_rejected(&extra, engine, coordinator, &data);
            let mut malformed = data;
            malformed[0] ^= 1;
            assert_engine_update_rejected(&infos, engine, coordinator, &malformed);
        });
    }

    #[test]
    fn fee_policy_engine_execution_rejects_policy_lifecycle_and_solvency_failures_without_mutation()
    {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for mutation in 0..11 {
                let mut policy = replacement(accounts);
                let mut expected_revision = 7;
                match mutation {
                    0 => update::<SovereignV2>(&accounts[2], |state| {
                        state.creator_control_renounced = true
                    }),
                    1 => update::<SovereignV2>(&accounts[2], |state| {
                        state.lifecycle = Lifecycle::Closed
                    }),
                    2 => update::<EnginePoolV2>(&accounts[3], |state| {
                        state.pool_state = EngineState::Unwound
                    }),
                    3 => **accounts[4].try_borrow_mut_lamports().unwrap() = 0,
                    4 => **accounts[5].try_borrow_mut_lamports().unwrap() = 0,
                    5 => {
                        update::<GorVault>(&accounts[4], |state| state.accounted_principal_gor += 1)
                    }
                    6 => update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 10),
                    7 => expected_revision -= 1,
                    8 => policy.sell_fee_bps -= 10,
                    9 => policy.initial_inventory += 1,
                    _ => {
                        update::<SovereignV2>(&accounts[2], |state| {
                            state.fee_policy.revision = u64::MAX
                        });
                        update::<EnginePoolV2>(&accounts[3], |state| {
                            state.fee_policy.revision = u64::MAX
                        });
                        expected_revision = u64::MAX;
                        policy.revision = 0;
                    }
                }
                let data = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                    expected_revision,
                    policy,
                }
                .encode()
                .unwrap();
                assert_engine_update_rejected(
                    &engine_accounts(accounts),
                    engine,
                    coordinator,
                    &data,
                );
                for (account, (data, lamports)) in accounts.iter().zip(&before) {
                    account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                    **account.try_borrow_mut_lamports().unwrap() = *lamports;
                }
            }
        });
    }

    #[test]
    fn fee_policy_engine_execution_fails_before_write_on_rent_and_final_mutable_borrow_errors() {
        with_update_accounts(|accounts, engine, coordinator| {
            let data = prepare_update_fixture(accounts, engine, coordinator)
                .engine_cpi_instruction()
                .unwrap()
                .data;
            let infos = engine_accounts(accounts);
            let before: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            let mut published = false;
            let mut rent_read = false;
            assert_eq!(
                execute_engine_fee_policy_update_with(
                    &WRONG,
                    engine,
                    coordinator,
                    &infos,
                    &data,
                    || {
                        rent_read = true;
                        Ok(solana_sysvar::rent::Rent::default())
                    },
                    |_| published = true,
                ),
                Err(RuntimeError::WrongProgram.into())
            );
            assert!(!rent_read);
            assert!(!published);
            assert_eq!(
                execute_engine_fee_policy_update_with(
                    engine,
                    engine,
                    coordinator,
                    &infos,
                    &data,
                    || Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    |_| published = true,
                ),
                Err(RuntimeError::Program(ProgramError::UnsupportedSysvar).into())
            );
            assert!(!published);
            let borrow = infos[1].try_borrow_data().unwrap();
            assert_eq!(
                execute_engine_fee_policy_update_with(
                    engine,
                    engine,
                    coordinator,
                    &infos,
                    &data,
                    || Ok(solana_sysvar::rent::Rent::default()),
                    |_| published = true,
                ),
                Err(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
            );
            drop(borrow);
            assert!(!published);
            assert_eq!(
                before,
                accounts
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn fee_policy_engine_execution_cannot_replay_or_complete_the_coordinator_commit() {
        with_update_accounts(|accounts, engine, coordinator| {
            update::<ProtocolState>(&accounts[1], |state| state.globally_paused = true);
            update::<SovereignV2>(&accounts[2], |state| state.lifecycle = Lifecycle::Paused);
            update::<EnginePoolV2>(&accounts[3], |state| state.pool_state = EngineState::Paused);
            let prepared = prepare_update_fixture(accounts, engine, coordinator);
            let data = prepared.engine_cpi_instruction().unwrap().data;
            let infos = engine_accounts(accounts);
            let mut publications = 0;
            let returned = execute_engine_fee_policy_update_with(
                engine,
                engine,
                coordinator,
                &infos,
                &data,
                || Ok(solana_sysvar::rent::Rent::default()),
                |_| publications += 1,
            )
            .unwrap();
            assert_eq!(publications, 1);
            assert_eq!(returned.snapshot.pool_state, EngineState::Paused);
            let sovereign: SovereignV2 =
                decode_runtime_account(&accounts[2], accounts[2].key, coordinator).unwrap();
            assert_eq!(sovereign.fee_policy.revision, 7);
            assert_eq!(sovereign.event_sequence, 0);
            assert_engine_update_rejected(&infos, engine, coordinator, &data);
            update::<SovereignV2>(&accounts[2], |state| {
                state.fee_policy = returned.new_policy.clone()
            });
            assert_engine_update_rejected(&infos, engine, coordinator, &data);
        });
    }

    #[test]
    fn fee_policy_reconciliation_accepts_only_engine_policy_change_and_keeps_coordinator_old() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    let before: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let prepared = prepare_update_fixture(accounts, engine, coordinator);
                    assert_eq!(
                        prepared.expected_return.snapshot.actual_gor_vault_balance,
                        63
                    );
                    assert_eq!(
                        prepared
                            .expected_return
                            .snapshot
                            .actual_spendable_token_vault_balance,
                        807
                    );
                    assert_eq!(
                        prepared
                            .expected_return
                            .snapshot
                            .token_vault_withheld_amount,
                        if transfer_fee { 9 } else { 0 }
                    );
                    assert_eq!(prepared.engine_cpi_instruction().unwrap().accounts.len(), 8);
                    assert_eq!(
                        before,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                    let returned = simulate_policy_update(accounts, &prepared);
                    assert!(load_fee_policy_accounts(
                        &accounts[2],
                        &accounts[3],
                        engine,
                        coordinator
                    )
                    .is_err());
                    let post: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let verified = prepared
                        .reconcile(
                            coordinator,
                            accounts,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &returned,
                            }),
                        )
                        .unwrap();
                    assert_eq!(verified.returned().previous_policy.revision, 7);
                    assert_eq!(verified.returned().new_policy.revision, 8);
                    assert_eq!(
                        verified.verify_current_accounts(coordinator, accounts),
                        Ok(())
                    );
                    assert_eq!(before[2].0, bytes(&accounts[2]));
                    assert_eq!(
                        post,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                    update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 10);
                    assert_eq!(
                        verified.verify_current_accounts(coordinator, accounts),
                        Err(RuntimeError::AccountRelationship.into())
                    );
                },
            );
        }
    }

    #[test]
    fn fee_policy_reconciliation_rejects_success_return_without_the_expected_pool_write() {
        with_update_accounts(|accounts, engine, coordinator| {
            let prepared = prepare_update_fixture(accounts, engine, coordinator);
            let returned = sovereign_protocol_abi::return_data::encode_engine_return(
                &accounts[2].key.to_bytes(),
                &accounts[3].key.to_bytes(),
                &prepared.expected_return,
            )
            .unwrap();
            assert_eq!(
                prepared
                    .reconcile(
                        coordinator,
                        accounts,
                        Some(RuntimeReturn {
                            program: &engine.to_bytes(),
                            data: &returned,
                        })
                    )
                    .err(),
                Some(RuntimeError::AccountRelationship.into())
            );
        });
    }

    #[test]
    fn fee_policy_reconciliation_rejects_every_return_snapshot_field_policy_and_cap_change() {
        with_update_accounts(|accounts, engine, coordinator| {
            let original = bytes(&accounts[3]);
            for field in 0..19 {
                let prepared = prepare_update_fixture(accounts, engine, coordinator);
                let mut payload = prepared.expected_return.clone();
                let _returned = simulate_policy_update(accounts, &prepared);
                match field {
                    0 => payload.previous_policy.revision += 1,
                    1 => payload.new_policy.revision += 1,
                    2 => payload.previous_policy.sell_fee_bps += 10,
                    3 => payload.new_policy.buy_tiers[1].starts_at_outstanding += 1,
                    4 => payload.protocol_max_swap_fee_bps -= 10,
                    _ => {
                        let mut encoded =
                            sovereign_protocol_abi::return_data::encode_engine_return(
                                &accounts[2].key.to_bytes(),
                                &accounts[3].key.to_bytes(),
                                &payload,
                            )
                            .unwrap();
                        let offset =
                            [0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 76, 80, 84, 85][field - 5];
                        encoded[278 + offset] ^= 1;
                        payload = decode_engine_return(
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &encoded,
                            }),
                            &engine.to_bytes(),
                            &accounts[2].key.to_bytes(),
                            &accounts[3].key.to_bytes(),
                        )
                        .unwrap();
                    }
                }
                let returned = sovereign_protocol_abi::return_data::encode_engine_return(
                    &accounts[2].key.to_bytes(),
                    &accounts[3].key.to_bytes(),
                    &payload,
                )
                .unwrap();
                assert_eq!(
                    prepared
                        .reconcile(
                            coordinator,
                            accounts,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &returned,
                            })
                        )
                        .err(),
                    Some(RuntimeError::Return(ReturnError::SnapshotMismatch).into()),
                    "field {field}"
                );
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_reconciliation_rejects_every_pool_byte_and_other_account_changes() {
        with_update_token_accounts(true, true, |accounts, engine, coordinator| {
            let original: Vec<_> = accounts
                .iter()
                .map(|account| (bytes(account), account.lamports()))
                .collect();
            for offset in 0..EnginePoolV2::LEN {
                let prepared = prepare_update_fixture(accounts, engine, coordinator);
                let returned = simulate_policy_update(accounts, &prepared);
                accounts[3].try_borrow_mut_data().unwrap()[offset] ^= 1;
                assert_eq!(
                    prepared
                        .reconcile(
                            coordinator,
                            accounts,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &returned,
                            })
                        )
                        .err(),
                    Some(RuntimeError::AccountRelationship.into()),
                    "pool byte {offset}"
                );
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original[3].0);
            }
            for index in 0..accounts.len() {
                for mutation in 0..7 {
                    if mutation == 6
                        && (accounts[index].executable || accounts[index].data_is_empty())
                    {
                        continue;
                    }
                    let prepared = prepare_update_fixture(accounts, engine, coordinator);
                    let returned = simulate_policy_update(accounts, &prepared);
                    let mut forged = accounts.to_vec();
                    match mutation {
                        0 => forged[index].key = &WRONG,
                        1 => forged[index].owner = &WRONG,
                        2 => forged[index].is_signer = !forged[index].is_signer,
                        3 => forged[index].is_writable = !forged[index].is_writable,
                        4 => forged[index].executable = !forged[index].executable,
                        5 => **forged[index].try_borrow_mut_lamports().unwrap() += 1,
                        _ => {
                            let last = forged[index].data_len() - 1;
                            forged[index].try_borrow_mut_data().unwrap()[last] ^= 1;
                        }
                    }
                    let post: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    assert_eq!(
                        prepared
                            .reconcile(
                                coordinator,
                                &forged,
                                Some(RuntimeReturn {
                                    program: &engine.to_bytes(),
                                    data: &returned,
                                })
                            )
                            .err(),
                        Some(RuntimeError::AccountRelationship.into()),
                        "account {index}, mutation {mutation}"
                    );
                    assert_eq!(
                        post,
                        accounts
                            .iter()
                            .map(|account| (bytes(account), account.lamports()))
                            .collect::<Vec<_>>()
                    );
                    for (account, (data, lamports)) in accounts.iter().zip(&original) {
                        account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                        **account.try_borrow_mut_lamports().unwrap() = *lamports;
                    }
                }
            }
        });
    }

    #[test]
    fn fee_policy_reconciliation_authenticates_runtime_return_and_executing_program() {
        with_update_accounts(|accounts, engine, coordinator| {
            let original = bytes(&accounts[3]);
            for mutation in 0..8 {
                let prepared = prepare_update_fixture(accounts, engine, coordinator);
                let mut returned = simulate_policy_update(accounts, &prepared);
                let mut return_program = engine.to_bytes();
                let expected = match mutation {
                    0 => RuntimeError::Return(ReturnError::Missing),
                    1 => {
                        return_program = WRONG.to_bytes();
                        returned.clear();
                        RuntimeError::Return(ReturnError::ProgramMismatch)
                    }
                    2 => {
                        returned.pop();
                        RuntimeError::Return(ReturnError::LengthMismatch)
                    }
                    3 => {
                        returned[8] = 1;
                        RuntimeError::Return(ReturnError::VersionMismatch)
                    }
                    4 => {
                        returned[9] = 3;
                        RuntimeError::Return(ReturnError::OperationMismatch)
                    }
                    5 => {
                        returned[12] ^= 1;
                        RuntimeError::Return(ReturnError::IdentityMismatch)
                    }
                    6 => {
                        returned[0] ^= 1;
                        RuntimeError::Return(ReturnError::MagicMismatch)
                    }
                    _ => RuntimeError::WrongProgram,
                };
                let metadata = (mutation != 0).then_some(RuntimeReturn {
                    program: &return_program,
                    data: &returned,
                });
                assert_eq!(
                    prepared
                        .reconcile(
                            if mutation == 7 { &WRONG } else { coordinator },
                            accounts,
                            metadata
                        )
                        .err(),
                    Some(expected.into())
                );
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_reconciliation_rejects_account_counts_and_propagates_borrow_failures() {
        with_update_accounts(|accounts, engine, coordinator| {
            let original = bytes(&accounts[3]);
            for length in 0..=accounts.len() {
                let prepared = prepare_update_fixture(accounts, engine, coordinator);
                let returned = simulate_policy_update(accounts, &prepared);
                let mut changed = accounts[..length].to_vec();
                if length == accounts.len() {
                    changed.push(accounts[0].clone());
                }
                assert_eq!(
                    prepared
                        .reconcile(
                            coordinator,
                            &changed,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &returned,
                            })
                        )
                        .err(),
                    Some(RuntimeError::Metas(MetaError::AccountCount).into())
                );
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
            for account in accounts {
                if !account.executable {
                    let prepared = prepare_update_fixture(accounts, engine, coordinator);
                    let returned = simulate_policy_update(accounts, &prepared);
                    let borrow = account.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        prepared
                            .reconcile(
                                coordinator,
                                accounts,
                                Some(RuntimeReturn {
                                    program: &engine.to_bytes(),
                                    data: &returned,
                                })
                            )
                            .err(),
                        Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                    );
                    drop(borrow);
                    accounts[3]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&original);
                }
                let prepared = prepare_update_fixture(accounts, engine, coordinator);
                let returned = simulate_policy_update(accounts, &prepared);
                let borrow = account.try_borrow_mut_lamports().unwrap();
                assert_eq!(
                    prepared
                        .reconcile(
                            coordinator,
                            accounts,
                            Some(RuntimeReturn {
                                program: &engine.to_bytes(),
                                data: &returned,
                            })
                        )
                        .err(),
                    Some(RuntimeError::Program(ProgramError::AccountBorrowFailed).into())
                );
                drop(borrow);
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_update_integration_checks_all_token_layouts_and_builds_mint_aware_cpi() {
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    let policy = replacement(accounts);
                    let [coordinator_result, engine_result] =
                        validate_both(accounts, engine, coordinator, 7, policy.clone());
                    assert_eq!(coordinator_result, engine_result);
                    let validated = coordinator_result.unwrap();
                    let cpi = validated.engine_cpi_instruction().unwrap();
                    assert_eq!(cpi.program_id, *engine);
                    assert_eq!(
                        cpi.data,
                        EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                            expected_revision: 7,
                            policy,
                        }
                        .encode()
                        .unwrap()
                    );
                    assert_eq!(cpi.accounts.len(), 8);
                    for (index, source) in [2, 3, 4, 5, 1, 9, 10, 11].into_iter().enumerate() {
                        assert_eq!(
                            cpi.accounts[index],
                            solana_instruction::AccountMeta {
                                pubkey: *accounts[source].key,
                                is_signer: index == 0,
                                is_writable: index == 1,
                            }
                        );
                    }
                    assert_eq!(cpi.accounts[5].pubkey, *accounts[9].key);
                },
            );
        }
    }

    #[test]
    fn fee_policy_update_integration_rejects_physical_vault_and_mint_failures_on_both_paths() {
        use solana_program_pack::Pack;
        use spl_token_2022::state::{Account, AccountState, Mint};
        for (token_2022, transfer_fee) in [(false, false), (true, false), (true, true)] {
            with_update_token_accounts(
                token_2022,
                transfer_fee,
                |accounts, engine, coordinator| {
                    let original: Vec<_> = accounts
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect();
                    let policy = replacement(accounts);
                    for mutation in 0..11 {
                        let mut forged = accounts.to_vec();
                        let expected = match mutation {
                            0..=2 => {
                                forged[[4, 5, 9][mutation]].owner = &WRONG;
                                RuntimeError::Abi(AbiError::OwnerMismatch)
                            }
                            3 => {
                                **forged[4].try_borrow_mut_lamports().unwrap() =
                                    solana_sysvar::rent::Rent::default()
                                        .minimum_balance(GorVault::LEN)
                                        + 59;
                                RuntimeError::GorVaultInsolvent
                            }
                            4 => {
                                **forged[5].try_borrow_mut_lamports().unwrap() =
                                    solana_sysvar::rent::Rent::default()
                                        .minimum_balance(forged[5].data_len())
                                        - 1;
                                RuntimeError::TokenVaultInsolvent
                            }
                            5 => {
                                let mut token =
                                    Account::unpack_from_slice(&bytes(&forged[5])[..Account::LEN])
                                        .unwrap();
                                token.amount = 799;
                                token.pack_into_slice(
                                    &mut forged[5].try_borrow_mut_data().unwrap()[..Account::LEN],
                                );
                                RuntimeError::TokenVaultInsolvent
                            }
                            6 => {
                                update::<GorVault>(&forged[4], |state| {
                                    state.accounted_principal_gor += 1
                                });
                                RuntimeError::VaultAccountingMismatch
                            }
                            7 => {
                                update::<EnginePoolV2>(&forged[3], |state| {
                                    state.spendable_token_reserve += 1
                                });
                                RuntimeError::VaultAccountingMismatch
                            }
                            8 => {
                                let mut mint =
                                    Mint::unpack_from_slice(&bytes(&forged[9])[..Mint::LEN])
                                        .unwrap();
                                mint.decimals += 1;
                                mint.pack_into_slice(
                                    &mut forged[9].try_borrow_mut_data().unwrap()[..Mint::LEN],
                                );
                                RuntimeError::AccountRelationship
                            }
                            9 => {
                                update::<GorVault>(&forged[4], |state| {
                                    state.vault_state = VaultState::Drained
                                });
                                RuntimeError::AccountRelationship
                            }
                            _ => {
                                let mut token =
                                    Account::unpack_from_slice(&bytes(&forged[5])[..Account::LEN])
                                        .unwrap();
                                token.state = AccountState::Frozen;
                                token.pack_into_slice(
                                    &mut forged[5].try_borrow_mut_data().unwrap()[..Account::LEN],
                                );
                                RuntimeError::TokenAccountPolicy
                            }
                        };
                        for result in validate_both(&forged, engine, coordinator, 7, policy.clone())
                        {
                            assert_eq!(
                                result,
                                Err(FeePolicyUpdateError::Runtime(expected.clone())),
                                "mutation {mutation}"
                            );
                        }
                        for (account, (data, lamports)) in accounts.iter().zip(&original) {
                            account.try_borrow_mut_data().unwrap().copy_from_slice(data);
                            **account.try_borrow_mut_lamports().unwrap() = *lamports;
                        }
                    }
                },
            );
        }
    }

    #[test]
    fn fee_policy_update_integration_requires_mint_and_propagates_rent_and_borrow_failures() {
        with_update_accounts(|accounts, engine, coordinator| {
            let policy = replacement(accounts);
            let coordinator_data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 7,
                policy: policy.clone(),
            }
            .encode()
            .unwrap();
            let engine_data = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 7,
                policy,
            }
            .encode()
            .unwrap();
            for (is_engine, infos, data) in [
                (false, accounts.to_vec(), coordinator_data),
                (true, engine_accounts(accounts), engine_data),
            ] {
                let validate =
                    |infos: &[AccountInfo<'_>],
                     rent: Result<solana_sysvar::rent::Rent, RuntimeError>| {
                        if is_engine {
                            validate_engine_fee_policy_update_with_rent(
                                engine,
                                engine,
                                coordinator,
                                infos,
                                &data,
                                || rent,
                            )
                        } else {
                            validate_coordinator_fee_policy_update_with_rent(
                                coordinator,
                                coordinator,
                                engine,
                                infos,
                                &data,
                                || rent,
                            )
                        }
                    };
                let before: Vec<_> = infos
                    .iter()
                    .map(|account| (bytes(account), account.lamports()))
                    .collect();
                assert_eq!(
                    validate(
                        &infos[..infos.len() - 1],
                        Ok(solana_sysvar::rent::Rent::default())
                    ),
                    Err(FeePolicyUpdateError::Runtime(RuntimeError::Metas(
                        MetaError::AccountCount
                    )))
                );
                assert_eq!(
                    validate(
                        &infos,
                        Err(RuntimeError::Program(ProgramError::UnsupportedSysvar))
                    ),
                    Err(FeePolicyUpdateError::Runtime(RuntimeError::Program(
                        ProgramError::UnsupportedSysvar
                    )))
                );
                for index in if is_engine { [2, 3, 5] } else { [4, 5, 9] } {
                    let _borrow = infos[index].try_borrow_mut_data().unwrap();
                    assert_eq!(
                        validate(&infos, Ok(solana_sysvar::rent::Rent::default())),
                        Err(FeePolicyUpdateError::Runtime(RuntimeError::Program(
                            ProgramError::AccountBorrowFailed
                        )))
                    );
                }
                for index in if is_engine { [2, 3] } else { [4, 5] } {
                    let _borrow = infos[index].try_borrow_mut_lamports().unwrap();
                    assert_eq!(
                        validate(&infos, Ok(solana_sysvar::rent::Rent::default())),
                        Err(FeePolicyUpdateError::Runtime(RuntimeError::Program(
                            ProgramError::AccountBorrowFailed
                        )))
                    );
                }
                assert_eq!(
                    before,
                    infos
                        .iter()
                        .map(|account| (bytes(account), account.lamports()))
                        .collect::<Vec<_>>()
                );
            }
        });
    }

    #[test]
    fn policy_update_validates_both_paths_and_forwards_exact_replacement_during_global_pause() {
        with_update_accounts(|accounts, engine, coordinator| {
            for paused in [false, true] {
                update::<ProtocolState>(&accounts[1], |state| state.globally_paused = paused);
                for (lifecycle, pool_state) in [
                    (Lifecycle::Open, EngineState::Trading),
                    (Lifecycle::Paused, EngineState::Paused),
                ] {
                    update::<SovereignV2>(&accounts[2], |state| state.lifecycle = lifecycle);
                    update::<EnginePoolV2>(&accounts[3], |state| state.pool_state = pool_state);
                    let policy = replacement(accounts);
                    let [coordinator_result, engine_result] =
                        validate_both(accounts, engine, coordinator, 7, policy.clone());
                    assert_eq!(coordinator_result, engine_result);
                    let validated = coordinator_result.unwrap();
                    assert_eq!(validated.previous().revision, 7);
                    assert_eq!(validated.replacement(), &policy);
                    assert_eq!(validated.protocol_cap_bps(), 2_000);
                    assert_eq!(
                        validated.engine_instruction(),
                        EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                            expected_revision: 7,
                            policy,
                        }
                    );
                }
            }
        });
    }

    #[test]
    fn policy_update_rejects_closed_renounced_and_mismatched_lifecycles() {
        with_update_accounts(|accounts, engine, coordinator| {
            for lifecycle in [Lifecycle::Open, Lifecycle::Paused, Lifecycle::Closed] {
                for pool_state in [
                    EngineState::Trading,
                    EngineState::Paused,
                    EngineState::Unwound,
                ] {
                    for renounced in [false, true] {
                        update::<SovereignV2>(&accounts[2], |state| {
                            state.lifecycle = lifecycle;
                            state.creator_control_renounced = renounced;
                        });
                        update::<EnginePoolV2>(&accounts[3], |state| state.pool_state = pool_state);
                        let expected = if renounced {
                            Some(FeePolicyUpdateError::ControlRenounced)
                        } else if lifecycle == Lifecycle::Closed {
                            Some(FeePolicyUpdateError::SovereignClosed)
                        } else if matches!(
                            (lifecycle, pool_state),
                            (Lifecycle::Open, EngineState::Trading)
                                | (Lifecycle::Paused, EngineState::Paused)
                        ) {
                            None
                        } else {
                            Some(FeePolicyUpdateError::LifecycleMismatch)
                        };
                        for result in
                            validate_both(accounts, engine, coordinator, 7, replacement(accounts))
                        {
                            match &expected {
                                Some(error) => assert_eq!(result, Err(error.clone())),
                                None => assert!(result.is_ok()),
                            }
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn policy_update_rejects_stale_skipped_exhausted_revisions_noops_and_inventory_changes() {
        with_update_accounts(|accounts, engine, coordinator| {
            for expected in [0, 6, 8, u64::MAX] {
                for result in validate_both(
                    accounts,
                    engine,
                    coordinator,
                    expected,
                    replacement(accounts),
                ) {
                    assert_eq!(result, Err(FeePolicyUpdateError::RevisionMismatch));
                }
            }
            for revision in [0, 7, 9, u64::MAX] {
                let mut policy = replacement(accounts);
                policy.revision = revision;
                for result in validate_both(accounts, engine, coordinator, 7, policy) {
                    assert_eq!(result, Err(FeePolicyUpdateError::RevisionMismatch));
                }
            }
            for (change, expected) in [
                (false, FeePolicyUpdateError::UnchangedPolicy),
                (true, FeePolicyUpdateError::InventoryMismatch),
            ] {
                let mut policy = replacement(accounts);
                if change {
                    policy.initial_inventory += 1;
                } else {
                    policy.sell_fee_bps -= 10;
                }
                for result in validate_both(accounts, engine, coordinator, 7, policy) {
                    assert_eq!(result, Err(expected.clone()));
                }
            }
            let mut policy = replacement(accounts);
            policy.revision = u64::MAX;
            update::<SovereignV2>(&accounts[2], |state| {
                state.fee_policy.revision = u64::MAX - 1
            });
            update::<EnginePoolV2>(&accounts[3], |state| {
                state.fee_policy.revision = u64::MAX - 1
            });
            assert!(
                validate_both(accounts, engine, coordinator, u64::MAX - 1, policy.clone())
                    .iter()
                    .all(Result::is_ok)
            );
            update::<SovereignV2>(&accounts[2], |state| state.fee_policy.revision = u64::MAX);
            update::<EnginePoolV2>(&accounts[3], |state| state.fee_policy.revision = u64::MAX);
            policy.revision = 0;
            for result in validate_both(accounts, engine, coordinator, u64::MAX, policy) {
                assert_eq!(result, Err(FeePolicyUpdateError::RevisionExhausted));
            }
        });
    }

    #[test]
    fn policy_update_checks_live_cap_for_sell_and_all_eight_tiers_without_clamping_storage() {
        with_update_accounts(|accounts, engine, coordinator| {
            for cap in [0, 9, 11, 1_999, 2_001, u16::MAX] {
                update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = cap);
                for result in validate_both(accounts, engine, coordinator, 7, replacement(accounts))
                {
                    assert_eq!(result, Err(FeePolicyUpdateError::InvalidProtocolCap));
                }
            }
            for cap in [10, 20, 100, 2_000] {
                update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = cap);
                let mut policy = replacement(accounts);
                policy.buy_tier_count = 1;
                policy.buy_tiers = [BuyFeeTierV1::default(); 8];
                policy.buy_tiers[0].fee_bps = cap;
                policy.sell_fee_bps = cap;
                for result in validate_both(accounts, engine, coordinator, 7, policy) {
                    let validated = result.unwrap();
                    assert_eq!(validated.previous().buy_tiers[1].fee_bps, 100);
                    assert_eq!(validated.protocol_cap_bps(), cap);
                }
            }
            update::<ProtocolState>(&accounts[1], |state| state.max_swap_fee_bps = 10);
            let mut policy = replacement(accounts);
            policy.buy_tier_count = 8;
            policy.sell_fee_bps = 10;
            for (index, tier) in policy.buy_tiers.iter_mut().enumerate() {
                *tier = BuyFeeTierV1 {
                    starts_at_outstanding: index as u64 * 100,
                    fee_bps: 10,
                };
            }
            assert!(
                validate_both(accounts, engine, coordinator, 7, policy.clone())
                    .iter()
                    .all(Result::is_ok)
            );
            policy.buy_tiers[7].fee_bps = 20;
            for result in validate_both(accounts, engine, coordinator, 7, policy.clone()) {
                assert_eq!(result, Err(FeePolicyUpdateError::RateExceedsProtocolCap));
            }
            policy.buy_tiers[7].fee_bps = 10;
            policy.sell_fee_bps = 20;
            for result in validate_both(accounts, engine, coordinator, 7, policy) {
                assert_eq!(result, Err(FeePolicyUpdateError::RateExceedsProtocolCap));
            }
        });
    }

    #[test]
    fn policy_update_authenticates_protocol_state_independently_on_both_paths() {
        with_update_accounts(|accounts, engine, coordinator| {
            let policy = replacement(accounts);
            let original = bytes(&accounts[1]);
            for mutation in 0..6 {
                let mut forged = accounts.to_vec();
                match mutation {
                    0 => forged[1].key = &WRONG,
                    1 => forged[1].owner = &WRONG,
                    2 => forged[1].executable = true,
                    3 => update::<ProtocolState>(&forged[1], |state| {
                        state.bump = state.bump.wrapping_sub(1)
                    }),
                    4 => forged[1].try_borrow_mut_data().unwrap()[8] = 2,
                    _ => forged[1].try_borrow_mut_data().unwrap()[0] ^= 1,
                }
                assert!(
                    validate_both(&forged, engine, coordinator, 7, policy.clone())
                        .iter()
                        .all(Result::is_err)
                );
                accounts[1]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
            let coordinator_data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 7,
                policy: policy.clone(),
            }
            .encode()
            .unwrap();
            let engine_data = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 7,
                policy,
            }
            .encode()
            .unwrap();
            let _borrow = accounts[1].try_borrow_mut_data().unwrap();
            let expected = Err(FeePolicyUpdateError::Runtime(RuntimeError::Program(
                ProgramError::AccountBorrowFailed,
            )));
            assert_eq!(
                validate_coordinator_fee_policy_update(
                    coordinator,
                    coordinator,
                    engine,
                    accounts,
                    &coordinator_data
                ),
                expected
            );
            assert_eq!(
                validate_engine_fee_policy_update(
                    engine,
                    engine,
                    coordinator,
                    &engine_accounts(accounts),
                    &engine_data
                ),
                expected
            );
        });
    }

    #[test]
    fn policy_update_rejects_request_substitutions_privileges_aliases_and_malformed_messages() {
        with_update_accounts(|accounts, engine, coordinator| {
            let policy = replacement(accounts);
            let coordinator_data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 7,
                policy: policy.clone(),
            }
            .encode()
            .unwrap();
            let engine_data = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 7,
                policy,
            }
            .encode()
            .unwrap();
            assert!(crate::decode_coordinator_instruction(
                coordinator,
                coordinator,
                &coordinator_data
            )
            .is_err());
            assert!(crate::decode_engine_instruction(engine, engine, &engine_data).is_err());
            for (is_engine, infos, data, other_data) in [
                (
                    false,
                    accounts.to_vec(),
                    coordinator_data.clone(),
                    engine_data.clone(),
                ),
                (
                    true,
                    engine_accounts(accounts),
                    engine_data,
                    coordinator_data,
                ),
            ] {
                let executing = if is_engine { engine } else { coordinator };
                let validate = |infos: &[AccountInfo<'_>], payload: &[u8], program: &Pubkey| {
                    if is_engine {
                        validate_engine_fee_policy_update(
                            program,
                            engine,
                            coordinator,
                            infos,
                            payload,
                        )
                    } else {
                        validate_coordinator_fee_policy_update(
                            program,
                            coordinator,
                            engine,
                            infos,
                            payload,
                        )
                    }
                };
                assert_eq!(
                    validate(&infos, &data, &WRONG),
                    Err(FeePolicyUpdateError::Runtime(RuntimeError::WrongProgram))
                );
                assert!(validate(&infos, &other_data, executing).is_err());
                for length in 0..data.len() {
                    assert!(validate(&infos, &data[..length], executing).is_err());
                }
                let mut trailing = data.clone();
                trailing.push(0);
                assert!(validate(&infos, &trailing, executing).is_err());
                for offset in [0, 16, 17, 56] {
                    let mut malformed = data.clone();
                    malformed[offset] = if offset == 17 { 9 } else { 255 };
                    assert!(
                        validate(&infos, &malformed, executing).is_err(),
                        "offset {offset}"
                    );
                }
                for index in 0..infos.len() {
                    assert!(validate(&infos[..index], &data, executing).is_err());
                    for mutation in 0..4 {
                        let mut forged = infos.clone();
                        match mutation {
                            0 => forged[index].key = &WRONG,
                            1 => forged[index].is_signer = !forged[index].is_signer,
                            2 => forged[index].is_writable = !forged[index].is_writable,
                            _ => forged[index].executable = !forged[index].executable,
                        }
                        assert!(
                            validate(&forged, &data, executing).is_err(),
                            "account {index}, mutation {mutation}, engine {is_engine}"
                        );
                    }
                    for other in index + 1..infos.len() {
                        let mut aliased = infos.clone();
                        aliased[other] = aliased[index].clone();
                        assert!(validate(&aliased, &data, executing).is_err());
                        let mut reordered = infos.clone();
                        reordered.swap(index, other);
                        assert!(validate(&reordered, &data, executing).is_err());
                    }
                }
                let mut extra = infos.clone();
                extra.push(infos[0].clone());
                assert!(validate(&extra, &data, executing).is_err());
            }
        });
    }

    #[test]
    fn policy_update_rejects_noncreator_and_divergent_storage_but_accepts_buy_only_edits() {
        with_update_accounts(|accounts, engine, coordinator| {
            let mut policy = replacement(accounts);
            policy.sell_fee_bps -= 10;
            policy.buy_tiers[1].starts_at_outstanding += 1;
            assert!(
                validate_both(accounts, engine, coordinator, 7, policy.clone())
                    .iter()
                    .all(Result::is_ok)
            );
            let mut forged = accounts.to_vec();
            forged[0].key = &WRONG;
            let data = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 7,
                policy: policy.clone(),
            }
            .encode()
            .unwrap();
            assert_eq!(
                validate_coordinator_fee_policy_update(
                    coordinator,
                    coordinator,
                    engine,
                    &forged,
                    &data
                ),
                Err(FeePolicyUpdateError::UnauthorizedOwner)
            );
            let original = bytes(&accounts[3]);
            for change_revision in [false, true] {
                update::<EnginePoolV2>(&accounts[3], |state| {
                    if change_revision {
                        state.fee_policy.revision += 1;
                    } else {
                        state.fee_policy.sell_fee_bps += 10;
                    }
                });
                for result in validate_both(accounts, engine, coordinator, 7, policy.clone()) {
                    assert_eq!(
                        result,
                        Err(FeePolicyUpdateError::Runtime(
                            RuntimeError::AccountRelationship
                        ))
                    );
                }
                accounts[3]
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_loaders_authenticate_without_mutation_or_update_authorization() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            for (lifecycle, pool_state) in [
                (Lifecycle::Open, EngineState::Trading),
                (Lifecycle::Paused, EngineState::Paused),
                (Lifecycle::Closed, EngineState::Unwound),
            ] {
                update::<SovereignV2>(sovereign, |state| {
                    state.lifecycle = lifecycle;
                    state.creator_control_renounced = true;
                });
                update::<EnginePoolV2>(pool, |state| state.pool_state = pool_state);
                let before = (
                    bytes(sovereign),
                    bytes(pool),
                    sovereign.lamports(),
                    pool.lamports(),
                );
                let loaded =
                    load_fee_policy_authority(sovereign, pool, engine, coordinator).unwrap();
                assert_eq!(loaded.sovereign.fee_policy, loaded.pool.fee_policy);
                assert_eq!(loaded.pool.fee_policy.revision, 7);
                assert_eq!(loaded.pool.fee_policy.buy_tiers[1].fee_bps, 100);
                assert_eq!(
                    load_engine_pool_v2(pool, engine, coordinator, sovereign.key),
                    Ok(loaded.pool.clone())
                );
                let mut unsigned = sovereign.clone();
                unsigned.is_signer = false;
                assert_eq!(
                    load_fee_policy_accounts(&unsigned, pool, engine, coordinator),
                    Ok(loaded)
                );
                assert_eq!(
                    load_fee_policy_authority(&unsigned, pool, engine, coordinator),
                    Err(RuntimeError::Program(
                        ProgramError::MissingRequiredSignature
                    ))
                );
                assert_eq!(
                    before,
                    (
                        bytes(sovereign),
                        bytes(pool),
                        sovereign.lamports(),
                        pool.lamports()
                    )
                );
            }
        });
    }

    #[test]
    fn fee_policy_loaders_reject_wrong_owners_executables_and_addresses() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            for is_pool in [false, true] {
                let original = if is_pool { pool } else { sovereign };
                for mutation in 0..3 {
                    let mut forged = original.clone();
                    let expected = match mutation {
                        0 => {
                            forged.owner = &WRONG;
                            RuntimeError::Abi(AbiError::OwnerMismatch)
                        }
                        1 => {
                            forged.executable = true;
                            RuntimeError::ExecutableDataAccount
                        }
                        _ => {
                            forged.key = &WRONG;
                            if is_pool {
                                RuntimeError::Abi(AbiError::AddressMismatch)
                            } else {
                                RuntimeError::Pda(PdaError::AddressMismatch)
                            }
                        }
                    };
                    let result = if is_pool {
                        load_fee_policy_authority(sovereign, &forged, engine, coordinator)
                    } else {
                        load_fee_policy_authority(&forged, pool, engine, coordinator)
                    };
                    assert_eq!(result, Err(expected));
                }
            }
            assert!(load_fee_policy_accounts(sovereign, pool, &WRONG, coordinator).is_err());
            assert!(load_fee_policy_accounts(sovereign, pool, engine, &WRONG).is_err());
        });
    }

    #[test]
    fn fee_policy_loaders_reject_forged_sovereign_links_and_each_policy_component() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            let original = bytes(sovereign);
            for field in 0..17 {
                update::<SovereignV2>(sovereign, |state| match field {
                    0 => state.bump = state.bump.wrapping_sub(1),
                    1 => state.sovereign_id += 1,
                    2 => state.engine_pool = WRONG.to_bytes(),
                    3 => state.engine_gor_vault = WRONG.to_bytes(),
                    4 => state.engine_token_vault = WRONG.to_bytes(),
                    5 => state.creator = WRONG.to_bytes(),
                    6 => state.token_mint = WRONG.to_bytes(),
                    7 => state.token_program = WRONG.to_bytes(),
                    8 => state.token_decimals += 1,
                    9 => state.base_price += 1,
                    10 => {
                        state.initial_spendable_inventory += 1;
                        state.fee_policy.initial_inventory += 1;
                    }
                    11 => state.fee_policy.revision += 1,
                    12 => state.fee_policy.sell_fee_bps += 10,
                    13 => state.fee_policy.buy_tiers[0].fee_bps += 10,
                    14 => state.fee_policy.buy_tiers[1].fee_bps += 10,
                    15 => state.fee_policy.buy_tiers[1].starts_at_outstanding += 1,
                    _ => {
                        state.fee_policy.buy_tier_count = 1;
                        state.fee_policy.buy_tiers[1] = BuyFeeTierV1::default();
                    }
                });
                assert!(
                    load_fee_policy_authority(sovereign, pool, engine, coordinator).is_err(),
                    "field {field}"
                );
                sovereign
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_loaders_reject_forged_pool_provenance_and_bumps() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            let original = bytes(pool);
            for field in 0..6 {
                update::<EnginePoolV2>(pool, |state| match field {
                    0 => state.bump = state.bump.wrapping_sub(1),
                    1 => state.gor_vault_bump = state.gor_vault_bump.wrapping_sub(1),
                    2 => state.sovereign = WRONG.to_bytes(),
                    3 => state.coordinator_program = WRONG.to_bytes(),
                    4 => state.gor_vault = WRONG.to_bytes(),
                    _ => state.token_vault = WRONG.to_bytes(),
                });
                assert!(
                    load_fee_policy_authority(sovereign, pool, engine, coordinator).is_err(),
                    "field {field}"
                );
                pool.try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
            }
        });
    }

    #[test]
    fn fee_policy_loaders_propagate_borrow_failures() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            for account in [sovereign, pool] {
                let _borrow = account.try_borrow_mut_data().unwrap();
                assert_eq!(
                    load_fee_policy_authority(sovereign, pool, engine, coordinator),
                    Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                );
            }
        });
    }

    #[test]
    fn fee_policy_loaders_reject_malformed_policy_and_outer_encoding() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            for (account, inventory_offset, policy_offset) in
                [(sovereign, 648, 656), (pool, 270, 390)]
            {
                let original = bytes(account);
                for (offset, value) in [
                    (0, 0),
                    (8, 1),
                    (inventory_offset, 0),
                    (policy_offset, 2),
                    (policy_offset + 1, 0),
                    (policy_offset + 40, 1),
                ] {
                    account.try_borrow_mut_data().unwrap()[offset] = value;
                    assert!(
                        load_fee_policy_authority(sovereign, pool, engine, coordinator).is_err(),
                        "offset {offset}"
                    );
                    account
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&original);
                }
            }
        });
    }

    #[test]
    fn fee_policy_loaders_do_not_reinterpret_frozen_accounts_in_either_direction() {
        with_accounts(|sovereign, pool, engine, coordinator| {
            assert!(crate::load_engine_authority(sovereign, pool, engine, coordinator).is_err());
            assert!(crate::load_engine_pool(pool, engine, coordinator, sovereign.key).is_err());
            for (account, name, length, is_pool) in [
                (sovereign, Sovereign::NAME, Sovereign::LEN, false),
                (pool, EnginePool::NAME, EnginePool::LEN, true),
            ] {
                let mut data = vec![0; length];
                data[..8].copy_from_slice(&discriminator("account", name));
                data[8] = 1;
                let mut lamports = 1;
                let legacy = AccountInfo::new(
                    account.key,
                    account.is_signer,
                    account.is_writable,
                    &mut lamports,
                    &mut data,
                    account.owner,
                    false,
                    0,
                );
                let result = if is_pool {
                    load_fee_policy_authority(sovereign, &legacy, engine, coordinator)
                } else {
                    load_fee_policy_authority(&legacy, pool, engine, coordinator)
                };
                assert!(result.is_err());
            }
        });
    }
}
