use alloc::vec::Vec;
use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
use sovereign_engine_math::{
    bin_capacity, plan_buy, plan_sell, BuyBin, BuyPlan, SellBin, SellPlan, CORE_BINS,
    EXTENSION_BINS, TOTAL_BINS,
};
use sovereign_protocol_abi::{
    account_metas::{validate_bin_page_addresses, MetaError, RemainingAccounts},
    accounts::{Bin, EnginePool, EnginePoolV2, EngineState},
    decode_bin_array_view,
    pda::EnginePda,
    AccountView,
};

use crate::{load_engine_pool, RuntimeError};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ValidatedBuyPages {
    pool: EnginePool,
    bin_count: usize,
}

impl ValidatedBuyPages {
    pub(crate) fn pool(&self) -> &EnginePool {
        &self.pool
    }

    pub(crate) fn plan_with_fee(
        &self,
        pages: &[AccountInfo<'_>],
        gor_input: u64,
        effective_fee_bps: u16,
    ) -> Result<BuyPlan, RuntimeError> {
        if !(10..=sovereign_engine_math::MAX_SWAP_FEE_BPS).contains(&effective_fee_bps)
            || !effective_fee_bps.is_multiple_of(10)
            || effective_fee_bps > self.pool.creator_swap_fee_bps
        {
            return Err(RuntimeError::Math(
                sovereign_engine_math::MathError::InvalidFee,
            ));
        }
        with_buy_bin_reader(
            pages,
            self.pool.active_bin,
            self.bin_count,
            |count, bin_at| {
                sovereign_engine_math::plan_buy_by_index(
                    count,
                    bin_at,
                    gor_input,
                    self.pool.spendable_token_reserve,
                    self.pool.virtual_gor_offset,
                    self.pool.principal_gor_reserve,
                    effective_fee_bps,
                )
            },
        )?
        .map_err(RuntimeError::Math)
    }
}

fn with_buy_bin_reader<T>(
    pages: &[AccountInfo<'_>],
    active_bin: u32,
    bin_count: usize,
    plan: impl FnOnce(usize, &dyn Fn(usize) -> Result<BuyBin, sovereign_engine_math::MathError>) -> T,
) -> Result<T, RuntimeError> {
    with_bin_reader(
        pages,
        active_bin,
        bin_count,
        true,
        |index, bin| BuyBin {
            index,
            original_capacity: bin.original_capacity,
            tokens_remaining: bin.tokens_remaining,
            gor_locked: bin.gor_locked,
        },
        plan,
    )
}

fn with_bin_reader<T, B>(
    pages: &[AccountInfo<'_>],
    active_bin: u32,
    bin_count: usize,
    buying: bool,
    make_bin: impl Fn(u16, Bin) -> B,
    plan: impl FnOnce(usize, &dyn Fn(usize) -> Result<B, sovereign_engine_math::MathError>) -> T,
) -> Result<T, RuntimeError> {
    let mut borrowed = Vec::with_capacity(pages.len());
    for account in pages {
        borrowed.push(account.try_borrow_data().map_err(RuntimeError::Program)?);
    }
    let mut views = Vec::with_capacity(pages.len());
    for (account, data) in pages.iter().zip(&borrowed) {
        let address: &[u8; 32] = account
            .key
            .as_ref()
            .try_into()
            .map_err(|_| RuntimeError::AccountRelationship)?;
        let owner: &[u8; 32] = account
            .owner
            .as_ref()
            .try_into()
            .map_err(|_| RuntimeError::AccountRelationship)?;
        views.push(
            decode_bin_array_view(
                AccountView {
                    address,
                    owner,
                    data,
                },
                address,
                owner,
            )
            .map_err(RuntimeError::Abi)?,
        );
    }
    let offset = active_bin as usize % 128;
    Ok(plan(bin_count, &|position| {
        let relative = if buying { offset } else { 127 - offset } + position;
        let within_page = if buying {
            relative % 128
        } else {
            127 - relative % 128
        };
        let bin = views
            .get(relative / 128)
            .and_then(|page| page.bin(within_page))
            .ok_or(sovereign_engine_math::MathError::InvalidBinIndex)?;
        let index = if buying {
            active_bin as usize + position
        } else {
            (active_bin as usize)
                .checked_sub(position)
                .ok_or(sovereign_engine_math::MathError::InvalidBinIndex)?
        };
        Ok(make_bin(index as u16, bin))
    }))
}

pub(crate) fn validate_buy_pages(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<ValidatedBuyPages, RuntimeError> {
    let pool = load_engine_pool(pool_account, engine_program, coordinator_program, sovereign)?;
    let validated = load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        RemainingAccounts::BuyBinPages,
        &BinPoolState::from(&pool),
        |_, _| (),
    )?;
    Ok(ValidatedBuyPages {
        pool,
        bin_count: validated.len(),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct LoadedBuyBins {
    pool: EnginePool,
    bins: Vec<BuyBin>,
}

impl LoadedBuyBins {
    pub fn pool(&self) -> &EnginePool {
        &self.pool
    }

    pub fn bins(&self) -> &[BuyBin] {
        &self.bins
    }

    pub fn plan(&self, gor_input: u64) -> Result<BuyPlan, RuntimeError> {
        self.plan_with_fee(gor_input, self.pool.creator_swap_fee_bps)
    }

    pub fn plan_with_fee(
        &self,
        gor_input: u64,
        effective_fee_bps: u16,
    ) -> Result<BuyPlan, RuntimeError> {
        if !(10..=sovereign_engine_math::MAX_SWAP_FEE_BPS).contains(&effective_fee_bps)
            || !effective_fee_bps.is_multiple_of(10)
            || effective_fee_bps > self.pool.creator_swap_fee_bps
        {
            return Err(RuntimeError::Math(
                sovereign_engine_math::MathError::InvalidFee,
            ));
        }
        plan_buy(
            &self.bins,
            gor_input,
            self.pool.spendable_token_reserve,
            self.pool.virtual_gor_offset,
            self.pool.principal_gor_reserve,
            effective_fee_bps,
        )
        .map_err(RuntimeError::Math)
    }
}

pub fn load_buy_bins(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<LoadedBuyBins, RuntimeError> {
    let (pool, bins) = load_swap_bins(
        pool_account,
        pages,
        engine_program,
        coordinator_program,
        sovereign,
        RemainingAccounts::BuyBinPages,
        |index, bin| BuyBin {
            index,
            original_capacity: bin.original_capacity,
            tokens_remaining: bin.tokens_remaining,
            gor_locked: bin.gor_locked,
        },
    )?;
    Ok(LoadedBuyBins { pool, bins })
}

#[derive(Debug, PartialEq, Eq)]
pub struct LoadedSellBins {
    pool: EnginePool,
    bins: Vec<SellBin>,
}

impl LoadedSellBins {
    pub fn pool(&self) -> &EnginePool {
        &self.pool
    }

    pub fn bins(&self) -> &[SellBin] {
        &self.bins
    }

    pub fn plan(&self, max_net_input: u64) -> Result<SellPlan, RuntimeError> {
        self.plan_with_fee(max_net_input, self.pool.creator_swap_fee_bps)
    }

    pub fn plan_with_fee(
        &self,
        max_net_input: u64,
        effective_fee_bps: u16,
    ) -> Result<SellPlan, RuntimeError> {
        if !(10..=sovereign_engine_math::MAX_SWAP_FEE_BPS).contains(&effective_fee_bps)
            || !effective_fee_bps.is_multiple_of(10)
            || effective_fee_bps > self.pool.creator_swap_fee_bps
        {
            return Err(RuntimeError::Math(
                sovereign_engine_math::MathError::InvalidFee,
            ));
        }
        plan_sell(
            &self.bins,
            max_net_input,
            self.pool.principal_gor_reserve,
            self.pool.base_price,
            self.pool.token_decimals,
            effective_fee_bps,
        )
        .map_err(RuntimeError::Math)
    }
}

pub fn load_sell_bins(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<LoadedSellBins, RuntimeError> {
    let (pool, bins) = load_swap_bins(
        pool_account,
        pages,
        engine_program,
        coordinator_program,
        sovereign,
        RemainingAccounts::SellBinPages,
        |index, bin| SellBin {
            index,
            original_capacity: bin.original_capacity,
            tokens_remaining: bin.tokens_remaining,
            gor_locked: bin.gor_locked,
        },
    )?;
    Ok(LoadedSellBins { pool, bins })
}

struct BinPoolState {
    sovereign: [u8; 32],
    pool_state: EngineState,
    core_bins: u32,
    extension_bins: u32,
    total_bins: u32,
    bin_zero_capacity: u64,
    active_bin: u32,
    highest_allocated_page: u32,
    initial_spendable_inventory: u64,
    spendable_token_reserve: u64,
    outstanding_settled_tokens: u64,
    principal_gor_reserve: u64,
}

macro_rules! impl_bin_pool_state {
    ($($account:ty),+ $(,)?) => { $(
        impl From<&$account> for BinPoolState {
            fn from(pool: &$account) -> Self {
                Self {
                    sovereign: pool.sovereign,
                    pool_state: pool.pool_state,
                    core_bins: pool.core_bins,
                    extension_bins: pool.extension_bins,
                    total_bins: pool.total_bins,
                    bin_zero_capacity: pool.bin_zero_capacity,
                    active_bin: pool.active_bin,
                    highest_allocated_page: pool.highest_allocated_page,
                    initial_spendable_inventory: pool.initial_spendable_inventory,
                    spendable_token_reserve: pool.spendable_token_reserve,
                    outstanding_settled_tokens: pool.outstanding_settled_tokens,
                    principal_gor_reserve: pool.principal_gor_reserve,
                }
            }
        }
    )+ };
}

impl_bin_pool_state!(EnginePool, EnginePoolV2);

pub(crate) struct ValidatedFeePolicyBuyPages {
    pub(crate) active_bin: u32,
    bin_count: usize,
}

impl ValidatedFeePolicyBuyPages {
    pub(crate) fn plan(
        &self,
        pages: &[AccountInfo<'_>],
        policy: &sovereign_engine_math::fee_policy::InventoryFeePolicy,
        request: &sovereign_engine_math::fee_policy::TieredBuyRequest,
    ) -> Result<
        sovereign_engine_math::fee_policy::TieredBuyPlan,
        crate::fee_policy::FeePolicyPricingError,
    > {
        with_buy_bin_reader(pages, self.active_bin, self.bin_count, |count, bin_at| {
            policy.plan_buy_by_index(count, bin_at, request)
        })?
        .map_err(crate::fee_policy::FeePolicyPricingError::Policy)
    }
}

pub(crate) fn validate_buy_pages_v2(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<ValidatedFeePolicyBuyPages, RuntimeError> {
    let pool = crate::fee_policy::load_engine_pool_v2(
        pool_account,
        engine_program,
        coordinator_program,
        sovereign,
    )?;
    let validated = load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        RemainingAccounts::BuyBinPages,
        &BinPoolState::from(&pool),
        |_, _| (),
    )?;
    Ok(ValidatedFeePolicyBuyPages {
        active_bin: pool.active_bin,
        bin_count: validated.len(),
    })
}

#[cfg(test)]
pub(crate) fn load_buy_bins_v2(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<Vec<BuyBin>, RuntimeError> {
    let pool = crate::fee_policy::load_engine_pool_v2(
        pool_account,
        engine_program,
        coordinator_program,
        sovereign,
    )?;
    load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        RemainingAccounts::BuyBinPages,
        &BinPoolState::from(&pool),
        |index, bin| BuyBin {
            index,
            original_capacity: bin.original_capacity,
            tokens_remaining: bin.tokens_remaining,
            gor_locked: bin.gor_locked,
        },
    )
}

pub(crate) struct ValidatedFeePolicySellPages {
    pub(crate) active_bin: u32,
    bin_count: usize,
}

impl ValidatedFeePolicySellPages {
    pub(crate) fn plan(
        &self,
        pages: &[AccountInfo<'_>],
        max_net_input: u64,
        payable_principal: u64,
        base_price: u64,
        token_decimals: u8,
        fee_bps: u16,
    ) -> Result<SellPlan, crate::fee_policy::FeePolicyPricingError> {
        with_bin_reader(
            pages,
            self.active_bin,
            self.bin_count,
            false,
            |index, bin| SellBin {
                index,
                original_capacity: bin.original_capacity,
                tokens_remaining: bin.tokens_remaining,
                gor_locked: bin.gor_locked,
            },
            |count, bin_at| {
                sovereign_engine_math::plan_sell_by_index(
                    count,
                    bin_at,
                    max_net_input,
                    payable_principal,
                    base_price,
                    token_decimals,
                    fee_bps,
                )
            },
        )?
        .map_err(|error| {
            crate::fee_policy::FeePolicyPricingError::Policy(
                sovereign_engine_math::fee_policy::FeePolicyError::Math(error),
            )
        })
    }
}

pub(crate) fn validate_sell_pages_v2(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<ValidatedFeePolicySellPages, RuntimeError> {
    let pool = crate::fee_policy::load_engine_pool_v2(
        pool_account,
        engine_program,
        coordinator_program,
        sovereign,
    )?;
    let validated = load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        RemainingAccounts::SellBinPages,
        &BinPoolState::from(&pool),
        |_, _| (),
    )?;
    Ok(ValidatedFeePolicySellPages {
        active_bin: pool.active_bin,
        bin_count: validated.len(),
    })
}

#[cfg(test)]
pub(crate) fn load_sell_bins_v2(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
) -> Result<Vec<SellBin>, RuntimeError> {
    let pool = crate::fee_policy::load_engine_pool_v2(
        pool_account,
        engine_program,
        coordinator_program,
        sovereign,
    )?;
    load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        RemainingAccounts::SellBinPages,
        &BinPoolState::from(&pool),
        |index, bin| SellBin {
            index,
            original_capacity: bin.original_capacity,
            tokens_remaining: bin.tokens_remaining,
            gor_locked: bin.gor_locked,
        },
    )
}

fn load_swap_bins<LoadedBin>(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    coordinator_program: &Pubkey,
    sovereign: &Pubkey,
    direction: RemainingAccounts,
    make_bin: impl Fn(u16, &Bin) -> LoadedBin,
) -> Result<(EnginePool, Vec<LoadedBin>), RuntimeError> {
    let pool = load_engine_pool(pool_account, engine_program, coordinator_program, sovereign)?;
    let bins = load_pool_bins(
        pool_account,
        pages,
        engine_program,
        sovereign,
        direction,
        &BinPoolState::from(&pool),
        make_bin,
    )?;
    Ok((pool, bins))
}

fn load_pool_bins<LoadedBin>(
    pool_account: &AccountInfo<'_>,
    pages: &[AccountInfo<'_>],
    engine_program: &Pubkey,
    sovereign: &Pubkey,
    direction: RemainingAccounts,
    pool: &BinPoolState,
    make_bin: impl Fn(u16, &Bin) -> LoadedBin,
) -> Result<Vec<LoadedBin>, RuntimeError> {
    let buying = direction == RemainingAccounts::BuyBinPages;
    if pool.pool_state != EngineState::Trading
        || pool.core_bins != u32::from(CORE_BINS)
        || pool.extension_bins != u32::from(EXTENSION_BINS)
        || pool.total_bins != u32::from(TOTAL_BINS)
        || pool.bin_zero_capacity == 0
        || pool.active_bin >= pool.total_bins
        || pool.highest_allocated_page > 48
        || pool.active_bin / 128 > pool.highest_allocated_page
        || (buying && pool.outstanding_settled_tokens == 0 && pool.active_bin != 0)
        || pool
            .initial_spendable_inventory
            .checked_sub(pool.spendable_token_reserve)
            != Some(pool.outstanding_settled_tokens)
    {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    if pages.len() > 49 {
        return Err(RuntimeError::Metas(MetaError::InvalidBinPages));
    }
    let addresses: Vec<_> = pages.iter().map(|page| page.key.to_bytes()).collect();
    validate_bin_page_addresses(
        direction,
        &addresses,
        &engine_program.to_bytes(),
        &sovereign.to_bytes(),
        pool.active_bin,
    )
    .map_err(RuntimeError::Metas)?;
    let active_offset = pool.active_bin as usize % 128;
    let capacity = if buying {
        (pages.len() * 128)
            .saturating_sub(active_offset)
            .min((pool.total_bins - pool.active_bin) as usize)
    } else {
        (pages.len() * 128).saturating_sub(127 - active_offset)
    };
    let mut bins = Vec::with_capacity(capacity);
    let mut loaded_exposure = 0_u64;
    let mut loaded_principal = 0_u64;
    let mut covers_all_exposure = false;
    for (distance, account) in pages.iter().enumerate() {
        if !account.is_writable || account.is_signer {
            return Err(RuntimeError::Metas(MetaError::InvalidBinPages));
        }
        let page_index = if buying {
            (pool.active_bin / 128).checked_add(distance as u32)
        } else {
            (pool.active_bin / 128).checked_sub(distance as u32)
        }
        .ok_or(RuntimeError::Metas(MetaError::InvalidBinPages))?;
        if page_index > pool.highest_allocated_page {
            return Err(RuntimeError::Metas(MetaError::InvalidBinPages));
        }
        let canonical = EnginePda::BinArray {
            sovereign: &pool.sovereign,
            page_index,
        }
        .derive(&engine_program.to_bytes())
        .map_err(RuntimeError::Pda)?;
        crate::validate_runtime_account_identity(
            account,
            &Pubkey::new_from_array(canonical.address),
            engine_program,
        )?;
        let address = account.key.to_bytes();
        let owner = account.owner.to_bytes();
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        let page = decode_bin_array_view(
            AccountView {
                address: &address,
                owner: &owner,
                data: &data,
            },
            &canonical.address,
            &engine_program.to_bytes(),
        )
        .map_err(RuntimeError::Abi)?;
        canonical
            .validate(&account.key.to_bytes(), page.bump)
            .map_err(RuntimeError::Pda)?;
        let first_bin = page_index * 128;
        let initialized = (pool.total_bins - first_bin).min(128) as u16;
        if page.sovereign != pool.sovereign
            || page.engine_pool != pool_account.key.to_bytes()
            || page.page_index != page_index
            || page.initialized_bins != initialized
        {
            return Err(RuntimeError::BinAccountingMismatch);
        }
        for position in 0..initialized {
            let offset = if buying {
                position
            } else {
                initialized - 1 - position
            };
            let index = (first_bin + u32::from(offset)) as u16;
            let bin = page
                .bin(usize::from(offset))
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            let outstanding = bin
                .original_capacity
                .checked_sub(bin.tokens_remaining)
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            if bin.original_capacity
                != bin_capacity(pool.bin_zero_capacity, index).map_err(RuntimeError::Math)?
                || (outstanding == 0) != (bin.gor_locked == 0)
                || (u32::from(index) > pool.active_bin && outstanding != 0)
                || (buying
                    && u32::from(index) == pool.active_bin
                    && pool.outstanding_settled_tokens > 0
                    && outstanding == 0)
            {
                return Err(RuntimeError::BinAccountingMismatch);
            }
            loaded_exposure = loaded_exposure
                .checked_add(outstanding)
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            loaded_principal = loaded_principal
                .checked_add(bin.gor_locked)
                .ok_or(RuntimeError::BinAccountingMismatch)?;
            if (buying && u32::from(index) >= pool.active_bin)
                || (!buying && u32::from(index) <= pool.active_bin)
            {
                bins.push(make_bin(index, &bin));
            }
        }
        covers_all_exposure |= page_index == 0;
    }
    if loaded_exposure > pool.outstanding_settled_tokens
        || loaded_principal > pool.principal_gor_reserve
        || (covers_all_exposure
            && (loaded_exposure != pool.outstanding_settled_tokens
                || loaded_principal != pool.principal_gor_reserve))
    {
        return Err(RuntimeError::BinAccountingMismatch);
    }
    Ok(bins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_vault::tests::pool_fixture;
    use sovereign_protocol_abi::{accounts::BinArray, encode_account, pda::LEGACY_TOKEN_PROGRAM};

    fn with_pages(
        active_bin: u32,
        indexes: &[u32],
        configure: impl FnOnce(&mut EnginePool, &mut [BinArray]),
        test: impl FnOnce(&AccountInfo<'_>, &[AccountInfo<'_>], &Pubkey, &Pubkey, &Pubkey),
    ) {
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array([7; 32]);
        let (pool_key, mut pool) =
            pool_fixture(&engine, &coordinator, &sovereign, &LEGACY_TOKEN_PROGRAM);
        pool.active_bin = active_bin;
        pool.highest_allocated_page = active_bin / 128;
        pool.open_bin_array_count = pool.highest_allocated_page + 1;
        pool.bin_zero_capacity = 1_000;
        let mut pages: Vec<_> = indexes
            .iter()
            .map(|index| {
                let canonical = EnginePda::BinArray {
                    sovereign: &pool.sovereign,
                    page_index: *index,
                }
                .derive(&engine.to_bytes())
                .unwrap();
                let initialized = (6_250 - index * 128).min(128) as u16;
                let mut page = BinArray {
                    sovereign: pool.sovereign,
                    engine_pool: pool_key.to_bytes(),
                    rent_refund_recipient: [9; 32],
                    page_index: *index,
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
                    let capacity = bin_capacity(
                        pool.bin_zero_capacity,
                        (index * 128 + u32::from(offset)) as u16,
                    )
                    .unwrap();
                    page.bins[usize::from(offset)] = Bin {
                        original_capacity: capacity,
                        tokens_remaining: capacity,
                        gor_locked: 0,
                    };
                }
                page
            })
            .collect();
        let keys: Vec<_> = pages
            .iter()
            .map(|page| {
                Pubkey::new_from_array(
                    EnginePda::BinArray {
                        sovereign: &pool.sovereign,
                        page_index: page.page_index,
                    }
                    .derive(&engine.to_bytes())
                    .unwrap()
                    .address,
                )
            })
            .collect();
        configure(&mut pool, &mut pages);
        let mut pool_data = encode_account(&pool).unwrap();
        let mut buffers: Vec<_> = pages
            .iter()
            .map(|page| encode_account(page).unwrap())
            .collect();
        let mut balances = alloc::vec![1; pages.len()];
        let mut pool_lamports = 1;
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
        let infos: Vec<_> = keys
            .iter()
            .zip(buffers.iter_mut())
            .zip(balances.iter_mut())
            .map(|((key, data), balance)| {
                AccountInfo::new(key, false, true, balance, data, &engine, false, 0)
            })
            .collect();
        test(&pool_account, &infos, &engine, &coordinator, &sovereign);
    }

    fn set_exposure(pool: &mut EnginePool, tokens: u64, gor: u64) {
        pool.outstanding_settled_tokens = tokens;
        pool.initial_spendable_inventory = pool.spendable_token_reserve + tokens;
        pool.principal_gor_reserve = gor;
    }

    #[test]
    fn directional_bin_capacity_matches_loaded_count_without_growth() {
        for active in [0, 1, 127, 128, 129, 6_144, 6_249] {
            for buying in [false, true] {
                let has_capacity = bin_capacity(1_000, active as u16).unwrap() > 0;
                if buying && !has_capacity {
                    continue;
                }
                let page_index = active / 128;
                let mut indexes = alloc::vec![page_index];
                if buying && page_index < 48 {
                    indexes.push(page_index + 1);
                } else if !buying && page_index > 0 {
                    indexes.push(page_index - 1);
                }
                with_pages(
                    active,
                    &indexes,
                    |pool, pages| {
                        pool.highest_allocated_page = *indexes.iter().max().unwrap();
                        pool.open_bin_array_count = pool.highest_allocated_page + 1;
                        if has_capacity {
                            pages[0].bins[active as usize % 128].tokens_remaining -= 1;
                            pages[0].bins[active as usize % 128].gor_locked = 500;
                            set_exposure(pool, 1, 500);
                        } else {
                            set_exposure(pool, 0, 0);
                        }
                    },
                    |pool, pages, engine, coordinator, sovereign| {
                        for count in 0..=pages.len() {
                            if buying {
                                let loaded = load_buy_bins(
                                    pool,
                                    &pages[..count],
                                    engine,
                                    coordinator,
                                    sovereign,
                                )
                                .unwrap();
                                assert_eq!(loaded.bins.capacity(), loaded.bins.len());
                                let borrowed = validate_buy_pages(
                                    pool,
                                    &pages[..count],
                                    engine,
                                    coordinator,
                                    sovereign,
                                )
                                .unwrap();
                                assert_eq!(borrowed.pool(), loaded.pool());
                                assert_eq!(borrowed.bin_count, loaded.bins.len());
                                for input in [0, 1, 1_000, u64::MAX] {
                                    for fee in [0, 10, 50, 100, 101] {
                                        assert_eq!(
                                            borrowed.plan_with_fee(&pages[..count], input, fee),
                                            loaded.plan_with_fee(input, fee),
                                        );
                                    }
                                }
                            } else {
                                let loaded = load_sell_bins(
                                    pool,
                                    &pages[..count],
                                    engine,
                                    coordinator,
                                    sovereign,
                                )
                                .unwrap();
                                assert_eq!(loaded.bins.capacity(), loaded.bins.len());
                            }
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn borrowed_buy_pages_validate_the_final_unused_page() {
        let indexes: Vec<_> = (0..49).collect();
        with_pages(
            0,
            &indexes,
            |pool, pages| {
                pool.highest_allocated_page = 48;
                pool.open_bin_array_count = 49;
                pages[0].bins[0].tokens_remaining -= 1;
                pages[0].bins[0].gor_locked = 500;
                set_exposure(pool, 1, 500);
            },
            |pool, pages, engine, coordinator, sovereign| {
                let owned = load_buy_bins(pool, pages, engine, coordinator, sovereign).unwrap();
                let borrowed =
                    validate_buy_pages(pool, pages, engine, coordinator, sovereign).unwrap();
                assert_eq!(borrowed.bin_count, usize::from(TOTAL_BINS));
                assert_eq!(
                    borrowed.plan_with_fee(pages, 1_000, 50),
                    owned.plan_with_fee(1_000, 50)
                );
                for page in pages {
                    let _borrow = page.try_borrow_mut_data().unwrap();
                }
                pages[48].try_borrow_mut_data().unwrap()[0] ^= 1;
                let owned_error =
                    load_buy_bins(pool, pages, engine, coordinator, sovereign).unwrap_err();
                assert_eq!(
                    validate_buy_pages(pool, pages, engine, coordinator, sovereign),
                    Err(owned_error)
                );
            },
        );
    }

    #[test]
    fn buy_pages_feed_sequential_planning_and_refund_at_loaded_boundary() {
        with_pages(
            127,
            &[0, 1],
            |pool, pages| {
                pool.highest_allocated_page = 1;
                pool.open_bin_array_count = 2;
                pool.spendable_token_reserve = 10_000;
                pool.virtual_gor_offset = 100_000;
                pool.creator_swap_fee_bps = 100;
                pages[0].bins[127].tokens_remaining = 10;
                pages[0].bins[127].gor_locked = 1_000;
                set_exposure(pool, pages[0].bins[127].original_capacity - 10, 1_000);
            },
            |pool, pages, engine, coordinator, sovereign| {
                let before_pool = pool.try_borrow_data().unwrap().to_vec();
                let before_pages: Vec<_> = pages
                    .iter()
                    .map(|page| page.try_borrow_data().unwrap().to_vec())
                    .collect();
                let partial =
                    load_buy_bins(pool, &pages[..1], engine, coordinator, sovereign).unwrap();
                assert_eq!(partial.bins().len(), 1);
                assert_eq!(partial.bins()[0].index, 127);
                let partial_plan = partial.plan(10_000).unwrap();
                assert_eq!(partial_plan.gross_tokens, 10);
                assert_eq!(partial_plan.next_active_bin, 127);
                assert!(partial_plan.amounts.refunded_gor_input > 0);
                let full = load_buy_bins(pool, pages, engine, coordinator, sovereign).unwrap();
                assert_eq!(full.bins().len(), 129);
                assert!(full
                    .bins()
                    .windows(2)
                    .all(|pair| pair[0].index + 1 == pair[1].index));
                assert_eq!(full.pool(), partial.pool());
                let full_plan = full.plan(10_000).unwrap();
                assert!(full_plan.gross_tokens > partial_plan.gross_tokens);
                assert!(full_plan.next_active_bin > 127);
                assert_eq!(full_plan.changes[0], partial_plan.changes[0]);
                assert_eq!(
                    full_plan,
                    sovereign_engine_math::plan_buy(
                        full.bins(),
                        10_000,
                        10_000,
                        100_000,
                        1_000,
                        100
                    )
                    .unwrap()
                );
                for fee in [10, 50, 100] {
                    assert_eq!(
                        validate_buy_pages(pool, pages, engine, coordinator, sovereign)
                            .unwrap()
                            .plan_with_fee(pages, 10_000, fee),
                        full.plan_with_fee(10_000, fee),
                    );
                    assert_eq!(
                        full.plan_with_fee(10_000, fee).unwrap(),
                        plan_buy(full.bins(), 10_000, 10_000, 100_000, 1_000, fee).unwrap()
                    );
                }
                for fee in [0, 1, 15, 110, 2_010] {
                    assert_eq!(
                        full.plan_with_fee(10_000, fee),
                        Err(RuntimeError::Math(
                            sovereign_engine_math::MathError::InvalidFee
                        ))
                    );
                }
                assert_eq!(&**pool.try_borrow_data().unwrap(), before_pool);
                for (page, before) in pages.iter().zip(before_pages) {
                    assert_eq!(&**page.try_borrow_data().unwrap(), before);
                }
            },
        );
    }

    #[test]
    fn buy_pages_reject_gaps_reordering_duplicates_and_unallocated_pages() {
        with_pages(
            127,
            &[0, 1, 2],
            |pool, pages| {
                pool.highest_allocated_page = 2;
                pool.open_bin_array_count = 3;
                pages[0].bins[127].tokens_remaining -= 1;
                pages[0].bins[127].gor_locked = 500;
                set_exposure(pool, 1, 500);
            },
            |pool, pages, engine, coordinator, sovereign| {
                assert!(load_buy_bins(pool, pages, engine, coordinator, sovereign).is_ok());
                for invalid in [
                    alloc::vec![pages[1].clone()],
                    alloc::vec![pages[0].clone(), pages[0].clone()],
                    alloc::vec![pages[1].clone(), pages[0].clone()],
                    alloc::vec![pages[0].clone(), pages[2].clone()],
                    alloc::vec![pages[0].clone(); 50],
                ] {
                    assert_eq!(
                        load_buy_bins(pool, &invalid, engine, coordinator, sovereign),
                        Err(RuntimeError::Metas(MetaError::InvalidBinPages))
                    );
                }
                assert_eq!(
                    load_buy_bins(pool, &[], engine, coordinator, sovereign)
                        .unwrap()
                        .plan(1_000),
                    Err(RuntimeError::Math(
                        sovereign_engine_math::MathError::BuyNoFill
                    ))
                );
            },
        );
        with_pages(
            0,
            &[0, 1],
            |_, _| {},
            |pool, pages, engine, coordinator, sovereign| {
                assert!(load_buy_bins(pool, &pages[..1], engine, coordinator, sovereign).is_ok());
                assert_eq!(
                    load_buy_bins(pool, pages, engine, coordinator, sovereign),
                    Err(RuntimeError::Metas(MetaError::InvalidBinPages))
                );
            },
        );
    }

    #[test]
    fn buy_pages_validate_unvisited_bins_and_active_cursor() {
        for case in [
            "empty_cursor",
            "stale_cursor",
            "lower_capacity",
            "later_capacity",
            "later_exposure",
        ] {
            with_pages(
                127,
                &[0, 1],
                |pool, pages| {
                    pool.highest_allocated_page = 1;
                    pool.open_bin_array_count = 2;
                    pages[0].bins[127].tokens_remaining -= 1;
                    pages[0].bins[127].gor_locked = 500;
                    set_exposure(pool, 1, 500);
                    match case {
                        "empty_cursor" => {
                            pages[0].bins[127].tokens_remaining += 1;
                            pages[0].bins[127].gor_locked = 0;
                            set_exposure(pool, 0, 0);
                        }
                        "stale_cursor" => {
                            pages[0].bins[127].tokens_remaining += 1;
                            pages[0].bins[127].gor_locked = 0;
                            pages[0].bins[126].tokens_remaining -= 1;
                            pages[0].bins[126].gor_locked = 500;
                        }
                        "lower_capacity" => pages[0].bins[0].original_capacity += 1,
                        "later_capacity" => pages[1].bins[127].original_capacity += 1,
                        "later_exposure" => {
                            pages[1].bins[127].tokens_remaining -= 1;
                            pages[1].bins[127].gor_locked = 500;
                            set_exposure(pool, 2, 1_000);
                        }
                        _ => unreachable!(),
                    }
                },
                |pool, pages, engine, coordinator, sovereign| {
                    assert_eq!(
                        load_buy_bins(pool, pages, engine, coordinator, sovereign),
                        Err(RuntimeError::BinAccountingMismatch),
                        "{case}"
                    );
                },
            );
        }
    }

    #[test]
    fn buy_pages_allow_unloaded_prior_exposure_but_bound_loaded_totals() {
        for case in ["valid", "excess_exposure", "excess_principal"] {
            with_pages(
                129,
                &[1],
                |pool, pages| {
                    pages[0].bins[0].tokens_remaining -= 2;
                    pages[0].bins[0].gor_locked = 500;
                    pages[0].bins[1].tokens_remaining -= 1;
                    pages[0].bins[1].gor_locked = 500;
                    set_exposure(pool, 8, 1_500);
                    match case {
                        "excess_exposure" => set_exposure(pool, 2, 1_500),
                        "excess_principal" => pool.principal_gor_reserve = 999,
                        _ => {}
                    }
                },
                |pool, pages, engine, coordinator, sovereign| {
                    let loaded = load_buy_bins(pool, pages, engine, coordinator, sovereign);
                    if case != "valid" {
                        assert_eq!(loaded, Err(RuntimeError::BinAccountingMismatch), "{case}");
                        return;
                    }
                    let loaded = loaded.unwrap();
                    assert_eq!(loaded.bins().first().unwrap().index, 129);
                    assert_eq!(loaded.bins().last().unwrap().index, 255);
                    assert_eq!(loaded.pool().outstanding_settled_tokens, 8);
                    assert!(loaded.plan(10_000).is_ok());
                },
            );
        }
    }

    #[test]
    fn buy_final_page_exposes_only_initialized_bins() {
        with_pages(
            6_144,
            &[48],
            |pool, pages| {
                pages[0].bins[0].tokens_remaining -= 1;
                pages[0].bins[0].gor_locked = 500;
                set_exposure(pool, 1, 500);
            },
            |pool, pages, engine, coordinator, sovereign| {
                let loaded = load_buy_bins(pool, pages, engine, coordinator, sovereign).unwrap();
                assert_eq!(loaded.bins().len(), 106);
                assert_eq!(loaded.bins().first().unwrap().index, 6_144);
                assert_eq!(loaded.bins().last().unwrap().index, 6_249);
                assert!(loaded.plan(10_000).unwrap().next_active_bin <= 6_249);
            },
        );
    }

    #[test]
    fn sell_pages_are_contiguous_and_partial_ranges_cannot_consume_missing_bins() {
        with_pages(
            129,
            &[1, 0],
            |pool, pages| {
                pages[0].bins[1].tokens_remaining -= 1;
                pages[0].bins[1].gor_locked = 500;
                pages[1].bins[127].tokens_remaining -= 2;
                pages[1].bins[127].gor_locked = 1_000;
                set_exposure(pool, 3, 1_500);
            },
            |pool, pages, engine, coordinator, sovereign| {
                let partial =
                    load_sell_bins(pool, &pages[..1], engine, coordinator, sovereign).unwrap();
                assert_eq!(
                    partial
                        .bins()
                        .iter()
                        .map(|bin| bin.index)
                        .collect::<Vec<_>>(),
                    [129, 128]
                );
                let partial_plan = partial.plan(3).unwrap();
                assert_eq!(partial_plan.net_tokens, 1);
                assert_eq!(partial_plan.next_active_bin, None);
                let full = load_sell_bins(pool, pages, engine, coordinator, sovereign).unwrap();
                assert_eq!(full.bins().len(), 130);
                assert!(full
                    .bins()
                    .windows(2)
                    .all(|pair| pair[0].index == pair[1].index + 1));
                assert_eq!(full.plan(3).unwrap().net_tokens, 3);
                assert_eq!(full.plan(3).unwrap().next_active_bin, Some(0));
                for invalid in [
                    alloc::vec![pages[1].clone()],
                    alloc::vec![pages[0].clone(), pages[0].clone()],
                    alloc::vec![pages[1].clone(), pages[0].clone()],
                ] {
                    assert_eq!(
                        load_sell_bins(pool, &invalid, engine, coordinator, sovereign),
                        Err(RuntimeError::Metas(MetaError::InvalidBinPages))
                    );
                }
                assert_eq!(
                    load_sell_bins(pool, &[], engine, coordinator, sovereign)
                        .unwrap()
                        .plan(1),
                    Err(RuntimeError::Math(
                        sovereign_engine_math::MathError::SellNoFill
                    ))
                );
            },
        );
        with_pages(
            256,
            &[2, 0],
            |_, _| {},
            |pool, pages, engine, coordinator, sovereign| {
                assert_eq!(
                    load_sell_bins(pool, pages, engine, coordinator, sovereign),
                    Err(RuntimeError::Metas(MetaError::InvalidBinPages))
                );
            },
        );
    }

    #[test]
    fn sell_final_page_uses_only_106_initialized_bins() {
        with_pages(
            6_249,
            &[48],
            |pool, pages| {
                pages[0].bins[0].tokens_remaining -= 1;
                pages[0].bins[0].gor_locked = 500;
                set_exposure(pool, 1, 500);
            },
            |pool, pages, engine, coordinator, sovereign| {
                let loaded = load_sell_bins(pool, pages, engine, coordinator, sovereign).unwrap();
                assert_eq!(loaded.bins().len(), 106);
                assert_eq!(loaded.bins().first().unwrap().index, 6_249);
                assert_eq!(loaded.bins().last().unwrap().index, 6_144);
                let plan = loaded.plan(2).unwrap();
                assert_eq!(plan.net_tokens, 1);
                assert_eq!(plan.changes[0].before.index, 6_144);
                assert_eq!(plan.next_active_bin, None);
            },
        );
        with_pages(
            6_249,
            &[48],
            |_, pages| pages[0].initialized_bins = 128,
            |pool, pages, engine, coordinator, sovereign| {
                assert_eq!(
                    load_sell_bins(pool, pages, engine, coordinator, sovereign),
                    Err(RuntimeError::BinAccountingMismatch)
                );
            },
        );
    }

    #[test]
    fn swap_page_identity_checks_precede_data_borrow() {
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        with_pages(
            0,
            &[0],
            |_, _| {},
            |pool, pages, engine, coordinator, sovereign| {
                let held = pages[0].try_borrow_mut_data().unwrap();
                for case in [
                    "address",
                    "owner",
                    "executable",
                    "readonly",
                    "signer",
                    "borrow",
                ] {
                    let mut page = pages[0].clone();
                    let error = match case {
                        "address" => {
                            page.key = &WRONG;
                            RuntimeError::Metas(MetaError::InvalidBinPages)
                        }
                        "owner" => {
                            page.owner = &WRONG;
                            RuntimeError::Abi(sovereign_protocol_abi::AbiError::OwnerMismatch)
                        }
                        "executable" => {
                            page.executable = true;
                            RuntimeError::ExecutableDataAccount
                        }
                        "readonly" => {
                            page.is_writable = false;
                            RuntimeError::Metas(MetaError::InvalidBinPages)
                        }
                        "signer" => {
                            page.is_signer = true;
                            RuntimeError::Metas(MetaError::InvalidBinPages)
                        }
                        _ => RuntimeError::Program(
                            solana_program_error::ProgramError::AccountBorrowFailed,
                        ),
                    };
                    assert_eq!(
                        load_buy_bins(
                            pool,
                            core::slice::from_ref(&page),
                            engine,
                            coordinator,
                            sovereign
                        )
                        .as_ref()
                        .err(),
                        Some(&error),
                        "{case}"
                    );
                    assert_eq!(
                        load_sell_bins(pool, &[page], engine, coordinator, sovereign),
                        Err(error),
                        "{case}"
                    );
                }
                drop(held);
                assert!(load_buy_bins(pool, pages, engine, coordinator, sovereign).is_ok());
                assert!(load_sell_bins(pool, pages, engine, coordinator, sovereign).is_ok());
            },
        );
    }

    #[test]
    fn swap_pages_reject_header_capacity_and_accounting_drift() {
        for case in [
            "bump",
            "sovereign",
            "pool",
            "page_index",
            "initialized",
            "capacity",
            "remaining",
            "empty_lock",
            "unfunded",
            "above_active",
            "missing_exposure",
            "missing_principal",
            "excess_exposure",
            "excess_principal",
            "lifecycle",
            "geometry",
            "unallocated",
            "inventory",
        ] {
            with_pages(
                1,
                &[0],
                |pool, pages| {
                    pages[0].bins[1].tokens_remaining -= 1;
                    pages[0].bins[1].gor_locked = 500;
                    set_exposure(pool, 1, 500);
                    match case {
                        "bump" => pages[0].bump ^= 1,
                        "sovereign" => pages[0].sovereign[0] ^= 1,
                        "pool" => pages[0].engine_pool[0] ^= 1,
                        "page_index" => pages[0].page_index = 1,
                        "initialized" => pages[0].initialized_bins = 127,
                        "capacity" => pages[0].bins[0].original_capacity += 1,
                        "remaining" => pages[0].bins[0].tokens_remaining += 1,
                        "empty_lock" => pages[0].bins[0].gor_locked = 1,
                        "unfunded" => pages[0].bins[1].gor_locked = 0,
                        "above_active" => {
                            pages[0].bins[2].tokens_remaining -= 1;
                            pages[0].bins[2].gor_locked = 1;
                        }
                        "missing_exposure" => set_exposure(pool, 2, 500),
                        "missing_principal" => pool.principal_gor_reserve += 1,
                        "excess_exposure" => set_exposure(pool, 0, 500),
                        "excess_principal" => pool.principal_gor_reserve -= 1,
                        "lifecycle" => pool.pool_state = EngineState::Paused,
                        "geometry" => pool.total_bins -= 1,
                        "unallocated" => pool.active_bin = 128,
                        "inventory" => pool.initial_spendable_inventory += 1,
                        _ => unreachable!(),
                    }
                },
                |pool, pages, engine, coordinator, sovereign| {
                    let before = pages[0].try_borrow_data().unwrap().to_vec();
                    assert!(
                        load_buy_bins(pool, pages, engine, coordinator, sovereign).is_err(),
                        "{case}"
                    );
                    assert!(
                        load_sell_bins(pool, pages, engine, coordinator, sovereign).is_err(),
                        "{case}"
                    );
                    assert_eq!(&**pages[0].try_borrow_data().unwrap(), before);
                },
            );
        }
    }

    #[test]
    fn canonical_page_feeds_authenticated_bins_to_sell_planning() {
        let engine = Pubkey::new_from_array([5; 32]);
        let coordinator = Pubkey::new_from_array([6; 32]);
        let sovereign = Pubkey::new_from_array([7; 32]);
        let (pool_key, mut pool) =
            pool_fixture(&engine, &coordinator, &sovereign, &LEGACY_TOKEN_PROGRAM);
        pool.active_bin = 2;
        pool.bin_zero_capacity = 100;
        pool.initial_spendable_inventory = 105;
        pool.outstanding_settled_tokens = 5;
        pool.principal_gor_reserve = 2_500;
        let canonical = EnginePda::BinArray {
            sovereign: &pool.sovereign,
            page_index: 0,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let page_key = Pubkey::new_from_array(canonical.address);
        let mut page = BinArray {
            sovereign: pool.sovereign,
            engine_pool: pool_key.to_bytes(),
            rent_refund_recipient: [9; 32],
            page_index: 0,
            initialized_bins: 128,
            account_version: 1,
            bump: canonical.bump,
            bins: [Bin {
                original_capacity: 0,
                tokens_remaining: 0,
                gor_locked: 0,
            }; 128],
        };
        for (index, bin) in page.bins.iter_mut().enumerate() {
            let capacity = bin_capacity(pool.bin_zero_capacity, index as u16).unwrap();
            *bin = Bin {
                original_capacity: capacity,
                tokens_remaining: capacity,
                gor_locked: 0,
            };
        }
        page.bins[2].tokens_remaining -= 2;
        page.bins[2].gor_locked = 1_000;
        page.bins[1].tokens_remaining -= 3;
        page.bins[1].gor_locked = 1_500;
        let mut pool_data = encode_account(&pool).unwrap();
        let mut page_data = encode_account(&page).unwrap();
        let original = page_data.clone();
        let mut pool_lamports = 1;
        let mut page_lamports = 1;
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
        let page_account = AccountInfo::new(
            &page_key,
            false,
            true,
            &mut page_lamports,
            &mut page_data,
            &engine,
            false,
            0,
        );
        let loaded = load_sell_bins(
            &pool_account,
            core::slice::from_ref(&page_account),
            &engine,
            &coordinator,
            &sovereign,
        )
        .unwrap();
        assert_eq!(
            loaded
                .bins()
                .iter()
                .map(|bin| bin.index)
                .collect::<Vec<_>>(),
            [2, 1, 0]
        );
        let plan = loaded.plan(3).unwrap();
        assert_eq!(plan.net_tokens, 3);
        assert_eq!(plan.gross_gor_payout, 1_500);
        assert_eq!(plan.next_active_bin, Some(1));
        assert_eq!(loaded.pool(), &pool);
        assert_eq!(&**page_account.try_borrow_data().unwrap(), original);
    }
}
