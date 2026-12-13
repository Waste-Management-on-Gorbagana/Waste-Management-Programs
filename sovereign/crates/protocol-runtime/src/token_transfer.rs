use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::accounts::{EnginePool, EngineState};
use sovereign_protocol_abi::{instructions::TransferFeeQuote, AbiError};

use crate::{
    mint::load_mint,
    token_vault::{
        load_token_vault, load_token_vault_snapshot, load_wallet_token_snapshot,
        ExpectedWalletTokenAccount, WalletTokenAccountKind,
    },
    transfer_fee::{validate_transfer_fee_quote, TokenTransferAmounts},
    RuntimeError,
};

pub struct WalletTransferAccounts<'borrow, 'info> {
    pub source: &'borrow AccountInfo<'info>,
    pub mint: &'borrow AccountInfo<'info>,
    pub destination: &'borrow AccountInfo<'info>,
    pub authority: &'borrow AccountInfo<'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

pub struct WalletTransferRequest {
    pub source: ExpectedWalletTokenAccount,
    pub destination: ExpectedWalletTokenAccount,
    pub gross: u64,
    pub minimum_net: u64,
    pub quote: TransferFeeQuote,
}

pub struct VaultTransferAccounts<'borrow, 'info> {
    pub pool: &'borrow AccountInfo<'info>,
    pub source: &'borrow AccountInfo<'info>,
    pub mint: &'borrow AccountInfo<'info>,
    pub destination: &'borrow AccountInfo<'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

pub struct VaultTransferRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub destination: ExpectedWalletTokenAccount,
    pub gross: u64,
    pub minimum_net: u64,
    pub quote: TransferFeeQuote,
}

pub struct WalletToVaultAccounts<'borrow, 'info> {
    pub pool: &'borrow AccountInfo<'info>,
    pub transfer: WalletTransferAccounts<'borrow, 'info>,
}

pub struct WalletToVaultRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub source: ExpectedWalletTokenAccount,
    pub net: u64,
    pub gross_limit: u64,
    pub quote: TransferFeeQuote,
}

pub struct PlannedBuyRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub destination: ExpectedWalletTokenAccount,
    pub gor_input: u64,
    pub minimum_token_output: u64,
    pub effective_fee_bps: u16,
    pub maximum_swap_fee_bps: u16,
    pub quote: TransferFeeQuote,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Complete bin/GOR settlement or propagate an error to roll back the token transfer"]
pub struct VerifiedBuyTransfer {
    plan: sovereign_engine_math::BuyPlan,
    tokens: OutboundTokenSettlement,
    page_bytes: alloc::vec::Vec<alloc::vec::Vec<u8>>,
}

impl VerifiedBuyTransfer {
    pub fn plan(&self) -> &sovereign_engine_math::BuyPlan {
        &self.plan
    }

    pub fn tokens(&self) -> &OutboundTokenSettlement {
        &self.tokens
    }

    pub fn into_parts(self) -> (sovereign_engine_math::BuyPlan, OutboundTokenSettlement) {
        (self.plan, self.tokens)
    }

    pub(crate) fn into_settlement_parts(
        self,
    ) -> (
        sovereign_engine_math::BuyPlan,
        OutboundTokenSettlement,
        alloc::vec::Vec<alloc::vec::Vec<u8>>,
    ) {
        (self.plan, self.tokens, self.page_bytes)
    }
}

pub fn transfer_planned_buy(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedBuyRequest,
) -> Result<VerifiedBuyTransfer, RuntimeError> {
    transfer_planned_buy_preflight_with(
        executing_program,
        accounts,
        pages,
        request,
        |_, _| Ok(()),
        solana_cpi::invoke_signed,
    )
}

pub(crate) fn transfer_planned_buy_preflight_with(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedBuyRequest,
    preflight: impl FnOnce(&EnginePool, &sovereign_engine_math::BuyPlan) -> Result<(), RuntimeError>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<VerifiedBuyTransfer, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    if request.minimum_token_output == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let loaded = crate::bin_pages::load_buy_bins(
        accounts.pool,
        pages,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
    )?;
    let pool = loaded.pool();
    if request.effective_fee_bps > request.maximum_swap_fee_bps {
        return Err(RuntimeError::SwapFeeExceeded);
    }
    if request.destination.mint.to_bytes() != pool.token_mint
        || request.destination.token_program.to_bytes() != pool.token_program
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let active = validate_transfer_fee_quote(
        accounts.mint,
        &request.destination.mint,
        &request.destination.token_program,
        &request.quote,
    )?;
    let plan = loaded.plan_with_fee(request.gor_input, request.effective_fee_bps)?;
    let expected_tokens = active.for_gross(plan.gross_tokens)?;
    if expected_tokens.net == 0 {
        return Err(RuntimeError::Math(
            sovereign_engine_math::MathError::BuyNoFill,
        ));
    }
    if expected_tokens.net < request.minimum_token_output {
        return Err(RuntimeError::BuySlippageExceeded);
    }
    let keys = [
        accounts.pool.key,
        accounts.source.key,
        accounts.mint.key,
        accounts.destination.key,
        accounts.token_program.key,
        &request.destination.authority,
    ];
    let mut page_bytes = alloc::vec::Vec::with_capacity(pages.len());
    for page in pages {
        if keys.contains(&page.key) {
            return Err(RuntimeError::AccountRelationship);
        }
        page_bytes.push(
            page.try_borrow_data()
                .map_err(RuntimeError::Program)?
                .to_vec(),
        );
    }
    let transfer_request = VaultTransferRequest {
        engine_program: request.engine_program,
        coordinator_program: request.coordinator_program,
        sovereign: request.sovereign,
        destination: ExpectedWalletTokenAccount {
            ..request.destination
        },
        gross: plan.gross_tokens,
        minimum_net: request.minimum_token_output,
        quote: request.quote,
    };
    preflight(pool, &plan)?;
    let tokens = transfer_vault_tokens_for_settlement_with(
        executing_program,
        accounts,
        &transfer_request,
        invoke,
    )?;
    reconcile_planned_buy_transfer(plan, tokens, pool, expected_tokens, pages, page_bytes)
}

#[inline(never)]
fn reconcile_planned_buy_transfer(
    plan: sovereign_engine_math::BuyPlan,
    tokens: OutboundTokenSettlement,
    pool: &EnginePool,
    expected_tokens: TokenTransferAmounts,
    pages: &[AccountInfo<'_>],
    page_bytes: alloc::vec::Vec<alloc::vec::Vec<u8>>,
) -> Result<VerifiedBuyTransfer, RuntimeError> {
    if tokens.pool_before != *pool
        || tokens.amounts() != expected_tokens
        || tokens.pool_after.spendable_token_reserve != plan.spendable_token_reserve
    {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    for (page, before) in pages.iter().zip(&page_bytes) {
        if &**page.try_borrow_data().map_err(RuntimeError::Program)? != before.as_slice() {
            return Err(RuntimeError::BinAccountingMismatch);
        }
    }
    Ok(VerifiedBuyTransfer {
        plan,
        tokens,
        page_bytes,
    })
}

pub struct PlannedSellRequest {
    pub engine_program: Pubkey,
    pub coordinator_program: Pubkey,
    pub sovereign: Pubkey,
    pub source: ExpectedWalletTokenAccount,
    pub gross_limit: u64,
    pub minimum_gor_output: u64,
    pub effective_fee_bps: u16,
    pub maximum_swap_fee_bps: u16,
    pub quote: TransferFeeQuote,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "Complete bin/GOR settlement or propagate an error to roll back the token transfer"]
pub struct VerifiedSellTransfer {
    plan: sovereign_engine_math::SellPlan,
    tokens: InboundTokenSettlement,
}

impl VerifiedSellTransfer {
    pub fn plan(&self) -> &sovereign_engine_math::SellPlan {
        &self.plan
    }

    pub fn tokens(&self) -> &InboundTokenSettlement {
        &self.tokens
    }

    pub fn into_parts(self) -> (sovereign_engine_math::SellPlan, InboundTokenSettlement) {
        (self.plan, self.tokens)
    }
}

pub fn transfer_planned_sell(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
) -> Result<VerifiedSellTransfer, RuntimeError> {
    transfer_planned_sell_with(
        executing_program,
        accounts,
        pages,
        request,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

fn transfer_planned_sell_with(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<VerifiedSellTransfer, RuntimeError> {
    transfer_planned_sell_preflight_with(
        executing_program,
        accounts,
        pages,
        request,
        |_, _| Ok(()),
        invoke,
    )
}

#[inline(never)]
pub(crate) fn transfer_planned_sell_preflight_with(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    pages: &[AccountInfo<'_>],
    request: &PlannedSellRequest,
    preflight: impl FnOnce(&EnginePool, &sovereign_engine_math::SellPlan) -> Result<(), RuntimeError>,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<VerifiedSellTransfer, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    let loaded = crate::bin_pages::load_sell_bins(
        accounts.pool,
        pages,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
    )?;
    let pool = loaded.pool();
    if request.effective_fee_bps > request.maximum_swap_fee_bps {
        return Err(RuntimeError::SwapFeeExceeded);
    }
    if request.source.mint.to_bytes() != pool.token_mint
        || request.source.token_program.to_bytes() != pool.token_program
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let active = validate_transfer_fee_quote(
        accounts.transfer.mint,
        &request.source.mint,
        &request.source.token_program,
        &request.quote,
    )?;
    let plan = loaded.plan_with_fee(
        active.for_gross(request.gross_limit)?.net,
        request.effective_fee_bps,
    )?;
    if plan.amounts.net_gor_output < request.minimum_gor_output {
        return Err(RuntimeError::SellSlippageExceeded);
    }
    if plan.next_active_bin.is_none() {
        return Err(RuntimeError::SellCursorUnresolved);
    }
    let keys = [
        accounts.pool.key,
        accounts.transfer.source.key,
        accounts.transfer.destination.key,
        accounts.transfer.mint.key,
        accounts.transfer.authority.key,
        accounts.transfer.token_program.key,
    ];
    let mut page_bytes = alloc::vec::Vec::with_capacity(pages.len());
    for page in pages {
        if keys.contains(&page.key) {
            return Err(RuntimeError::AccountRelationship);
        }
        page_bytes.push(
            page.try_borrow_data()
                .map_err(RuntimeError::Program)?
                .to_vec(),
        );
    }
    let transfer_request = WalletToVaultRequest {
        engine_program: request.engine_program,
        coordinator_program: request.coordinator_program,
        sovereign: request.sovereign,
        source: ExpectedWalletTokenAccount { ..request.source },
        net: plan.net_tokens,
        gross_limit: request.gross_limit,
        quote: request.quote,
    };
    preflight(pool, &plan)?;
    let tokens = transfer_wallet_to_vault_for_settlement_with(
        executing_program,
        accounts,
        &transfer_request,
        invoke,
    )?;
    for (page, before) in pages.iter().zip(page_bytes) {
        if &**page.try_borrow_data().map_err(RuntimeError::Program)? != before.as_slice() {
            return Err(RuntimeError::BinAccountingMismatch);
        }
    }
    Ok(VerifiedSellTransfer { plan, tokens })
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "A verified transfer must be included in complete atomic settlement or rolled back"]
pub struct OutboundTokenSettlement {
    pool_before: EnginePool,
    pool_after: EnginePool,
    amounts: TokenTransferAmounts,
}

impl OutboundTokenSettlement {
    pub fn amounts(&self) -> TokenTransferAmounts {
        self.amounts
    }

    pub fn apply_to(self, pool: &mut EnginePool) -> Result<TokenTransferAmounts, RuntimeError> {
        if *pool != self.pool_before {
            return Err(RuntimeError::TokenSettlementMismatch);
        }
        *pool = self.pool_after;
        Ok(self.amounts)
    }
}

pub(crate) fn prepare_outbound_token_settlement(
    pool: &EnginePool,
    gross: u64,
) -> Result<EnginePool, RuntimeError> {
    if pool.pool_state != EngineState::Trading
        || gross == 0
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
        .checked_sub(gross)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.outstanding_settled_tokens = pool
        .outstanding_settled_tokens
        .checked_add(gross)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.cumulative_gross_buy_token_debits =
        pool.cumulative_gross_buy_token_debits.saturating_add(gross);
    Ok(next)
}

pub fn transfer_vault_tokens_for_settlement(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    request: &VaultTransferRequest,
) -> Result<OutboundTokenSettlement, RuntimeError> {
    transfer_vault_tokens_for_settlement_with(
        executing_program,
        accounts,
        request,
        solana_cpi::invoke_signed,
    )
}

fn transfer_vault_tokens_for_settlement_with(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    request: &VaultTransferRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<OutboundTokenSettlement, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    if !accounts.pool.is_writable {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    let pool_before = crate::load_engine_pool(
        accounts.pool,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
    )?;
    let pool_after = prepare_outbound_token_settlement(&pool_before, request.gross)?;
    let amounts = transfer_vault_with(executing_program, accounts, request, invoke)?;
    Ok(OutboundTokenSettlement {
        pool_before,
        pool_after,
        amounts,
    })
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "A verified transfer must be included in complete atomic settlement or rolled back"]
pub struct InboundTokenSettlement {
    pool_before: EnginePool,
    pool_after: EnginePool,
    amounts: TokenTransferAmounts,
    gross_untransferred: u64,
}

impl InboundTokenSettlement {
    pub fn amounts(&self) -> TokenTransferAmounts {
        self.amounts
    }

    pub fn gross_untransferred(&self) -> u64 {
        self.gross_untransferred
    }

    pub fn apply_to(self, pool: &mut EnginePool) -> Result<TokenTransferAmounts, RuntimeError> {
        if *pool != self.pool_before {
            return Err(RuntimeError::TokenSettlementMismatch);
        }
        *pool = self.pool_after;
        Ok(self.amounts)
    }
}

pub fn transfer_wallet_to_vault_for_settlement(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    request: &WalletToVaultRequest,
) -> Result<InboundTokenSettlement, RuntimeError> {
    transfer_wallet_to_vault_for_settlement_with(
        executing_program,
        accounts,
        request,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

pub(crate) fn prepare_inbound_token_settlement(
    pool: &EnginePool,
    net: u64,
) -> Result<EnginePool, RuntimeError> {
    if pool.pool_state != EngineState::Trading
        || net == 0
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
    {
        return Err(RuntimeError::TokenSettlementMismatch);
    }
    let mut next = pool.clone();
    next.outstanding_settled_tokens = pool
        .outstanding_settled_tokens
        .checked_sub(net)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.spendable_token_reserve = pool
        .spendable_token_reserve
        .checked_add(net)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    next.cumulative_net_sell_token_credits =
        pool.cumulative_net_sell_token_credits.saturating_add(net);
    Ok(next)
}

fn transfer_wallet_to_vault_for_settlement_with(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    request: &WalletToVaultRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<InboundTokenSettlement, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    if !accounts.pool.is_writable {
        return Err(RuntimeError::Program(ProgramError::InvalidAccountData));
    }
    let pool_before = crate::load_engine_pool(
        accounts.pool,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
    )?;
    let pool_after = prepare_inbound_token_settlement(&pool_before, request.net)?;
    let amounts = transfer_wallet_to_vault_with(executing_program, accounts, request, invoke)?;
    let gross_untransferred = request
        .gross_limit
        .checked_sub(amounts.gross)
        .ok_or(RuntimeError::TokenSettlementMismatch)?;
    Ok(InboundTokenSettlement {
        pool_before,
        pool_after,
        amounts,
        gross_untransferred,
    })
}

pub fn transfer_wallet_to_vault_checked(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    request: &WalletToVaultRequest,
) -> Result<TokenTransferAmounts, RuntimeError> {
    transfer_wallet_to_vault_with(
        executing_program,
        accounts,
        request,
        |instruction, infos| solana_cpi::invoke_signed(instruction, infos, &[]),
    )
}

fn transfer_wallet_to_vault_with(
    executing_program: &Pubkey,
    accounts: WalletToVaultAccounts<'_, '_>,
    request: &WalletToVaultRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<TokenTransferAmounts, RuntimeError> {
    let transfer = &accounts.transfer;
    if executing_program != &request.engine_program
        || !transfer.token_program.executable
        || transfer.token_program.key != &request.source.token_program
    {
        return Err(RuntimeError::WrongProgram);
    }
    let keys = [
        accounts.pool.key,
        transfer.source.key,
        transfer.mint.key,
        transfer.destination.key,
        transfer.authority.key,
        transfer.token_program.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if transfer.authority.key != &request.source.authority {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if !transfer.authority.is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    if transfer.authority.executable
        || !transfer.source.is_writable
        || !transfer.destination.is_writable
    {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    if request.net == 0 || request.gross_limit == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let loaded = load_token_vault(
        accounts.pool,
        transfer.destination,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        transfer.mint,
    )?;
    if request.source.mint.to_bytes() != loaded.pool.token_mint
        || request.source.token_program.to_bytes() != loaded.pool.token_program
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let source_before =
        load_wallet_token_snapshot(transfer.source, transfer.mint, &request.source)?;
    let mint = load_mint(
        transfer.mint,
        &request.source.mint,
        &request.source.token_program,
    )?;
    let active = validate_transfer_fee_quote(
        transfer.mint,
        &request.source.mint,
        &request.source.token_program,
        &request.quote,
    )?;
    let plan = active
        .plan_exact_net_transfer(
            request.net,
            request.gross_limit,
            source_before,
            loaded.snapshot(),
        )
        .map_err(|error| {
            if error == RuntimeError::TokenCreditOverflow {
                RuntimeError::TokenSurplusRequiresSweep
            } else {
                error
            }
        })?;
    let instruction_request = WalletTransferRequest {
        source: ExpectedWalletTokenAccount { ..request.source },
        destination: ExpectedWalletTokenAccount {
            address: *transfer.destination.key,
            mint: request.source.mint,
            authority: *accounts.pool.key,
            token_program: request.source.token_program,
            kind: WalletTokenAccountKind::Trader,
        },
        gross: plan.amounts().gross,
        minimum_net: request.net,
        quote: request.quote,
    };
    let instruction = build_transfer(
        &instruction_request,
        mint.base.decimals,
        mint.transfer_fee_config.is_some(),
        plan.amounts().withheld,
    )?;
    let mint_before = transfer
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    let pool_before = accounts
        .pool
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    invoke(
        &instruction,
        &[
            transfer.source.clone(),
            transfer.mint.clone(),
            transfer.destination.clone(),
            transfer.authority.clone(),
            transfer.token_program.clone(),
        ],
    )
    .map_err(RuntimeError::Program)?;
    if &**transfer
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != mint_before.as_slice()
    {
        return Err(RuntimeError::MintPolicy);
    }
    if &**accounts
        .pool
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != pool_before.as_slice()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let source_after = load_wallet_token_snapshot(transfer.source, transfer.mint, &request.source)?;
    let destination_after = load_token_vault_snapshot(
        accounts.pool,
        transfer.destination,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        transfer.mint,
    )?;
    plan.validate_post_transfer(source_after, destination_after)
}

pub fn transfer_vault_tokens_checked(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    request: &VaultTransferRequest,
) -> Result<TokenTransferAmounts, RuntimeError> {
    transfer_vault_with(
        executing_program,
        accounts,
        request,
        solana_cpi::invoke_signed,
    )
}

fn transfer_vault_with(
    executing_program: &Pubkey,
    accounts: VaultTransferAccounts<'_, '_>,
    request: &VaultTransferRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>], &[&[&[u8]]]) -> Result<(), ProgramError>,
) -> Result<TokenTransferAmounts, RuntimeError> {
    if executing_program != &request.engine_program {
        return Err(RuntimeError::WrongProgram);
    }
    let keys = [
        accounts.pool.key,
        accounts.source.key,
        accounts.mint.key,
        accounts.destination.key,
        accounts.token_program.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) || **key == request.destination.authority {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if !accounts.source.is_writable || !accounts.destination.is_writable {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    if !accounts.token_program.executable
        || accounts.token_program.key != &request.destination.token_program
    {
        return Err(RuntimeError::WrongProgram);
    }
    if request.gross == 0 || request.minimum_net == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let loaded = load_token_vault(
        accounts.pool,
        accounts.source,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        accounts.mint,
    )?;
    let pool = &loaded.pool;
    if request.destination.token_program.to_bytes() != pool.token_program
        || request.destination.mint.to_bytes() != pool.token_mint
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if request.gross > pool.spendable_token_reserve {
        return Err(RuntimeError::InsufficientTokenBalance);
    }
    let destination_before =
        load_wallet_token_snapshot(accounts.destination, accounts.mint, &request.destination)?;
    let mint = load_mint(
        accounts.mint,
        &request.destination.mint,
        &request.destination.token_program,
    )?;
    let active = validate_transfer_fee_quote(
        accounts.mint,
        &request.destination.mint,
        &request.destination.token_program,
        &request.quote,
    )?;
    let plan = active.plan_transfer(request.gross, loaded.snapshot(), destination_before)?;
    if plan.amounts().net < request.minimum_net {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let instruction_request = WalletTransferRequest {
        source: ExpectedWalletTokenAccount {
            address: *accounts.source.key,
            mint: request.destination.mint,
            authority: *accounts.pool.key,
            token_program: request.destination.token_program,
            kind: WalletTokenAccountKind::Trader,
        },
        destination: ExpectedWalletTokenAccount {
            ..request.destination
        },
        gross: request.gross,
        minimum_net: request.minimum_net,
        quote: request.quote,
    };
    let instruction = build_transfer(
        &instruction_request,
        mint.base.decimals,
        mint.transfer_fee_config.is_some(),
        plan.amounts().withheld,
    )?;
    let mint_before = accounts
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    let pool_before = accounts
        .pool
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    let bump = [pool.bump];
    let seeds: &[&[u8]] = &[b"engine_pool", &pool.sovereign, &bump];
    invoke(
        &instruction,
        &[
            accounts.source.clone(),
            accounts.mint.clone(),
            accounts.destination.clone(),
            accounts.pool.clone(),
            accounts.token_program.clone(),
        ],
        &[seeds],
    )
    .map_err(RuntimeError::Program)?;
    if &**accounts
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != mint_before.as_slice()
    {
        return Err(RuntimeError::MintPolicy);
    }
    if &**accounts
        .pool
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != pool_before.as_slice()
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let source_after = load_token_vault_snapshot(
        accounts.pool,
        accounts.source,
        &request.engine_program,
        &request.coordinator_program,
        &request.sovereign,
        accounts.mint,
    )?;
    let destination_after =
        load_wallet_token_snapshot(accounts.destination, accounts.mint, &request.destination)?;
    plan.validate_post_transfer(source_after, destination_after)
}

pub fn transfer_wallet_tokens_checked(
    accounts: WalletTransferAccounts<'_, '_>,
    request: &WalletTransferRequest,
) -> Result<TokenTransferAmounts, RuntimeError> {
    transfer_wallet_with(accounts, request, |instruction, infos| {
        solana_cpi::invoke_signed(instruction, infos, &[])
    })
}

fn transfer_wallet_with(
    accounts: WalletTransferAccounts<'_, '_>,
    request: &WalletTransferRequest,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'_>]) -> Result<(), ProgramError>,
) -> Result<TokenTransferAmounts, RuntimeError> {
    if request.source.mint != request.destination.mint
        || request.source.token_program != request.destination.token_program
    {
        return Err(RuntimeError::AccountRelationship);
    }
    if accounts.token_program.key != &request.source.token_program
        || !accounts.token_program.executable
    {
        return Err(RuntimeError::WrongProgram);
    }
    if accounts.authority.key != &request.source.authority {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if !accounts.authority.is_signer {
        return Err(RuntimeError::Program(
            ProgramError::MissingRequiredSignature,
        ));
    }
    if accounts.authority.executable
        || !accounts.source.is_writable
        || !accounts.destination.is_writable
    {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    let keys = [
        accounts.source.key,
        accounts.mint.key,
        accounts.destination.key,
        accounts.authority.key,
        accounts.token_program.key,
    ];
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    for wallet in [&request.source.authority, &request.destination.authority] {
        if [
            accounts.source.key,
            accounts.destination.key,
            accounts.mint.key,
            accounts.token_program.key,
        ]
        .contains(&wallet)
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    if request.gross == 0 || request.minimum_net == 0 {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let source_before =
        load_wallet_token_snapshot(accounts.source, accounts.mint, &request.source)?;
    let destination_before =
        load_wallet_token_snapshot(accounts.destination, accounts.mint, &request.destination)?;
    let mint = load_mint(
        accounts.mint,
        &request.source.mint,
        &request.source.token_program,
    )?;
    let active = validate_transfer_fee_quote(
        accounts.mint,
        &request.source.mint,
        &request.source.token_program,
        &request.quote,
    )?;
    let plan = active.plan_transfer(request.gross, source_before, destination_before)?;
    if plan.amounts().net < request.minimum_net {
        return Err(RuntimeError::Program(ProgramError::InvalidArgument));
    }
    let instruction = build_transfer(
        request,
        mint.base.decimals,
        mint.transfer_fee_config.is_some(),
        plan.amounts().withheld,
    )?;
    let mint_before = accounts
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        .to_vec();
    let infos = [
        accounts.source.clone(),
        accounts.mint.clone(),
        accounts.destination.clone(),
        accounts.authority.clone(),
        accounts.token_program.clone(),
    ];
    invoke(&instruction, &infos).map_err(RuntimeError::Program)?;
    if &**accounts
        .mint
        .try_borrow_data()
        .map_err(RuntimeError::Program)?
        != mint_before.as_slice()
    {
        return Err(RuntimeError::MintPolicy);
    }
    let source_after = load_wallet_token_snapshot(accounts.source, accounts.mint, &request.source)?;
    let destination_after =
        load_wallet_token_snapshot(accounts.destination, accounts.mint, &request.destination)?;
    plan.validate_post_transfer(source_after, destination_after)
}

pub(crate) fn build_transfer(
    request: &WalletTransferRequest,
    decimals: u8,
    has_fee: bool,
    withheld: u64,
) -> Result<Instruction, RuntimeError> {
    if has_fee {
        spl_token_2022::extension::transfer_fee::instruction::transfer_checked_with_fee(
            &request.source.token_program,
            &request.source.address,
            &request.source.mint,
            &request.destination.address,
            &request.source.authority,
            &[],
            request.gross,
            decimals,
            withheld,
        )
        .map_err(RuntimeError::Program)
    } else {
        spl_token_2022::instruction::transfer_checked(
            &request.source.token_program,
            &request.source.address,
            &request.source.mint,
            &request.destination.address,
            &request.source.authority,
            &[],
            request.gross,
            decimals,
        )
        .map_err(RuntimeError::Program)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        mint::tests::{base_mint, mint_bytes},
        token_vault::WalletTokenAccountKind,
    };
    use solana_program_option::COption;
    use solana_program_pack::Pack;
    use solana_pubkey::Pubkey;
    use sovereign_protocol_abi::pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM};
    use spl_token_2022::state::{Account, AccountState};

    fn with_vault_accounts(
        program: Pubkey,
        test: impl FnOnce(VaultTransferAccounts<'_, '_>, VaultTransferRequest),
    ) {
        with_vault_and_authority(program, |accounts, request, _| test(accounts, request));
    }

    fn with_vault_and_authority(
        program: Pubkey,
        test: impl for<'borrow, 'info> FnOnce(
            VaultTransferAccounts<'borrow, 'info>,
            VaultTransferRequest,
            &'borrow AccountInfo<'info>,
        ),
    ) {
        use crate::token_vault::tests::{account_bytes, pool_fixture};
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array(
            sovereign_protocol_abi::pda::CoordinatorPda::Sovereign { sovereign_id: 7 }
                .derive(&coordinator.to_bytes())
                .unwrap()
                .address,
        );
        let (pool_key, pool) = pool_fixture(&engine, &coordinator, &sovereign, &program);
        let keys = [
            Pubkey::new_from_array(pool.token_vault),
            Pubkey::new_from_array(pool.token_mint),
            Pubkey::new_from_array([8; 32]),
            pool_key,
            program,
            Pubkey::new_from_array([9; 32]),
        ];
        let owner = Pubkey::new_from_array([9; 32]);
        let base = Account {
            mint: keys[1],
            owner: pool_key,
            amount: 107,
            delegate: COption::None,
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 0,
            close_authority: COption::None,
        };
        let buffers = &mut [
            account_bytes(base, program == TOKEN_2022_PROGRAM, None),
            mint_bytes(base_mint(), None),
            account_bytes(
                Account {
                    owner,
                    amount: 10,
                    ..base
                },
                program == TOKEN_2022_PROGRAM,
                None,
            ),
            sovereign_protocol_abi::encode_account(&pool).unwrap(),
            alloc::vec![],
            alloc::vec![],
        ];
        let balances = &mut [1; 6];
        let infos: alloc::vec::Vec<_> = keys
            .iter()
            .zip(buffers.iter_mut())
            .zip(balances.iter_mut())
            .enumerate()
            .map(|(index, ((key, data), balance))| {
                AccountInfo::new(
                    key,
                    index == 5,
                    index == 0 || index == 2 || index == 3,
                    balance,
                    data,
                    if index == 3 { &engine } else { &program },
                    index == 4,
                    0,
                )
            })
            .collect();
        test(
            VaultTransferAccounts {
                source: &infos[0],
                mint: &infos[1],
                destination: &infos[2],
                pool: &infos[3],
                token_program: &infos[4],
            },
            VaultTransferRequest {
                engine_program: engine,
                coordinator_program: coordinator,
                sovereign,
                destination: ExpectedWalletTokenAccount {
                    address: keys[2],
                    mint: keys[1],
                    authority: owner,
                    token_program: program,
                    kind: WalletTokenAccountKind::Trader,
                },
                gross: 25,
                minimum_net: 25,
                quote: TransferFeeQuote {
                    epoch: 0,
                    basis_points: 0,
                    maximum_fee: 0,
                },
            },
            &infos[5],
        );
    }

    fn with_inbound_accounts(
        program: Pubkey,
        test: impl FnOnce(WalletToVaultAccounts<'_, '_>, WalletToVaultRequest),
    ) {
        with_vault_and_authority(program, |accounts, request, authority| {
            test(
                WalletToVaultAccounts {
                    pool: accounts.pool,
                    transfer: WalletTransferAccounts {
                        source: accounts.destination,
                        destination: accounts.source,
                        mint: accounts.mint,
                        token_program: accounts.token_program,
                        authority,
                    },
                },
                WalletToVaultRequest {
                    engine_program: request.engine_program,
                    coordinator_program: request.coordinator_program,
                    sovereign: request.sovereign,
                    source: request.destination,
                    net: 4,
                    gross_limit: 9,
                    quote: request.quote,
                },
            );
        });
    }

    pub(crate) fn set_token_amount(
        account: &AccountInfo<'_>,
        amount: u64,
    ) -> Result<(), ProgramError> {
        let mut data = account.try_borrow_mut_data()?;
        let mut base = Account::unpack(&data[..Account::LEN])?;
        base.amount = amount;
        Account::pack(base, &mut data[..Account::LEN])
    }

    #[test]
    fn outbound_settlement_preparation_conserves_gross_inventory_and_saturates_volume() {
        use crate::token_vault::tests::pool_fixture;
        let (_, mut pool) = pool_fixture(
            &Pubkey::new_from_array([5; 32]),
            &Pubkey::new_from_array([6; 32]),
            &Pubkey::new_from_array([7; 32]),
            &LEGACY_TOKEN_PROGRAM,
        );
        pool.initial_spendable_inventory = 125;
        pool.outstanding_settled_tokens = 25;
        for volume in [0, u64::MAX - 2, u64::MAX] {
            pool.cumulative_gross_buy_token_debits = volume;
            for gross in [1, 25, 100] {
                let next = prepare_outbound_token_settlement(&pool, gross).unwrap();
                let mut expected = pool.clone();
                expected.spendable_token_reserve -= gross;
                expected.outstanding_settled_tokens += gross;
                expected.cumulative_gross_buy_token_debits = volume.saturating_add(gross);
                assert_eq!(next, expected);
                assert_eq!(
                    next.initial_spendable_inventory - next.spendable_token_reserve,
                    next.outstanding_settled_tokens
                );
            }
        }
        for gross in [0, 101] {
            assert_eq!(
                prepare_outbound_token_settlement(&pool, gross),
                Err(RuntimeError::TokenSettlementMismatch)
            );
        }
        pool.initial_spendable_inventory = u64::MAX;
        pool.outstanding_settled_tokens = u64::MAX - 100;
        assert_eq!(
            prepare_outbound_token_settlement(&pool, 100)
                .unwrap()
                .outstanding_settled_tokens,
            u64::MAX
        );
        pool.outstanding_settled_tokens += 1;
        assert_eq!(
            prepare_outbound_token_settlement(&pool, 1),
            Err(RuntimeError::TokenSettlementMismatch)
        );
    }

    #[test]
    fn verified_outbound_settlement_applies_only_token_fields_and_restores_surplus() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_vault_accounts(program, |accounts, request| {
                let original = crate::load_engine_pool(
                    accounts.pool,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                let pool_account = accounts.pool.clone();
                let vault = accounts.source.clone();
                let mint = accounts.mint.clone();
                let receipt = transfer_vault_tokens_for_settlement_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    |_, infos, _| move_vault_tokens(infos, 35),
                )
                .unwrap();
                let amounts = receipt.amounts();
                assert_eq!(
                    amounts,
                    TokenTransferAmounts {
                        gross: 25,
                        net: 25,
                        withheld: 0
                    }
                );
                assert_eq!(
                    &**pool_account.try_borrow_data().unwrap(),
                    sovereign_protocol_abi::encode_account(&original).unwrap()
                );
                let mut staged = original.clone();
                assert_eq!(receipt.apply_to(&mut staged), Ok(amounts));
                let mut expected = original;
                expected.spendable_token_reserve -= 25;
                expected.outstanding_settled_tokens += 25;
                expected.cumulative_gross_buy_token_debits += 25;
                assert_eq!(staged, expected);
                pool_account
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&sovereign_protocol_abi::encode_account(&staged).unwrap());
                let settled = load_token_vault(
                    &pool_account,
                    &vault,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                    &mint,
                )
                .unwrap();
                assert_eq!(settled.unsolicited_surplus, 7);
            });
        }
    }

    #[test]
    fn outbound_settlement_rejects_invalid_accounting_before_transfer() {
        for case in [
            "caller",
            "readonly",
            "paused",
            "inventory",
            "exposure",
            "zero",
            "reserve",
        ] {
            with_vault_accounts(LEGACY_TOKEN_PROGRAM, |accounts, mut request| {
                let mut pool_account = accounts.pool.clone();
                let mut pool = crate::load_engine_pool(
                    accounts.pool,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                let mut executing = request.engine_program;
                match case {
                    "caller" => executing = request.coordinator_program,
                    "readonly" => pool_account.is_writable = false,
                    "paused" => pool.pool_state = EngineState::Paused,
                    "inventory" => pool.initial_spendable_inventory = 99,
                    "exposure" => pool.outstanding_settled_tokens = 1,
                    "zero" => request.gross = 0,
                    "reserve" => request.gross = 101,
                    _ => unreachable!(),
                }
                pool_account
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&sovereign_protocol_abi::encode_account(&pool).unwrap());
                let result = transfer_vault_tokens_for_settlement_with(
                    &executing,
                    VaultTransferAccounts {
                        pool: &pool_account,
                        ..accounts
                    },
                    &request,
                    |_, _, _| panic!("invalid outbound accounting must not invoke"),
                );
                let expected = match case {
                    "caller" => RuntimeError::WrongProgram,
                    "readonly" => RuntimeError::Program(ProgramError::InvalidAccountData),
                    _ => RuntimeError::TokenSettlementMismatch,
                };
                assert_eq!(result, Err(expected), "{case}");
            });
        }
    }

    #[test]
    fn outbound_settlement_rejects_changed_staging_without_overwriting_it() {
        for case in [
            "principal",
            "fees",
            "reserve",
            "exposure",
            "volume",
            "cursor",
            "lifecycle",
        ] {
            with_vault_accounts(LEGACY_TOKEN_PROGRAM, |accounts, request| {
                let mut staged = crate::load_engine_pool(
                    accounts.pool,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                let receipt = transfer_vault_tokens_for_settlement_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    |_, infos, _| move_vault_tokens(infos, 35),
                )
                .unwrap();
                match case {
                    "principal" => staged.principal_gor_reserve += 1,
                    "fees" => staged.unclaimed_creator_fees += 1,
                    "reserve" => staged.spendable_token_reserve -= 1,
                    "exposure" => staged.outstanding_settled_tokens += 1,
                    "volume" => staged.cumulative_gross_buy_token_debits += 1,
                    "cursor" => staged.active_bin += 1,
                    "lifecycle" => staged.pool_state = EngineState::Paused,
                    _ => unreachable!(),
                }
                let before = staged.clone();
                assert_eq!(
                    receipt.apply_to(&mut staged),
                    Err(RuntimeError::TokenSettlementMismatch),
                    "{case}"
                );
                assert_eq!(staged, before);
            });
        }
    }

    #[test]
    fn inbound_settlement_preparation_conserves_inventory_and_saturates_telemetry() {
        use crate::token_vault::tests::pool_fixture;
        let (_, mut pool) = pool_fixture(
            &Pubkey::new_from_array([5; 32]),
            &Pubkey::new_from_array([6; 32]),
            &Pubkey::new_from_array([7; 32]),
            &LEGACY_TOKEN_PROGRAM,
        );
        pool.initial_spendable_inventory = 125;
        pool.outstanding_settled_tokens = 25;
        pool.cumulative_gross_buy_token_debits = 25;
        for volume in [0, u64::MAX - 2, u64::MAX] {
            pool.cumulative_net_sell_token_credits = volume;
            for net in [1, 4, 25] {
                let next = prepare_inbound_token_settlement(&pool, net).unwrap();
                let mut expected = pool.clone();
                expected.spendable_token_reserve += net;
                expected.outstanding_settled_tokens -= net;
                expected.cumulative_net_sell_token_credits = volume.saturating_add(net);
                assert_eq!(next, expected);
                assert_eq!(
                    next.initial_spendable_inventory - next.spendable_token_reserve,
                    next.outstanding_settled_tokens
                );
            }
        }
        pool.initial_spendable_inventory = u64::MAX;
        pool.spendable_token_reserve = u64::MAX - 4;
        pool.outstanding_settled_tokens = 4;
        let next = prepare_inbound_token_settlement(&pool, 4).unwrap();
        assert_eq!(next.spendable_token_reserve, u64::MAX);
        assert_eq!(next.outstanding_settled_tokens, 0);
        assert_eq!(
            prepare_inbound_token_settlement(&pool, 5),
            Err(RuntimeError::TokenSettlementMismatch)
        );
        pool.spendable_token_reserve = u64::MAX;
        assert_eq!(
            prepare_inbound_token_settlement(&pool, 1),
            Err(RuntimeError::TokenSettlementMismatch)
        );
    }

    fn seed_inbound_settlement_pool(
        accounts: &WalletToVaultAccounts<'_, '_>,
        request: &WalletToVaultRequest,
    ) -> EnginePool {
        let mut pool = crate::load_engine_pool(
            accounts.pool,
            &request.engine_program,
            &request.coordinator_program,
            &request.sovereign,
        )
        .unwrap();
        pool.initial_spendable_inventory = 110;
        pool.outstanding_settled_tokens = 10;
        pool.cumulative_gross_buy_token_debits = 10;
        accounts
            .pool
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&sovereign_protocol_abi::encode_account(&pool).unwrap());
        pool
    }

    #[test]
    fn verified_inbound_settlement_applies_only_token_fields_and_restores_surplus() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for net in [4, 10] {
                with_inbound_accounts(program, |accounts, mut request| {
                    request.net = net;
                    request.gross_limit = 10;
                    let original = seed_inbound_settlement_pool(&accounts, &request);
                    let pool_account = accounts.pool.clone();
                    let vault = accounts.transfer.destination.clone();
                    let mint = accounts.transfer.mint.clone();
                    let receipt = transfer_wallet_to_vault_for_settlement_with(
                        &request.engine_program,
                        accounts,
                        &request,
                        |_, infos| {
                            set_token_amount(&infos[0], 10 - net)?;
                            set_token_amount(&infos[2], 107 + net)
                        },
                    )
                    .unwrap();
                    let amounts = receipt.amounts();
                    assert_eq!(
                        amounts,
                        TokenTransferAmounts {
                            gross: net,
                            net,
                            withheld: 0
                        }
                    );
                    assert_eq!(receipt.gross_untransferred(), 10 - net);
                    assert_eq!(
                        &**pool_account.try_borrow_data().unwrap(),
                        sovereign_protocol_abi::encode_account(&original).unwrap()
                    );
                    let mut staged = original.clone();
                    assert_eq!(receipt.apply_to(&mut staged), Ok(amounts));
                    let mut expected = original;
                    expected.spendable_token_reserve += net;
                    expected.outstanding_settled_tokens -= net;
                    expected.cumulative_net_sell_token_credits += net;
                    assert_eq!(staged, expected);
                    pool_account
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&sovereign_protocol_abi::encode_account(&staged).unwrap());
                    let settled = load_token_vault(
                        &pool_account,
                        &vault,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        &mint,
                    )
                    .unwrap();
                    assert_eq!(settled.unsolicited_surplus, 7);
                    assert_eq!(settled.pool.outstanding_settled_tokens, 10 - net);
                });
            }
        }
    }

    #[test]
    fn inbound_settlement_rejects_invalid_accounting_before_any_transfer() {
        for case in [
            "paused",
            "unwound",
            "exposure",
            "inventory",
            "reserve",
            "zero",
            "readonly",
        ] {
            with_inbound_accounts(TOKEN_2022_PROGRAM, |accounts, mut request| {
                let mut pool = seed_inbound_settlement_pool(&accounts, &request);
                let mut pool_account = accounts.pool.clone();
                match case {
                    "paused" => pool.pool_state = EngineState::Paused,
                    "unwound" => pool.pool_state = EngineState::Unwound,
                    "exposure" => request.net = 11,
                    "inventory" => pool.initial_spendable_inventory = 99,
                    "reserve" => pool.spendable_token_reserve = 101,
                    "zero" => request.net = 0,
                    "readonly" => pool_account.is_writable = false,
                    _ => unreachable!(),
                }
                let original = sovereign_protocol_abi::encode_account(&pool).unwrap();
                pool_account
                    .try_borrow_mut_data()
                    .unwrap()
                    .copy_from_slice(&original);
                let vault = accounts.transfer.destination.clone();
                let before_vault = vault.try_borrow_data().unwrap().to_vec();
                let result = transfer_wallet_to_vault_for_settlement_with(
                    &request.engine_program,
                    WalletToVaultAccounts {
                        pool: &pool_account,
                        ..accounts
                    },
                    &request,
                    |_, _| panic!("invalid settlement must fail before CPI"),
                );
                let expected = if case == "readonly" {
                    RuntimeError::Program(ProgramError::InvalidAccountData)
                } else {
                    RuntimeError::TokenSettlementMismatch
                };
                assert_eq!(result, Err(expected), "{case}");
                assert_eq!(&**pool_account.try_borrow_data().unwrap(), original);
                assert_eq!(&**vault.try_borrow_data().unwrap(), before_vault);
            });
        }
    }

    #[test]
    fn inbound_settlement_rejects_stale_application_and_unverified_cpi() {
        for case in ["identity", "gor", "tokens", "fees"] {
            with_inbound_accounts(LEGACY_TOKEN_PROGRAM, |accounts, request| {
                let mut pool = seed_inbound_settlement_pool(&accounts, &request);
                let receipt = transfer_wallet_to_vault_for_settlement_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    |_, infos| {
                        set_token_amount(&infos[0], 6)?;
                        set_token_amount(&infos[2], 111)
                    },
                )
                .unwrap();
                match case {
                    "identity" => pool.sovereign[0] ^= 1,
                    "gor" => pool.principal_gor_reserve += 1,
                    "tokens" => pool.spendable_token_reserve += 4,
                    "fees" => pool.unclaimed_creator_fees += 1,
                    _ => unreachable!(),
                }
                let unchanged = pool.clone();
                assert_eq!(
                    receipt.apply_to(&mut pool),
                    Err(RuntimeError::TokenSettlementMismatch)
                );
                assert_eq!(pool, unchanged);
            });
        }
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_inbound_accounts(program, |accounts, request| {
                let original = seed_inbound_settlement_pool(&accounts, &request);
                let pool_account = accounts.pool.clone();
                assert_eq!(
                    transfer_wallet_to_vault_for_settlement(
                        &request.engine_program,
                        accounts,
                        &request
                    ),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
                assert_eq!(
                    &**pool_account.try_borrow_data().unwrap(),
                    sovereign_protocol_abi::encode_account(&original).unwrap()
                );
            });
            for case in ["error", "wrong_credit"] {
                with_inbound_accounts(program, |accounts, request| {
                    seed_inbound_settlement_pool(&accounts, &request);
                    let result = transfer_wallet_to_vault_for_settlement_with(
                        &request.engine_program,
                        accounts,
                        &request,
                        |_, infos| {
                            if case == "error" {
                                return Err(ProgramError::InsufficientFunds);
                            }
                            set_token_amount(&infos[0], 6)?;
                            set_token_amount(&infos[2], 112)
                        },
                    );
                    let expected = if case == "error" {
                        RuntimeError::Program(ProgramError::InsufficientFunds)
                    } else {
                        RuntimeError::TransferFeeBalanceMismatch
                    };
                    assert_eq!(result, Err(expected));
                });
            }
        }
    }

    #[test]
    fn inbound_transfer_debits_only_exact_fill_and_leaves_unused_input() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for vault_balance in [107, u64::MAX - 4] {
                with_inbound_accounts(program, |accounts, request| {
                    let source = accounts.transfer.source.clone();
                    let vault = accounts.transfer.destination.clone();
                    set_token_amount(&vault, vault_balance).unwrap();
                    let pool = accounts.pool.clone();
                    let mint = accounts.transfer.mint.clone();
                    let pool_before = pool.try_borrow_data().unwrap().to_vec();
                    let result = transfer_wallet_to_vault_with(
                        &request.engine_program,
                        accounts,
                        &request,
                        |instruction, infos| {
                            assert_eq!(instruction.program_id, program);
                            assert_eq!(instruction.data, [12, 4, 0, 0, 0, 0, 0, 0, 0, 9]);
                            assert_eq!(instruction.accounts.len(), 4);
                            assert_eq!(infos.len(), 5);
                            for (index, meta) in instruction.accounts.iter().enumerate() {
                                assert_eq!(meta.pubkey, *infos[index].key);
                                assert_eq!(meta.is_signer, index == 3);
                                assert_eq!(meta.is_writable, index == 0 || index == 2);
                            }
                            assert_eq!(*infos[3].key, request.source.authority);
                            assert!(infos[3].is_signer);
                            assert_eq!(*infos[4].key, program);
                            set_token_amount(&infos[0], 6)?;
                            set_token_amount(&infos[2], vault_balance + request.net)
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        result,
                        TokenTransferAmounts {
                            gross: 4,
                            net: 4,
                            withheld: 0
                        }
                    );
                    assert_eq!(request.gross_limit - result.gross, 5);
                    assert_eq!(
                        Account::unpack(&source.try_borrow_data().unwrap()[..Account::LEN])
                            .unwrap()
                            .amount,
                        6
                    );
                    assert_eq!(&**pool.try_borrow_data().unwrap(), pool_before);
                    let snapshot = load_token_vault_snapshot(
                        &pool,
                        &vault,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        &mint,
                    )
                    .unwrap();
                    assert_eq!(
                        snapshot.balances.spendable_tokens - (100 + result.net),
                        vault_balance - 100
                    );
                });
            }
        }
    }

    #[test]
    fn inbound_preflight_rejects_overflow_bad_quotes_and_unauthorized_accounts() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for case in [
                "overflow",
                "limit",
                "funds",
                "zero",
                "quote",
                "signer",
                "source_readonly",
                "vault_readonly",
                "alias",
                "caller",
                "mint",
                "coordinator",
                "program",
                "authority",
            ] {
                with_inbound_accounts(program, |accounts, mut request| {
                    let mut source = accounts.transfer.source.clone();
                    let mut vault = accounts.transfer.destination.clone();
                    let mut authority = accounts.transfer.authority.clone();
                    let mut token_program = accounts.transfer.token_program.clone();
                    let mut executing = request.engine_program;
                    match case {
                        "overflow" => set_token_amount(&vault, u64::MAX - 3).unwrap(),
                        "limit" => request.gross_limit = 3,
                        "funds" => set_token_amount(&source, 3).unwrap(),
                        "zero" => request.net = 0,
                        "quote" => request.quote.epoch = 1,
                        "signer" => authority.is_signer = false,
                        "source_readonly" => source.is_writable = false,
                        "vault_readonly" => vault.is_writable = false,
                        "alias" => source = vault.clone(),
                        "caller" => executing = request.coordinator_program,
                        "mint" => request.source.mint = Pubkey::default(),
                        "coordinator" => request.coordinator_program = Pubkey::default(),
                        "program" => token_program.executable = false,
                        "authority" => request.source.authority = Pubkey::default(),
                        _ => unreachable!(),
                    }
                    let before = vault.try_borrow_data().unwrap().to_vec();
                    let result = transfer_wallet_to_vault_with(
                        &executing,
                        WalletToVaultAccounts {
                            pool: accounts.pool,
                            transfer: WalletTransferAccounts {
                                source: &source,
                                destination: &vault,
                                authority: &authority,
                                token_program: &token_program,
                                ..accounts.transfer
                            },
                        },
                        &request,
                        |_, _| panic!("invalid inbound transfer must not invoke"),
                    );
                    assert!(result.is_err(), "{case}");
                    if case == "overflow" {
                        assert_eq!(result, Err(RuntimeError::TokenSurplusRequiresSweep));
                    }
                    if case == "limit" {
                        assert_eq!(result, Err(RuntimeError::InverseTransferFeeFailed));
                    }
                    assert_eq!(&**vault.try_borrow_data().unwrap(), before);
                });
            }
        }
    }

    #[test]
    fn inbound_transfer_rejects_noop_errors_and_inexact_post_state() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_inbound_accounts(program, |accounts, request| {
                assert_eq!(
                    transfer_wallet_to_vault_checked(&request.engine_program, accounts, &request),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
            });
            for case in [
                "error",
                "debit",
                "credit",
                "mint",
                "pool",
                "vault_authority",
            ] {
                with_inbound_accounts(program, |accounts, request| {
                    let pool = accounts.pool.clone();
                    let result = transfer_wallet_to_vault_with(
                        &request.engine_program,
                        accounts,
                        &request,
                        |_, infos| {
                            if case == "error" {
                                return Err(ProgramError::InsufficientFunds);
                            }
                            set_token_amount(&infos[0], if case == "debit" { 5 } else { 6 })?;
                            set_token_amount(&infos[2], if case == "credit" { 112 } else { 111 })?;
                            if case == "mint" {
                                infos[1].try_borrow_mut_data()?[36] ^= 1;
                            }
                            if case == "pool" {
                                pool.try_borrow_mut_data()?[0] ^= 1;
                            }
                            if case == "vault_authority" {
                                infos[2].try_borrow_mut_data()?[32] ^= 1;
                            }
                            Ok(())
                        },
                    );
                    let expected = match case {
                        "error" => RuntimeError::Program(ProgramError::InsufficientFunds),
                        "mint" => RuntimeError::MintPolicy,
                        "pool" | "vault_authority" => RuntimeError::AccountRelationship,
                        _ => RuntimeError::TransferFeeBalanceMismatch,
                    };
                    assert_eq!(result, Err(expected), "{case}");
                });
            }
        }
    }

    pub(crate) fn with_planned_sell(
        program: Pubkey,
        scenario: &str,
        test: impl FnOnce(WalletToVaultAccounts<'_, '_>, &AccountInfo<'_>, PlannedSellRequest),
    ) {
        use sovereign_protocol_abi::{
            accounts::{Bin, BinArray},
            encode_account,
            pda::EnginePda,
        };
        with_inbound_accounts(program, |accounts, request| {
            let mut pool = seed_inbound_settlement_pool(&accounts, &request);
            pool.bin_zero_capacity = 100;
            pool.active_bin = if scenario == "cursor" { 128 } else { 1 };
            pool.highest_allocated_page = pool.active_bin / 128;
            pool.open_bin_array_count = pool.highest_allocated_page + 1;
            pool.initial_spendable_inventory = 103;
            pool.outstanding_settled_tokens = 3;
            pool.cumulative_gross_buy_token_debits = 3;
            pool.principal_gor_reserve = if scenario == "floor" { 502 } else { 1_500 };
            if scenario == "floor" {
                pool.base_price = 300_000_000_000;
            }
            let page_index = pool.active_bin / 128;
            let canonical = EnginePda::BinArray {
                sovereign: &pool.sovereign,
                page_index,
            }
            .derive(&request.engine_program.to_bytes())
            .unwrap();
            let page_key = Pubkey::new_from_array(canonical.address);
            let mut page = BinArray {
                sovereign: pool.sovereign,
                engine_pool: accounts.pool.key.to_bytes(),
                rent_refund_recipient: [9; 32],
                page_index,
                initialized_bins: 128,
                account_version: 1,
                bump: canonical.bump,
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
            if scenario == "cursor" {
                page.bins[0].tokens_remaining -= 1;
                page.bins[0].gor_locked = 500;
            } else {
                page.bins[1].tokens_remaining -= 1;
                page.bins[1].gor_locked = 500;
                page.bins[0].tokens_remaining -= 2;
                page.bins[0].gor_locked = if scenario == "floor" { 2 } else { 1_000 };
            }
            accounts
                .pool
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&encode_account(&pool).unwrap());
            let mut data = encode_account(&page).unwrap();
            let mut lamports = 1;
            let page_account = AccountInfo::new(
                &page_key,
                false,
                true,
                &mut lamports,
                &mut data,
                &request.engine_program,
                false,
                0,
            );
            test(
                accounts,
                &page_account,
                PlannedSellRequest {
                    effective_fee_bps: 100,
                    engine_program: request.engine_program,
                    coordinator_program: request.coordinator_program,
                    sovereign: request.sovereign,
                    source: request.source,
                    gross_limit: 9,
                    minimum_gor_output: 1_485,
                    maximum_swap_fee_bps: 100,
                    quote: request.quote,
                },
            );
        });
    }

    pub(crate) fn with_planned_buy(
        program: Pubkey,
        test: impl FnOnce(VaultTransferAccounts<'_, '_>, &AccountInfo<'_>, PlannedBuyRequest),
    ) {
        with_planned_sell(program, "normal", |accounts, page, request| {
            test(
                VaultTransferAccounts {
                    pool: accounts.pool,
                    source: accounts.transfer.destination,
                    destination: accounts.transfer.source,
                    mint: accounts.transfer.mint,
                    token_program: accounts.transfer.token_program,
                },
                page,
                PlannedBuyRequest {
                    engine_program: request.engine_program,
                    coordinator_program: request.coordinator_program,
                    sovereign: request.sovereign,
                    destination: request.source,
                    gor_input: 1_000,
                    minimum_token_output: 39,
                    effective_fee_bps: 100,
                    maximum_swap_fee_bps: 100,
                    quote: request.quote,
                },
            );
        });
    }

    #[test]
    fn planned_buy_binds_candidate_to_verified_gross_debit_and_staged_tokens() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_planned_sell(program, "normal", |accounts, page, sell_request| {
                let request = PlannedBuyRequest {
                    engine_program: sell_request.engine_program,
                    coordinator_program: sell_request.coordinator_program,
                    sovereign: sell_request.sovereign,
                    destination: sell_request.source,
                    gor_input: 1_000,
                    minimum_token_output: 39,
                    effective_fee_bps: 100,
                    maximum_swap_fee_bps: 100,
                    quote: sell_request.quote,
                };
                let before_page = page.try_borrow_data().unwrap().to_vec();
                let before_pool = accounts.pool.try_borrow_data().unwrap().to_vec();
                let mut staged = crate::load_engine_pool(
                    accounts.pool,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                let result = transfer_planned_buy_preflight_with(
                    &request.engine_program,
                    VaultTransferAccounts {
                        pool: accounts.pool,
                        source: accounts.transfer.destination,
                        destination: accounts.transfer.source,
                        mint: accounts.transfer.mint,
                        token_program: accounts.transfer.token_program,
                    },
                    core::slice::from_ref(page),
                    &request,
                    |pool, plan| {
                        assert_eq!(pool, &staged);
                        assert_eq!(plan.gross_tokens, 39);
                        assert_eq!(plan.amounts.principal_gor_spent, 960);
                        assert_eq!(plan.amounts.engine_fee, 9);
                        assert_eq!(plan.amounts.refunded_gor_input, 31);
                        Ok(())
                    },
                    |instruction, infos, seeds| {
                        assert_eq!(
                            Pubkey::create_program_address(seeds[0], &request.engine_program)
                                .unwrap(),
                            *accounts.pool.key
                        );
                        assert_eq!(instruction.data, [12, 39, 0, 0, 0, 0, 0, 0, 0, 9]);
                        if program == TOKEN_2022_PROGRAM {
                            let mut inner_infos = infos.to_vec();
                            inner_infos[3].is_signer = true;
                            return spl_token_2022::processor::Processor::process(
                                &program,
                                &inner_infos,
                                &instruction.data,
                            );
                        }
                        set_token_amount(&infos[0], 68)?;
                        set_token_amount(&infos[2], 49)
                    },
                )
                .unwrap();
                assert_eq!(
                    result.tokens().amounts(),
                    TokenTransferAmounts {
                        gross: 39,
                        net: 39,
                        withheld: 0
                    }
                );
                assert_eq!(result.plan().next_active_bin, 1);
                let (plan, receipt) = result.into_parts();
                receipt.apply_to(&mut staged).unwrap();
                assert_eq!(staged.spendable_token_reserve, plan.spendable_token_reserve);
                assert_eq!(staged.spendable_token_reserve, 61);
                assert_eq!(staged.outstanding_settled_tokens, 42);
                assert_eq!(staged.cumulative_gross_buy_token_debits, 42);
                assert_eq!(staged.principal_gor_reserve, 1_500);
                assert_eq!(plan.principal_gor_reserve, 2_460);
                assert_eq!(&**page.try_borrow_data().unwrap(), before_page);
                assert_eq!(&**accounts.pool.try_borrow_data().unwrap(), before_pool);
            });
        }
    }

    #[test]
    fn planned_buy_preflight_rejects_invalid_input_before_cpi() {
        for case in [
            "caller",
            "zero_minimum",
            "slippage",
            "fee_cap",
            "invalid_fee",
            "creator_fee",
            "quote",
            "empty_pages",
            "zero_input",
            "fee_dust",
            "mint",
            "wallet_alias",
            "source_deficit",
            "destination_overflow",
            "program",
            "page_readonly",
            "preflight",
        ] {
            with_planned_buy(TOKEN_2022_PROGRAM, |accounts, page, mut request| {
                let mut executing = request.engine_program;
                let mut token_program = accounts.token_program.clone();
                let mut page = page.clone();
                match case {
                    "caller" => executing = request.coordinator_program,
                    "zero_minimum" => request.minimum_token_output = 0,
                    "slippage" => request.minimum_token_output = 40,
                    "fee_cap" => request.maximum_swap_fee_bps = 90,
                    "invalid_fee" => request.effective_fee_bps = 15,
                    "creator_fee" => {
                        request.effective_fee_bps = 110;
                        request.maximum_swap_fee_bps = 110;
                    }
                    "quote" => request.quote.epoch = 1,
                    "zero_input" => request.gor_input = 0,
                    "fee_dust" => request.gor_input = 20,
                    "mint" => request.destination.mint = Pubkey::new_from_array([99; 32]),
                    "wallet_alias" => request.destination.authority = *page.key,
                    "source_deficit" => set_token_amount(accounts.source, 99).unwrap(),
                    "destination_overflow" => {
                        set_token_amount(accounts.destination, u64::MAX).unwrap()
                    }
                    "program" => token_program.executable = false,
                    "page_readonly" => page.is_writable = false,
                    _ => {}
                }
                let pool_before = accounts.pool.try_borrow_data().unwrap().to_vec();
                let source_before = accounts.source.try_borrow_data().unwrap().to_vec();
                let destination_before = accounts.destination.try_borrow_data().unwrap().to_vec();
                let pool_account = accounts.pool.clone();
                let source = accounts.source.clone();
                let destination = accounts.destination.clone();
                let result = transfer_planned_buy_preflight_with(
                    &executing,
                    VaultTransferAccounts {
                        token_program: &token_program,
                        ..accounts
                    },
                    if case == "empty_pages" {
                        &[]
                    } else {
                        core::slice::from_ref(&page)
                    },
                    &request,
                    |_, _| {
                        if case == "preflight" {
                            return Err(RuntimeError::Program(ProgramError::InsufficientFunds));
                        }
                        Ok(())
                    },
                    |_, _, _| panic!("invalid planned buy must not invoke: {case}"),
                );
                assert!(result.is_err(), "{case}");
                let expected = match case {
                    "slippage" => Some(RuntimeError::BuySlippageExceeded),
                    "fee_cap" => Some(RuntimeError::SwapFeeExceeded),
                    "quote" => Some(RuntimeError::TransferFeeQuoteStale),
                    "destination_overflow" => Some(RuntimeError::TokenCreditOverflow),
                    "preflight" => Some(RuntimeError::Program(ProgramError::InsufficientFunds)),
                    _ => None,
                };
                if let Some(error) = expected {
                    assert_eq!(result, Err(error), "{case}");
                }
                assert_eq!(&**pool_account.try_borrow_data().unwrap(), pool_before);
                assert_eq!(&**source.try_borrow_data().unwrap(), source_before);
                assert_eq!(
                    &**destination.try_borrow_data().unwrap(),
                    destination_before
                );
            });
        }
    }

    #[test]
    fn planned_buy_rejects_noop_cpi_errors_and_inexact_post_state() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_planned_buy(program, |accounts, page, request| {
                assert_eq!(
                    transfer_planned_buy(
                        &request.engine_program,
                        accounts,
                        core::slice::from_ref(page),
                        &request
                    ),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
            });
            for case in ["error", "noop", "credit", "debit", "mint", "pool", "page"] {
                with_planned_buy(program, |accounts, page, request| {
                    let result = transfer_planned_buy_preflight_with(
                        &request.engine_program,
                        accounts,
                        core::slice::from_ref(page),
                        &request,
                        |_, _| Ok(()),
                        |_, infos, _| {
                            if case == "error" {
                                return Err(ProgramError::Custom(6_704));
                            }
                            if case == "noop" {
                                return Ok(());
                            }
                            set_token_amount(&infos[0], if case == "debit" { 69 } else { 68 })?;
                            set_token_amount(&infos[2], if case == "credit" { 48 } else { 49 })?;
                            match case {
                                "mint" => infos[1].try_borrow_mut_data()?[36] ^= 1,
                                "pool" => infos[3].try_borrow_mut_data()?[0] ^= 1,
                                "page" => page.try_borrow_mut_data()?[0] ^= 1,
                                _ => {}
                            }
                            Ok(())
                        },
                    );
                    let expected = match case {
                        "error" => RuntimeError::Program(ProgramError::Custom(6_704)),
                        "mint" => RuntimeError::MintPolicy,
                        "pool" => RuntimeError::AccountRelationship,
                        "page" => RuntimeError::BinAccountingMismatch,
                        _ => RuntimeError::TransferFeeBalanceMismatch,
                    };
                    assert_eq!(result, Err(expected), "{case}");
                });
            }
        }
    }

    #[test]
    fn planned_sell_binds_candidate_to_exact_debit_and_staged_tokens() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_planned_sell(program, "normal", |accounts, page, request| {
                let pool_account = accounts.pool.clone();
                let before_page = page.try_borrow_data().unwrap().to_vec();
                let mut staged_pool = crate::load_engine_pool(
                    &pool_account,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                )
                .unwrap();
                let result = transfer_planned_sell_with(
                    &request.engine_program,
                    accounts,
                    core::slice::from_ref(page),
                    &request,
                    |instruction, infos| {
                        assert_eq!(instruction.data, [12, 3, 0, 0, 0, 0, 0, 0, 0, 9]);
                        set_token_amount(&infos[0], 7)?;
                        set_token_amount(&infos[2], 110)
                    },
                )
                .unwrap();
                assert_eq!(result.plan().net_tokens, 3);
                assert_eq!(result.plan().gross_gor_payout, 1_500);
                assert_eq!(result.plan().amounts.net_gor_output, 1_485);
                assert_eq!(result.plan().next_active_bin, Some(0));
                assert_eq!(result.tokens().amounts().net, result.plan().net_tokens);
                assert_eq!(result.tokens().gross_untransferred(), 6);
                assert_eq!(&**page.try_borrow_data().unwrap(), before_page);
                assert_eq!(
                    &**pool_account.try_borrow_data().unwrap(),
                    sovereign_protocol_abi::encode_account(&staged_pool).unwrap()
                );
                let (_, tokens) = result.into_parts();
                tokens.apply_to(&mut staged_pool).unwrap();
                assert_eq!(staged_pool.spendable_token_reserve, 103);
                assert_eq!(staged_pool.outstanding_settled_tokens, 0);
            });
        }
    }

    #[test]
    fn planned_sell_rejects_limits_floor_and_unknown_cursor_before_cpi() {
        for case in [
            "fee", "slippage", "quote", "zero", "floor", "cursor", "page",
        ] {
            with_planned_sell(TOKEN_2022_PROGRAM, case, |accounts, page, mut request| {
                let expected = match case {
                    "fee" => {
                        request.maximum_swap_fee_bps = 90;
                        RuntimeError::SwapFeeExceeded
                    }
                    "slippage" => {
                        request.minimum_gor_output = 1_486;
                        RuntimeError::SellSlippageExceeded
                    }
                    "quote" => {
                        request.quote.epoch = 1;
                        RuntimeError::TransferFeeQuoteStale
                    }
                    "zero" => {
                        request.gross_limit = 0;
                        RuntimeError::Math(sovereign_engine_math::MathError::SellNoFill)
                    }
                    "floor" => {
                        RuntimeError::Math(sovereign_engine_math::MathError::PriceBelowFloor)
                    }
                    "cursor" => {
                        request.minimum_gor_output = 1;
                        RuntimeError::SellCursorUnresolved
                    }
                    "page" => RuntimeError::Abi(AbiError::DiscriminatorMismatch),
                    _ => unreachable!(),
                };
                if case == "page" {
                    page.try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                let before_source = accounts.transfer.source.try_borrow_data().unwrap().to_vec();
                let source = accounts.transfer.source.clone();
                let result = transfer_planned_sell_with(
                    &request.engine_program,
                    accounts,
                    core::slice::from_ref(page),
                    &request,
                    |_, _| panic!("invalid candidate must not transfer"),
                );
                assert_eq!(result, Err(expected), "{case}");
                assert_eq!(&**source.try_borrow_data().unwrap(), before_source);
            });
        }
    }

    #[test]
    fn planned_sell_requires_verified_transfer_and_unchanged_pages() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_planned_sell(program, "normal", |accounts, page, request| {
                assert_eq!(
                    transfer_planned_sell(
                        &request.engine_program,
                        accounts,
                        core::slice::from_ref(page),
                        &request
                    ),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
            });
            for case in ["error", "credit", "page"] {
                with_planned_sell(program, "normal", |accounts, page, request| {
                    let result = transfer_planned_sell_with(
                        &request.engine_program,
                        accounts,
                        core::slice::from_ref(page),
                        &request,
                        |_, infos| {
                            if case == "error" {
                                return Err(ProgramError::InsufficientFunds);
                            }
                            set_token_amount(&infos[0], 7)?;
                            set_token_amount(&infos[2], if case == "credit" { 111 } else { 110 })?;
                            if case == "page" {
                                page.try_borrow_mut_data()?[72] ^= 1;
                            }
                            Ok(())
                        },
                    );
                    let expected = match case {
                        "error" => RuntimeError::Program(ProgramError::InsufficientFunds),
                        "credit" => RuntimeError::TransferFeeBalanceMismatch,
                        _ => RuntimeError::BinAccountingMismatch,
                    };
                    assert_eq!(result, Err(expected), "{case}");
                });
            }
        }
    }

    fn move_vault_tokens(infos: &[AccountInfo<'_>], credit: u64) -> Result<(), ProgramError> {
        for (index, amount) in [(0, 82), (2, credit)] {
            let mut data = infos[index].try_borrow_mut_data()?;
            let mut account = Account::unpack(&data[..Account::LEN])?;
            account.amount = amount;
            Account::pack(account, &mut data[..Account::LEN])?;
        }
        Ok(())
    }

    #[test]
    fn vault_transfer_signs_only_canonical_pool_and_preserves_surplus() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_vault_accounts(program, |accounts, request| {
                let pool = accounts.pool.clone();
                let source = accounts.source.clone();
                let mint = accounts.mint.clone();
                let before = pool.try_borrow_data().unwrap().to_vec();
                let result = transfer_vault_with(
                    &request.engine_program,
                    accounts,
                    &request,
                    |instruction, infos, signers| {
                        assert_eq!(signers.len(), 1);
                        assert_eq!(signers[0].len(), 3);
                        assert_eq!(signers[0][0], b"engine_pool");
                        assert_eq!(signers[0][1], request.sovereign.as_ref());
                        assert_eq!(signers[0][2].len(), 1);
                        assert_eq!(
                            Pubkey::create_program_address(signers[0], &request.engine_program)
                                .unwrap(),
                            *pool.key
                        );
                        assert!(!infos[3].is_signer);
                        assert_eq!(instruction.program_id, program);
                        assert_eq!(instruction.data, [12, 25, 0, 0, 0, 0, 0, 0, 0, 9]);
                        assert_eq!(instruction.accounts.len(), 4);
                        assert_eq!(infos.len(), 5);
                        for (index, meta) in instruction.accounts.iter().enumerate() {
                            assert_eq!(meta.pubkey, *infos[index].key);
                            assert_eq!(meta.is_signer, index == 3);
                            assert_eq!(meta.is_writable, index == 0 || index == 2);
                        }
                        assert_eq!(*infos[4].key, program);
                        move_vault_tokens(infos, 35)
                    },
                );
                assert_eq!(
                    result,
                    Ok(TokenTransferAmounts {
                        gross: 25,
                        withheld: 0,
                        net: 25
                    })
                );
                assert_eq!(&**pool.try_borrow_data().unwrap(), before);
                assert_eq!(
                    load_token_vault(
                        &pool,
                        &source,
                        &request.engine_program,
                        &request.coordinator_program,
                        &request.sovereign,
                        &mint
                    ),
                    Err(RuntimeError::TokenVaultInsolvent)
                );
                let snapshot = load_token_vault_snapshot(
                    &pool,
                    &source,
                    &request.engine_program,
                    &request.coordinator_program,
                    &request.sovereign,
                    &mint,
                )
                .unwrap();
                assert_eq!(
                    snapshot.balances.spendable_tokens - (100 - request.gross),
                    7
                );
            });
        }
    }

    #[test]
    fn vault_transfer_preflight_rejects_unauthenticated_spending_before_cpi() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for case in [
            "caller",
            "bump",
            "coordinator",
            "sovereign",
            "source_key",
            "source_owner",
            "source_readonly",
            "destination_readonly",
            "program",
            "surplus",
            "minimum",
            "quote",
            "alias",
            "wallet_alias",
            "destination_owner",
        ] {
            with_vault_accounts(TOKEN_2022_PROGRAM, |accounts, mut request| {
                let mut source = accounts.source.clone();
                let mut destination = accounts.destination.clone();
                let mut program = accounts.token_program.clone();
                let wrong = WRONG;
                let mut executing = request.engine_program;
                match case {
                    "caller" => executing = request.coordinator_program,
                    "bump" => {
                        let mut pool = crate::load_engine_pool(
                            accounts.pool,
                            &request.engine_program,
                            &request.coordinator_program,
                            &request.sovereign,
                        )
                        .unwrap();
                        pool.bump ^= 1;
                        accounts
                            .pool
                            .try_borrow_mut_data()
                            .unwrap()
                            .copy_from_slice(
                                &sovereign_protocol_abi::encode_account(&pool).unwrap(),
                            );
                    }
                    "coordinator" => request.coordinator_program = wrong,
                    "sovereign" => request.sovereign = wrong,
                    "source_key" => source.key = &WRONG,
                    "source_owner" => source.owner = &WRONG,
                    "source_readonly" => source.is_writable = false,
                    "destination_readonly" => destination.is_writable = false,
                    "program" => program.executable = false,
                    "surplus" => request.gross = 101,
                    "minimum" => request.minimum_net = 26,
                    "quote" => request.quote.epoch = 1,
                    "alias" => destination = source.clone(),
                    "wallet_alias" => request.destination.authority = *accounts.pool.key,
                    "destination_owner" => request.destination.authority = wrong,
                    _ => unreachable!(),
                }
                let result = transfer_vault_with(
                    &executing,
                    VaultTransferAccounts {
                        source: &source,
                        destination: &destination,
                        token_program: &program,
                        ..accounts
                    },
                    &request,
                    |_, _, _| panic!("invalid preflight must not invoke"),
                );
                assert!(result.is_err(), "{case}");
                if case == "surplus" {
                    assert_eq!(result, Err(RuntimeError::InsufficientTokenBalance));
                }
            });
        }
    }

    #[test]
    fn vault_transfer_rejects_noop_errors_and_changed_post_state() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_vault_accounts(program, |accounts, request| {
                assert_eq!(
                    transfer_vault_tokens_checked(&request.engine_program, accounts, &request),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
            });
            for case in ["error", "noop", "credit", "mint", "pool"] {
                with_vault_accounts(program, |accounts, request| {
                    let result = transfer_vault_with(
                        &request.engine_program,
                        accounts,
                        &request,
                        |_, infos, _| {
                            if case == "error" {
                                return Err(ProgramError::InsufficientFunds);
                            }
                            if case == "noop" {
                                return Ok(());
                            }
                            move_vault_tokens(infos, if case == "credit" { 34 } else { 35 })?;
                            if case == "mint" {
                                infos[1].try_borrow_mut_data()?[36] ^= 1;
                            }
                            if case == "pool" {
                                infos[3].try_borrow_mut_data()?[0] ^= 1;
                            }
                            Ok(())
                        },
                    );
                    let expected = match case {
                        "error" => RuntimeError::Program(ProgramError::InsufficientFunds),
                        "mint" => RuntimeError::MintPolicy,
                        "pool" => RuntimeError::AccountRelationship,
                        _ => RuntimeError::TransferFeeBalanceMismatch,
                    };
                    assert_eq!(result, Err(expected), "{case}");
                });
            }
        }
    }

    fn request() -> WalletTransferRequest {
        let mint = Pubkey::new_from_array([2; 32]);
        let authority = Pubkey::new_from_array([4; 32]);
        WalletTransferRequest {
            source: ExpectedWalletTokenAccount {
                address: Pubkey::new_from_array([1; 32]),
                mint,
                authority,
                token_program: LEGACY_TOKEN_PROGRAM,
                kind: WalletTokenAccountKind::Trader,
            },
            destination: ExpectedWalletTokenAccount {
                address: Pubkey::new_from_array([3; 32]),
                mint,
                authority,
                token_program: LEGACY_TOKEN_PROGRAM,
                kind: WalletTokenAccountKind::Trader,
            },
            gross: 25,
            minimum_net: 25,
            quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
        }
    }

    fn with_accounts(
        program: Pubkey,
        test: impl FnOnce(WalletTransferAccounts<'_, '_>, WalletTransferRequest),
    ) {
        let mut request = request();
        request.source.token_program = program;
        request.destination.token_program = program;
        let keys = [
            request.source.address,
            request.source.mint,
            request.destination.address,
            request.source.authority,
            request.source.token_program,
        ];
        let base = Account {
            mint: keys[1],
            owner: keys[3],
            amount: 100,
            delegate: COption::None,
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 0,
            close_authority: COption::None,
        };
        let mut source_data = alloc::vec![0; Account::LEN];
        let mut destination_data = source_data.clone();
        Account::pack(base, &mut source_data).unwrap();
        Account::pack(Account { amount: 10, ..base }, &mut destination_data).unwrap();
        let buffers = &mut [
            source_data,
            mint_bytes(base_mint(), None),
            destination_data,
            alloc::vec![],
            alloc::vec![],
        ];
        let balances = &mut [1; 5];
        let infos: alloc::vec::Vec<_> = keys
            .iter()
            .zip(buffers.iter_mut())
            .zip(balances.iter_mut())
            .enumerate()
            .map(|(index, ((key, data), balance))| {
                AccountInfo::new(
                    key,
                    index == 3,
                    index == 0 || index == 2,
                    balance,
                    data,
                    &program,
                    index == 4,
                    0,
                )
            })
            .collect();
        test(
            WalletTransferAccounts {
                source: &infos[0],
                mint: &infos[1],
                destination: &infos[2],
                authority: &infos[3],
                token_program: &infos[4],
            },
            request,
        );
    }

    fn move_tokens(infos: &[AccountInfo<'_>]) {
        for (index, amount) in [(0, 75), (2, 35)] {
            let mut data = infos[index].try_borrow_mut_data().unwrap();
            let mut base = Account::unpack(&data).unwrap();
            base.amount = amount;
            Account::pack(base, &mut data).unwrap();
        }
    }

    #[test]
    fn wallet_transfer_invokes_then_reloads_and_rejects_host_noop() {
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            with_accounts(program, |accounts, request| {
                let result = transfer_wallet_with(accounts, &request, |instruction, infos| {
                    assert_eq!(instruction.program_id, program);
                    assert_eq!(instruction.data, [12, 25, 0, 0, 0, 0, 0, 0, 0, 9]);
                    assert_eq!(instruction.accounts.len(), 4);
                    assert_eq!(infos.len(), 5);
                    assert!(instruction.accounts[3].is_signer);
                    for (index, (key, writable, signer)) in [
                        (request.source.address, true, false),
                        (request.source.mint, false, false),
                        (request.destination.address, true, false),
                        (request.source.authority, false, true),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        assert_eq!(instruction.accounts[index].pubkey, key);
                        assert_eq!(instruction.accounts[index].is_writable, writable);
                        assert_eq!(instruction.accounts[index].is_signer, signer);
                        assert_eq!(*infos[index].key, key);
                    }
                    assert_eq!(*infos[4].key, program);
                    move_tokens(infos);
                    Ok(())
                });
                assert_eq!(
                    result,
                    Ok(TokenTransferAmounts {
                        gross: 25,
                        withheld: 0,
                        net: 25
                    })
                );
            });
            with_accounts(program, |accounts, request| {
                assert_eq!(
                    transfer_wallet_tokens_checked(accounts, &request),
                    Err(RuntimeError::TransferFeeBalanceMismatch)
                );
            });
        }
    }

    #[test]
    fn wallet_transfer_preflight_fails_before_invocation() {
        for case in 0..11 {
            with_accounts(LEGACY_TOKEN_PROGRAM, |accounts, mut request| {
                let mut authority = accounts.authority.clone();
                let mut source = accounts.source.clone();
                let mut program = accounts.token_program.clone();
                let error = match case {
                    0 => {
                        authority.is_signer = false;
                        RuntimeError::Program(ProgramError::MissingRequiredSignature)
                    }
                    1 => {
                        source.is_writable = false;
                        RuntimeError::TokenAccountPolicy
                    }
                    2 => {
                        program.executable = false;
                        RuntimeError::WrongProgram
                    }
                    3 => {
                        request.minimum_net = 26;
                        RuntimeError::Program(ProgramError::InvalidArgument)
                    }
                    4 => {
                        request.gross = 0;
                        RuntimeError::Program(ProgramError::InvalidArgument)
                    }
                    5 => {
                        request.minimum_net = 0;
                        RuntimeError::Program(ProgramError::InvalidArgument)
                    }
                    6 => {
                        request.quote.epoch = 1;
                        RuntimeError::TransferFeeQuoteStale
                    }
                    7 => {
                        request.gross = 101;
                        RuntimeError::InsufficientTokenBalance
                    }
                    8 => {
                        request.destination.authority = request.source.address;
                        RuntimeError::AccountRelationship
                    }
                    9 => {
                        request.destination.mint = Pubkey::default();
                        RuntimeError::AccountRelationship
                    }
                    _ => {
                        authority.key = accounts.destination.key;
                        RuntimeError::Abi(AbiError::AddressMismatch)
                    }
                };
                assert_eq!(
                    transfer_wallet_with(
                        WalletTransferAccounts {
                            source: &source,
                            authority: &authority,
                            token_program: &program,
                            ..accounts
                        },
                        &request,
                        |_, _| panic!("preflight must not invoke")
                    ),
                    Err(error)
                );
            });
        }
        with_accounts(LEGACY_TOKEN_PROGRAM, |accounts, request| {
            assert_eq!(
                transfer_wallet_with(
                    WalletTransferAccounts {
                        destination: accounts.source,
                        ..accounts
                    },
                    &request,
                    |_, _| panic!("alias must not invoke")
                ),
                Err(RuntimeError::AccountRelationship)
            );
        });
    }

    #[test]
    fn wallet_transfer_propagates_cpi_errors_and_rejects_corrupt_post_state() {
        for case in 0..4 {
            with_accounts(LEGACY_TOKEN_PROGRAM, |accounts, request| {
                let result = transfer_wallet_with(accounts, &request, |_, infos| {
                    if case == 0 {
                        return Err(ProgramError::InsufficientFunds);
                    }
                    move_tokens(infos);
                    if case == 1 {
                        let mut data = infos[2].try_borrow_mut_data()?;
                        let mut account = Account::unpack(&data)?;
                        account.amount += 1;
                        Account::pack(account, &mut data)?;
                    } else if case == 2 {
                        infos[1].try_borrow_mut_data()?[36] ^= 1;
                    } else {
                        let mut data = infos[2].try_borrow_mut_data()?;
                        let mut account = Account::unpack(&data)?;
                        account.owner = Pubkey::default();
                        Account::pack(account, &mut data)?;
                    }
                    Ok(())
                });
                let expected = match case {
                    0 => RuntimeError::Program(ProgramError::InsufficientFunds),
                    1 => RuntimeError::TransferFeeBalanceMismatch,
                    2 => RuntimeError::MintPolicy,
                    _ => RuntimeError::AccountRelationship,
                };
                assert_eq!(result, Err(expected));
            });
        }
    }

    #[test]
    fn fee_checked_instruction_encodes_exact_withheld_amount() {
        let mut request = request();
        request.source.token_program = TOKEN_2022_PROGRAM;
        request.destination.token_program = TOKEN_2022_PROGRAM;
        let instruction = build_transfer(&request, 9, true, 2).unwrap();
        let expected = alloc::vec![26, 1, 25, 0, 0, 0, 0, 0, 0, 0, 9, 2, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(instruction.data, expected);
        assert_eq!(instruction.accounts.len(), 4);
        assert_eq!(instruction.program_id, TOKEN_2022_PROGRAM);
        assert!(instruction.accounts[3].is_signer);
        request.source.token_program = LEGACY_TOKEN_PROGRAM;
        assert!(build_transfer(&request, 9, true, 2).is_err());
    }
}
