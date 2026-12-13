#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod fee_policy;

pub const MAX_TOKEN_DECIMALS: u8 = 19;
pub const CORE_BINS: u16 = 5_000;
pub const EXTENSION_BINS: u16 = 1_250;
pub const TOTAL_BINS: u16 = CORE_BINS + EXTENSION_BINS;
pub const MAX_SWAP_FEE_BPS: u16 = 2_000;
const BPS_SCALE: u128 = 10_000;
pub const END_BPS: u128 = 2_000;
const DROP_BPS: u128 = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathError {
    ArithmeticOverflow,
    DivisionByZero,
    UnsupportedDecimals,
    InvalidBasePrice,
    ZeroCapacity,
    InvalidBinIndex,
    InvalidAmount,
    InvalidFee,
    BuyNoFill,
    SellNoFill,
    PriceBelowFloor,
}

pub type MathResult<T> = Result<T, MathError>;

fn narrow(value: u128) -> MathResult<u64> {
    u64::try_from(value).map_err(|_| MathError::ArithmeticOverflow)
}

fn ceil_div(numerator: u128, denominator: u128) -> MathResult<u128> {
    let quotient = numerator
        .checked_div(denominator)
        .ok_or(MathError::DivisionByZero)?;
    let remainder = numerator
        .checked_rem(denominator)
        .ok_or(MathError::DivisionByZero)?;
    quotient
        .checked_add(u128::from(remainder != 0))
        .ok_or(MathError::ArithmeticOverflow)
}

pub fn token_scale(token_decimals: u8) -> MathResult<u128> {
    if token_decimals > MAX_TOKEN_DECIMALS {
        return Err(MathError::UnsupportedDecimals);
    }
    10_u128
        .checked_pow(u32::from(token_decimals))
        .ok_or(MathError::ArithmeticOverflow)
}

pub fn price(gor_amount: u128, token_amount: u64, token_decimals: u8) -> MathResult<u64> {
    let numerator = gor_amount
        .checked_mul(token_scale(token_decimals)?)
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(
        numerator
            .checked_div(u128::from(token_amount))
            .ok_or(MathError::DivisionByZero)?,
    )
}

pub fn spot_price(
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    spendable_token_reserve: u64,
    token_decimals: u8,
) -> MathResult<u64> {
    let pricing_reserve = u128::from(virtual_gor_offset)
        .checked_add(u128::from(principal_gor_reserve))
        .ok_or(MathError::ArithmeticOverflow)?;
    price(pricing_reserve, spendable_token_reserve, token_decimals)
}

fn pricing_reserve(virtual_gor_offset: u64, principal_gor_reserve: u64) -> MathResult<u128> {
    u128::from(virtual_gor_offset)
        .checked_add(u128::from(principal_gor_reserve))
        .ok_or(MathError::ArithmeticOverflow)
}

fn engine_fee(gor_amount: u64, fee_bps: u16) -> MathResult<u64> {
    let numerator = u128::from(gor_amount)
        .checked_mul(u128::from(fee_bps))
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(numerator / BPS_SCALE)
}

pub fn bin_zero_capacity(token_inventory: u64) -> MathResult<u64> {
    let numerator = u128::from(token_inventory)
        .checked_mul(20_000)
        .ok_or(MathError::ArithmeticOverflow)?;
    let denominator =
        u128::from(CORE_BINS) * (BPS_SCALE + END_BPS) + u128::from(EXTENSION_BINS) * END_BPS;
    let capacity = narrow(numerator / denominator)?;
    if capacity == 0 {
        return Err(MathError::ZeroCapacity);
    }
    Ok(capacity)
}

pub fn bin_capacity(bin_zero_capacity: u64, bin_index: u16) -> MathResult<u64> {
    if bin_index >= TOTAL_BINS {
        return Err(MathError::InvalidBinIndex);
    }
    let reduction = DROP_BPS
        .checked_mul(u128::from(bin_zero_capacity))
        .and_then(|value| value.checked_mul(u128::from(bin_index)))
        .ok_or(MathError::ArithmeticOverflow)?
        / (BPS_SCALE * u128::from(CORE_BINS - 1));
    narrow(u128::from(bin_zero_capacity).saturating_sub(reduction))
}

pub fn total_bin_capacity(initial_capacity: u64) -> MathResult<u128> {
    if initial_capacity == 0 {
        return Ok(0);
    }
    let capacity = u128::from(initial_capacity);
    let mut denominator = BPS_SCALE * u128::from(CORE_BINS - 1);
    let mut slope = DROP_BPS
        .checked_mul(capacity)
        .ok_or(MathError::ArithmeticOverflow)?;
    let mut count = ceil_div(
        capacity
            .checked_mul(denominator)
            .ok_or(MathError::ArithmeticOverflow)?,
        slope,
    )?
    .min(u128::from(TOTAL_BINS));
    let gross = capacity
        .checked_mul(count)
        .ok_or(MathError::ArithmeticOverflow)?;
    let mut intercept = 0_u128;
    let mut reduction_sum = 0_u128;
    loop {
        if slope >= denominator {
            let pairs = count
                .checked_mul(count.saturating_sub(1))
                .ok_or(MathError::ArithmeticOverflow)?
                / 2;
            reduction_sum = reduction_sum
                .checked_add(
                    pairs
                        .checked_mul(slope / denominator)
                        .ok_or(MathError::ArithmeticOverflow)?,
                )
                .ok_or(MathError::ArithmeticOverflow)?;
            slope %= denominator;
        }
        if intercept >= denominator {
            reduction_sum = reduction_sum
                .checked_add(
                    count
                        .checked_mul(intercept / denominator)
                        .ok_or(MathError::ArithmeticOverflow)?,
                )
                .ok_or(MathError::ArithmeticOverflow)?;
            intercept %= denominator;
        }
        let maximum = slope
            .checked_mul(count)
            .and_then(|value| value.checked_add(intercept))
            .ok_or(MathError::ArithmeticOverflow)?;
        if maximum < denominator {
            break;
        }
        count = maximum / denominator;
        intercept = maximum % denominator;
        core::mem::swap(&mut denominator, &mut slope);
    }
    gross
        .checked_sub(reduction_sum)
        .ok_or(MathError::ArithmeticOverflow)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialEconomics {
    pub virtual_gor_offset: u64,
    pub initial_spot_price: u64,
    pub bin_zero_capacity: u64,
}

pub fn initialize_economics(
    base_price: u64,
    token_inventory: u64,
    token_decimals: u8,
) -> MathResult<InitialEconomics> {
    let scale = token_scale(token_decimals)?;
    if base_price == 0 {
        return Err(MathError::InvalidBasePrice);
    }
    let capacity = bin_zero_capacity(token_inventory)?;
    let numerator = u128::from(base_price)
        .checked_mul(u128::from(token_inventory))
        .ok_or(MathError::ArithmeticOverflow)?;
    let virtual_gor_offset = narrow(ceil_div(numerator, scale)?)?;
    let initial_spot_price = spot_price(virtual_gor_offset, 0, token_inventory, token_decimals)?;
    Ok(InitialEconomics {
        virtual_gor_offset,
        initial_spot_price,
        bin_zero_capacity: capacity,
    })
}

fn validate_fee(fee_bps: u16) -> MathResult<()> {
    if fee_bps > MAX_SWAP_FEE_BPS || fee_bps.checked_rem(10) != Some(0) {
        return Err(MathError::InvalidFee);
    }
    Ok(())
}

pub fn buy_pricing_budget(gor_input: u64, fee_bps: u16) -> MathResult<u64> {
    validate_fee(fee_bps)?;
    let numerator = u128::from(gor_input)
        .checked_mul(BPS_SCALE)
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(numerator / (BPS_SCALE + u128::from(fee_bps)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuyAmounts {
    pub principal_gor_spent: u64,
    pub engine_fee: u64,
    pub consumed_gor_input: u64,
    pub refunded_gor_input: u64,
}

pub fn buy_amounts(
    gor_input: u64,
    unused_pricing_budget: u64,
    fee_bps: u16,
) -> MathResult<BuyAmounts> {
    let principal_gor_spent = buy_pricing_budget(gor_input, fee_bps)?
        .checked_sub(unused_pricing_budget)
        .ok_or(MathError::InvalidAmount)?;
    let engine_fee = engine_fee(principal_gor_spent, fee_bps)?;
    if principal_gor_spent == 0 || engine_fee == 0 {
        return Err(MathError::BuyNoFill);
    }
    let consumed_gor_input = principal_gor_spent
        .checked_add(engine_fee)
        .ok_or(MathError::ArithmeticOverflow)?;
    let refunded_gor_input = gor_input
        .checked_sub(consumed_gor_input)
        .ok_or(MathError::InvalidAmount)?;
    Ok(BuyAmounts {
        principal_gor_spent,
        engine_fee,
        consumed_gor_input,
        refunded_gor_input,
    })
}

pub fn cpamm_tokens_out(
    token_reserve: u64,
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    gor_input: u64,
) -> MathResult<u64> {
    let pricing_reserve = pricing_reserve(virtual_gor_offset, principal_gor_reserve)?;
    if token_reserve == 0 || pricing_reserve == 0 {
        return Err(MathError::InvalidAmount);
    }
    let numerator = u128::from(token_reserve)
        .checked_mul(u128::from(gor_input))
        .ok_or(MathError::ArithmeticOverflow)?;
    let denominator = pricing_reserve
        .checked_add(u128::from(gor_input))
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(numerator / denominator)
}

pub fn exact_bin_cost(
    token_reserve: u64,
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    tokens: u64,
) -> MathResult<u64> {
    if tokens == 0 || tokens >= token_reserve {
        return Err(MathError::InvalidAmount);
    }
    let pricing_reserve = pricing_reserve(virtual_gor_offset, principal_gor_reserve)?;
    if pricing_reserve == 0 {
        return Err(MathError::InvalidAmount);
    }
    if let Ok(pricing_reserve) = u64::try_from(pricing_reserve) {
        if let Some(numerator) = pricing_reserve.checked_mul(tokens) {
            let denominator = token_reserve - tokens;
            return (numerator / denominator)
                .checked_add(u64::from(numerator % denominator != 0))
                .ok_or(MathError::ArithmeticOverflow);
        }
    }
    let numerator = pricing_reserve
        .checked_mul(u128::from(tokens))
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(ceil_div(numerator, u128::from(token_reserve - tokens))?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuyBin {
    pub index: u16,
    pub original_capacity: u64,
    pub tokens_remaining: u64,
    pub gor_locked: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuyBinChange {
    pub before: BuyBin,
    pub after: BuyBin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuyPlan {
    pub gross_tokens: u64,
    pub amounts: BuyAmounts,
    pub spendable_token_reserve: u64,
    pub principal_gor_reserve: u64,
    pub changes: alloc::vec::Vec<BuyBinChange>,
    pub next_active_bin: u16,
}

pub fn plan_buy(
    bins: &[BuyBin],
    gor_input: u64,
    spendable_token_reserve: u64,
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    fee_bps: u16,
) -> MathResult<BuyPlan> {
    plan_buy_by_index(
        bins.len(),
        |position| Ok(bins[position]),
        gor_input,
        spendable_token_reserve,
        virtual_gor_offset,
        principal_gor_reserve,
        fee_bps,
    )
}

pub fn plan_buy_by_index(
    bin_count: usize,
    mut bin_at: impl FnMut(usize) -> MathResult<BuyBin>,
    gor_input: u64,
    spendable_token_reserve: u64,
    virtual_gor_offset: u64,
    principal_gor_reserve: u64,
    fee_bps: u16,
) -> MathResult<BuyPlan> {
    let mut remaining_budget = buy_pricing_budget(gor_input, fee_bps)?;
    if bin_count > usize::from(TOTAL_BINS) {
        return Err(MathError::InvalidBinIndex);
    }
    let mut supplied_locks = 0_u64;
    let mut previous_index: Option<u16> = None;
    for position in 0..bin_count {
        let bin = bin_at(position)?;
        if bin.index >= TOTAL_BINS
            || previous_index.is_some_and(|previous| previous.checked_add(1) != Some(bin.index))
        {
            return Err(MathError::InvalidBinIndex);
        }
        previous_index = Some(bin.index);
        let outstanding = bin
            .original_capacity
            .checked_sub(bin.tokens_remaining)
            .ok_or(MathError::InvalidAmount)?;
        if (outstanding == 0) != (bin.gor_locked == 0) || (position > 0 && outstanding != 0) {
            return Err(MathError::InvalidAmount);
        }
        supplied_locks = supplied_locks
            .checked_add(bin.gor_locked)
            .ok_or(MathError::ArithmeticOverflow)?;
    }
    if supplied_locks > principal_gor_reserve {
        return Err(MathError::InvalidAmount);
    }
    let mut token_reserve = spendable_token_reserve;
    let mut principal = principal_gor_reserve;
    let mut changes = alloc::vec::Vec::new();
    for position in 0..bin_count {
        if remaining_budget == 0 || token_reserve == 0 {
            break;
        }
        let bin = bin_at(position)?;
        if bin.tokens_remaining == 0 {
            continue;
        }
        let tokens = cpamm_tokens_out(
            token_reserve,
            virtual_gor_offset,
            principal,
            remaining_budget,
        )?
        .min(bin.tokens_remaining)
        .min(token_reserve);
        if tokens == 0 || tokens >= token_reserve {
            break;
        }
        let cost = exact_bin_cost(token_reserve, virtual_gor_offset, principal, tokens)?;
        if cost > remaining_budget {
            break;
        }
        let after = BuyBin {
            tokens_remaining: bin
                .tokens_remaining
                .checked_sub(tokens)
                .ok_or(MathError::ArithmeticOverflow)?,
            gor_locked: bin
                .gor_locked
                .checked_add(cost)
                .ok_or(MathError::ArithmeticOverflow)?,
            ..bin
        };
        token_reserve = token_reserve
            .checked_sub(tokens)
            .ok_or(MathError::ArithmeticOverflow)?;
        principal = principal
            .checked_add(cost)
            .ok_or(MathError::ArithmeticOverflow)?;
        remaining_budget = remaining_budget
            .checked_sub(cost)
            .ok_or(MathError::ArithmeticOverflow)?;
        changes.push(BuyBinChange { before: bin, after });
        if after.tokens_remaining > 0 {
            break;
        }
    }
    let amounts = buy_amounts(gor_input, remaining_budget, fee_bps)?;
    let next_active_bin = changes.last().ok_or(MathError::BuyNoFill)?.after.index;
    Ok(BuyPlan {
        gross_tokens: spendable_token_reserve
            .checked_sub(token_reserve)
            .ok_or(MathError::ArithmeticOverflow)?,
        amounts,
        spendable_token_reserve: token_reserve,
        principal_gor_reserve: principal,
        changes,
        next_active_bin,
    })
}

pub fn bin_sell_payout(
    bin_gor_locked: u64,
    tokens_settled: u64,
    tokens_outstanding: u64,
) -> MathResult<u64> {
    if tokens_outstanding == 0 || tokens_settled > tokens_outstanding {
        return Err(MathError::InvalidAmount);
    }
    let numerator = u128::from(bin_gor_locked)
        .checked_mul(u128::from(tokens_settled))
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(numerator / u128::from(tokens_outstanding))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SellAmounts {
    pub engine_fee: u64,
    pub net_gor_output: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SellBin {
    pub index: u16,
    pub original_capacity: u64,
    pub tokens_remaining: u64,
    pub gor_locked: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SellBinChange {
    pub before: SellBin,
    pub after: SellBin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SellPlan {
    pub net_tokens: u64,
    pub gross_gor_payout: u64,
    pub amounts: SellAmounts,
    pub changes: alloc::vec::Vec<SellBinChange>,
    pub next_active_bin: Option<u16>,
}

fn affordable_bin_tokens(locked: u64, outstanding: u64, budget: u64) -> MathResult<u64> {
    if locked == 0 || outstanding == 0 {
        return Err(MathError::InvalidAmount);
    }
    if budget >= locked {
        return Ok(outstanding);
    }
    let numerator = (u128::from(budget) + 1)
        .checked_mul(u128::from(outstanding))
        .ok_or(MathError::ArithmeticOverflow)?;
    narrow(ceil_div(numerator, u128::from(locked))? - 1)
}

pub fn plan_sell(
    bins: &[SellBin],
    max_net_input: u64,
    payable_principal: u64,
    base_price: u64,
    token_decimals: u8,
    fee_bps: u16,
) -> MathResult<SellPlan> {
    plan_sell_by_index(
        bins.len(),
        |position| Ok(bins[position]),
        max_net_input,
        payable_principal,
        base_price,
        token_decimals,
        fee_bps,
    )
}

/// The reader must return stable bins throughout planning.
pub fn plan_sell_by_index(
    bin_count: usize,
    mut bin_at: impl FnMut(usize) -> MathResult<SellBin>,
    max_net_input: u64,
    payable_principal: u64,
    base_price: u64,
    token_decimals: u8,
    fee_bps: u16,
) -> MathResult<SellPlan> {
    validate_fee(fee_bps)?;
    token_scale(token_decimals)?;
    if base_price == 0 {
        return Err(MathError::InvalidBasePrice);
    }
    if bin_count > usize::from(TOTAL_BINS) {
        return Err(MathError::InvalidBinIndex);
    }
    let mut remaining_input = max_net_input;
    let mut remaining_principal = payable_principal;
    let mut token_bound = max_net_input;
    let mut change_capacity = 0;
    // This allocation bound ignores principal limits; validation stays in order below.
    for position in 0..bin_count {
        if token_bound == 0 {
            break;
        }
        let bin = bin_at(position)?;
        let outstanding = bin.original_capacity.saturating_sub(bin.tokens_remaining);
        if outstanding > 0 {
            change_capacity += 1;
            token_bound = token_bound.saturating_sub(outstanding);
        }
    }
    let mut changes = alloc::vec::Vec::with_capacity(change_capacity);
    let mut next_active_bin = None;
    let mut can_fill = true;
    let mut previous_index: Option<u16> = None;
    for position in 0..bin_count {
        let bin = bin_at(position)?;
        if bin.index >= TOTAL_BINS
            || previous_index.is_some_and(|previous| previous.checked_sub(1) != Some(bin.index))
        {
            return Err(MathError::InvalidBinIndex);
        }
        previous_index = Some(bin.index);
        let outstanding = bin
            .original_capacity
            .checked_sub(bin.tokens_remaining)
            .ok_or(MathError::InvalidAmount)?;
        if (outstanding == 0) != (bin.gor_locked == 0) {
            return Err(MathError::InvalidAmount);
        }
        let mut after = bin;
        if can_fill && remaining_input > 0 && outstanding > 0 {
            let requested = remaining_input.min(outstanding);
            let tokens = requested.min(affordable_bin_tokens(
                bin.gor_locked,
                outstanding,
                remaining_principal,
            )?);
            if tokens > 0 {
                let payout = bin_sell_payout(bin.gor_locked, tokens, outstanding)?;
                after.tokens_remaining = bin
                    .tokens_remaining
                    .checked_add(tokens)
                    .ok_or(MathError::ArithmeticOverflow)?;
                after.gor_locked = bin
                    .gor_locked
                    .checked_sub(payout)
                    .ok_or(MathError::ArithmeticOverflow)?;
                remaining_input = remaining_input
                    .checked_sub(tokens)
                    .ok_or(MathError::ArithmeticOverflow)?;
                remaining_principal = remaining_principal
                    .checked_sub(payout)
                    .ok_or(MathError::ArithmeticOverflow)?;
                changes.push(SellBinChange { before: bin, after });
            }
            if tokens < requested {
                can_fill = false;
            }
        }
        if next_active_bin.is_none() && after.tokens_remaining < after.original_capacity {
            next_active_bin = Some(after.index);
        }
    }
    if next_active_bin.is_none() && previous_index == Some(0) {
        next_active_bin = Some(0);
    }
    let net_tokens = max_net_input
        .checked_sub(remaining_input)
        .ok_or(MathError::ArithmeticOverflow)?;
    let gross_gor_payout = payable_principal
        .checked_sub(remaining_principal)
        .ok_or(MathError::ArithmeticOverflow)?;
    let amounts = sell_amounts(
        gross_gor_payout,
        net_tokens,
        base_price,
        token_decimals,
        fee_bps,
    )?;
    Ok(SellPlan {
        net_tokens,
        gross_gor_payout,
        amounts,
        changes,
        next_active_bin,
    })
}

pub fn sell_amounts(
    gross_gor_payout: u64,
    net_tokens_credited: u64,
    base_price: u64,
    token_decimals: u8,
    fee_bps: u16,
) -> MathResult<SellAmounts> {
    validate_fee(fee_bps)?;
    let payout_scaled = u128::from(gross_gor_payout)
        .checked_mul(token_scale(token_decimals)?)
        .ok_or(MathError::ArithmeticOverflow)?;
    let floor_scaled = u128::from(base_price)
        .checked_mul(u128::from(net_tokens_credited))
        .ok_or(MathError::ArithmeticOverflow)?;
    let engine_fee = engine_fee(gross_gor_payout, fee_bps)?;
    if net_tokens_credited == 0 || engine_fee == 0 {
        return Err(MathError::SellNoFill);
    }
    if payout_scaled < floor_scaled {
        return Err(MathError::PriceBelowFloor);
    }
    price(
        u128::from(gross_gor_payout),
        net_tokens_credited,
        token_decimals,
    )?;
    Ok(SellAmounts {
        engine_fee,
        net_gor_output: gross_gor_payout
            .checked_sub(engine_fee)
            .ok_or(MathError::ArithmeticOverflow)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_bin_capacity_matches_individual_bins() {
        let mut capacities: alloc::vec::Vec<u64> = (0..=256).collect();
        for shift in 0..64 {
            let capacity = 1_u64 << shift;
            capacities.extend([capacity - 1, capacity, capacity.saturating_add(1)]);
        }
        capacities.extend([4_999, 5_000, 6_249, 6_250, 24_994, 24_995, 24_996, u64::MAX]);
        let mut capacity = u64::MAX;
        for _ in 0..128 {
            capacity = capacity
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            capacities.push(capacity);
        }
        for capacity in capacities {
            let expected: u128 = (0..TOTAL_BINS)
                .map(|index| u128::from(bin_capacity(capacity, index).unwrap()))
                .sum();
            assert_eq!(total_bin_capacity(capacity), Ok(expected), "{capacity}");
        }
    }

    #[test]
    fn buy_plan_prices_bins_sequentially_and_refunds_unused_input() {
        let bins = [
            BuyBin {
                index: 0,
                original_capacity: 10,
                tokens_remaining: 10,
                gor_locked: 0,
            },
            BuyBin {
                index: 1,
                original_capacity: 10,
                tokens_remaining: 10,
                gor_locked: 0,
            },
        ];
        let plan = plan_buy(&bins, 1_000, 100, 1_000, 0, 100).unwrap();
        assert_eq!(plan.gross_tokens, 20);
        assert_eq!(plan.changes[0].after.gor_locked, 112);
        assert_eq!(plan.changes[1].after.gor_locked, 139);
        assert_eq!(plan.principal_gor_reserve, 251);
        assert_eq!(plan.spendable_token_reserve, 80);
        assert_eq!(
            plan.amounts,
            BuyAmounts {
                principal_gor_spent: 251,
                engine_fee: 2,
                consumed_gor_input: 253,
                refunded_gor_input: 747
            }
        );
        assert_eq!(plan.next_active_bin, 1);
        assert_ne!(
            plan.amounts.principal_gor_spent,
            exact_bin_cost(100, 1_000, 0, 20).unwrap()
        );
        assert_eq!(bins[0].tokens_remaining, 10);
        assert_eq!(bins[1].gor_locked, 0);
    }

    #[test]
    fn buy_plan_respects_partial_active_bins_loaded_boundaries_and_reserve_limit() {
        let bins = [
            BuyBin {
                index: 127,
                original_capacity: 10,
                tokens_remaining: 0,
                gor_locked: 100,
            },
            BuyBin {
                index: 128,
                original_capacity: 0,
                tokens_remaining: 0,
                gor_locked: 0,
            },
            BuyBin {
                index: 129,
                original_capacity: 100,
                tokens_remaining: 100,
                gor_locked: 0,
            },
        ];
        let plan = plan_buy(&bins, 1_000, 10, 100, 100, 100).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.gross_tokens, 8);
        assert_eq!(plan.amounts.principal_gor_spent, 800);
        assert_eq!(plan.amounts.refunded_gor_input, 192);
        assert_eq!(plan.next_active_bin, 129);
        assert_eq!(plan.spendable_token_reserve, 2);
        assert_eq!(plan.principal_gor_reserve, 900);
        assert_eq!(plan.changes[0].after.tokens_remaining, 92);
        assert_eq!(
            plan_buy(&bins[..2], 1_000, 10, 100, 100, 100),
            Err(MathError::BuyNoFill)
        );

        let partial = [BuyBin {
            index: 127,
            original_capacity: 10,
            tokens_remaining: 5,
            gor_locked: 100,
        }];
        let plan = plan_buy(&partial, 1_000, 10, 100, 100, 100).unwrap();
        assert_eq!(plan.gross_tokens, 5);
        assert_eq!(plan.amounts.principal_gor_spent, 200);
        assert_eq!(plan.changes[0].after.gor_locked, 300);
        assert_eq!(plan.next_active_bin, 127);
        let final_bin = [BuyBin {
            index: TOTAL_BINS - 1,
            ..partial[0]
        }];
        assert_eq!(
            plan_buy(&final_bin, 1_000, 10, 100, 100, 100)
                .unwrap()
                .next_active_bin,
            TOTAL_BINS - 1
        );
    }

    #[test]
    fn buy_plan_validates_unconsumed_bins_and_rejects_zero_fee_or_overflow() {
        let valid = BuyBin {
            index: 0,
            original_capacity: 10,
            tokens_remaining: 10,
            gor_locked: 0,
        };
        assert_eq!(
            plan_buy(&[], 1_000, 100, 1_000, 0, 100),
            Err(MathError::BuyNoFill)
        );
        for (input, reserve, offset, fee, error) in [
            (0, 100, 1_000, 100, MathError::BuyNoFill),
            (1, 100, 1_000, 100, MathError::BuyNoFill),
            (100, 100, 1_000, 10, MathError::BuyNoFill),
            (1_000, 0, 1_000, 100, MathError::BuyNoFill),
            (1_000, 1, 1_000, 100, MathError::BuyNoFill),
            (1_000, 100, 0, 100, MathError::InvalidAmount),
            (1_000, 100, 1_000, 0, MathError::BuyNoFill),
            (1_000, 100, 1_000, 15, MathError::InvalidFee),
            (1_000, 100, 1_000, 2_010, MathError::InvalidFee),
        ] {
            assert_eq!(
                plan_buy(&[valid], input, reserve, offset, 0, fee),
                Err(error)
            );
        }
        for invalid in [
            BuyBin { index: 0, ..valid },
            BuyBin { index: 2, ..valid },
            BuyBin {
                index: TOTAL_BINS,
                ..valid
            },
            BuyBin {
                index: 1,
                tokens_remaining: 11,
                ..valid
            },
            BuyBin {
                index: 1,
                gor_locked: 1,
                ..valid
            },
            BuyBin {
                index: 1,
                tokens_remaining: 9,
                ..valid
            },
            BuyBin {
                index: 1,
                tokens_remaining: 9,
                gor_locked: 1,
                ..valid
            },
        ] {
            assert!(plan_buy(&[valid, invalid], 0, 100, 1_000, 100, 100).is_err());
        }
        let oversize = alloc::vec![valid; usize::from(TOTAL_BINS) + 1];
        assert_eq!(
            plan_buy(&oversize, 1_000, 100, 1_000, 0, 100),
            Err(MathError::InvalidBinIndex)
        );
        let partial = BuyBin {
            original_capacity: 11,
            gor_locked: 100,
            ..valid
        };
        assert_eq!(
            plan_buy(&[partial], 1_000, 100, 1_000, 99, 100),
            Err(MathError::InvalidAmount)
        );
        let overflow = BuyBin {
            original_capacity: 2,
            tokens_remaining: 1,
            gor_locked: u64::MAX,
            ..valid
        };
        assert_eq!(
            plan_buy(&[overflow], u64::MAX, u64::MAX, 1, u64::MAX, 100),
            Err(MathError::ArithmeticOverflow)
        );
        let max = BuyBin {
            original_capacity: u64::MAX,
            tokens_remaining: u64::MAX,
            ..valid
        };
        let plan = plan_buy(&[max], u64::MAX, u64::MAX, 1, 0, 2_000).unwrap();
        assert!(plan.gross_tokens < u64::MAX);
        assert_eq!(
            plan.amounts
                .consumed_gor_input
                .checked_add(plan.amounts.refunded_gor_input),
            Some(u64::MAX)
        );
        assert_eq!(plan.changes[0].after.gor_locked, plan.principal_gor_reserve);
    }

    #[test]
    fn buy_plan_matches_exhaustive_small_integer_reference() {
        for reserve in 2_u64..=14 {
            for offset in [1_u64, 7, 100] {
                for capacity in [0_u64, 1, 3, 20] {
                    for input in 0_u64..=60 {
                        let bins = [
                            BuyBin {
                                index: 0,
                                original_capacity: capacity,
                                tokens_remaining: capacity,
                                gor_locked: 0,
                            },
                            BuyBin {
                                index: 1,
                                original_capacity: 3,
                                tokens_remaining: 3,
                                gor_locked: 0,
                            },
                        ];
                        let original_budget = input * 10_000 / 12_000;
                        let mut budget = original_budget;
                        let mut tokens_left = reserve;
                        let mut principal = 0_u64;
                        let mut expected = alloc::vec::Vec::new();
                        for bin in &bins {
                            if bin.tokens_remaining == 0 {
                                continue;
                            }
                            let mut chosen = 0;
                            let mut chosen_cost = 0;
                            for candidate in 1..tokens_left.min(bin.tokens_remaining + 1) {
                                let numerator = (offset + principal) * candidate;
                                let denominator = tokens_left - candidate;
                                let cost = numerator / denominator
                                    + u64::from(!numerator.is_multiple_of(denominator));
                                if cost <= budget {
                                    chosen = candidate;
                                    chosen_cost = cost;
                                }
                            }
                            if chosen == 0 {
                                break;
                            }
                            tokens_left -= chosen;
                            principal += chosen_cost;
                            budget -= chosen_cost;
                            expected.push(BuyBinChange {
                                before: *bin,
                                after: BuyBin {
                                    tokens_remaining: bin.tokens_remaining - chosen,
                                    gor_locked: chosen_cost,
                                    ..*bin
                                },
                            });
                            if chosen < bin.tokens_remaining {
                                break;
                            }
                        }
                        let fee = principal * 2_000 / 10_000;
                        let result = plan_buy(&bins, input, reserve, offset, 0, 2_000);
                        if principal == 0 || fee == 0 {
                            assert_eq!(result, Err(MathError::BuyNoFill));
                        } else {
                            let result = result.unwrap();
                            assert_eq!(result.gross_tokens, reserve - tokens_left);
                            assert_eq!(result.spendable_token_reserve, tokens_left);
                            assert_eq!(result.principal_gor_reserve, principal);
                            assert_eq!(result.changes, expected);
                            assert_eq!(
                                result.next_active_bin,
                                expected.last().unwrap().after.index
                            );
                            assert_eq!(
                                result.amounts,
                                BuyAmounts {
                                    principal_gor_spent: original_budget - budget,
                                    engine_fee: fee,
                                    consumed_gor_input: principal + fee,
                                    refunded_gor_input: input - principal - fee,
                                }
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn buy_plan_can_be_reversed_without_spending_virtual_reserves() {
        let bins = [
            BuyBin {
                index: 0,
                original_capacity: 10,
                tokens_remaining: 10,
                gor_locked: 0,
            },
            BuyBin {
                index: 1,
                original_capacity: 10,
                tokens_remaining: 10,
                gor_locked: 0,
            },
        ];
        let buy = plan_buy(&bins, 1_000, 100, 1_000, 0, 100).unwrap();
        let reverse: alloc::vec::Vec<_> = buy
            .changes
            .iter()
            .rev()
            .map(|change| SellBin {
                index: change.after.index,
                original_capacity: change.after.original_capacity,
                tokens_remaining: change.after.tokens_remaining,
                gor_locked: change.after.gor_locked,
            })
            .collect();
        let sell = plan_sell(
            &reverse,
            buy.gross_tokens,
            buy.principal_gor_reserve,
            1,
            0,
            100,
        )
        .unwrap();
        assert_eq!(sell.gross_gor_payout, buy.amounts.principal_gor_spent);
        assert_eq!(sell.next_active_bin, Some(0));
        for change in &sell.changes {
            assert_eq!(
                change.after.tokens_remaining,
                change.after.original_capacity
            );
            assert_eq!(change.after.gor_locked, 0);
        }
        assert_eq!(
            buy.amounts.principal_gor_spent,
            buy.changes
                .iter()
                .map(|change| change.after.gor_locked)
                .sum()
        );
    }

    #[test]
    fn initialization_rounds_up_and_uses_actual_decimals() {
        let initial = initialize_economics(7, 3_125, 3).unwrap();
        assert_eq!(initial.virtual_gor_offset, 22);
        assert_eq!(initial.initial_spot_price, 7);
        assert_eq!(spot_price(21, 0, 3_125, 3), Ok(6));
        assert_eq!(
            initialize_economics(7, 10_000, 3)
                .unwrap()
                .virtual_gor_offset,
            70
        );
        assert_eq!(
            initialize_economics(7, 10_000, 0)
                .unwrap()
                .virtual_gor_offset,
            70_000
        );
    }

    #[test]
    fn frozen_taper_vectors() {
        for (inventory, expected_first, expected_sum) in [
            (3_125, 1, 6_249_u128),
            (1_000_000, 320, 1_003_085),
            (1_000_000_000, 320_000, 999_963_130),
        ] {
            let capacity = bin_zero_capacity(inventory).unwrap();
            assert_eq!(capacity, expected_first);
            let sum: u128 = (0..TOTAL_BINS)
                .map(|index| u128::from(bin_capacity(capacity, index).unwrap()))
                .sum();
            assert_eq!(sum, expected_sum);
        }
        for (index, expected) in [(4_999, 64_000), (5_000, 63_949), (6_248, 39), (6_249, 0)] {
            assert_eq!(bin_capacity(320_000, index), Ok(expected));
        }
    }

    #[test]
    fn rejects_invalid_initialization_and_price_domains() {
        assert_eq!(token_scale(19), Ok(10_000_000_000_000_000_000));
        assert_eq!(token_scale(20), Err(MathError::UnsupportedDecimals));
        for inventory in [0, 1, 3_124] {
            assert_eq!(
                initialize_economics(1, inventory, 9),
                Err(MathError::ZeroCapacity)
            );
        }
        assert_eq!(
            initialize_economics(0, 3_125, 9),
            Err(MathError::InvalidBasePrice)
        );
        assert_eq!(
            initialize_economics(u64::MAX, u64::MAX, 0),
            Err(MathError::ArithmeticOverflow)
        );
        assert_eq!(
            initialize_economics(u64::MAX, 3_125, 19),
            Err(MathError::ArithmeticOverflow)
        );
        assert_eq!(spot_price(1, 0, 0, 9), Err(MathError::DivisionByZero));
        assert_eq!(
            spot_price(u64::MAX, u64::MAX, 1, 19),
            Err(MathError::ArithmeticOverflow)
        );
        assert_eq!(bin_capacity(1, TOTAL_BINS), Err(MathError::InvalidBinIndex));
    }

    #[test]
    fn ceiling_does_not_add_to_the_numerator() {
        assert_eq!(ceil_div(u128::MAX, u128::MAX), Ok(1));
        assert_eq!(ceil_div(u128::MAX, 2), Ok(u128::MAX / 2 + 1));
        assert_eq!(ceil_div(1, 0), Err(MathError::DivisionByZero));
    }

    #[test]
    fn initial_reserve_is_minimal_across_supported_decimals() {
        for decimals in 0..=MAX_TOKEN_DECIMALS {
            for inventory in [3_125, 9_999, 1_000_000, 1_000_000_000, u64::MAX] {
                for base_price in [1, 7, 1_000_000_000, u64::MAX] {
                    if let Ok(initial) = initialize_economics(base_price, inventory, decimals) {
                        assert!(initial.initial_spot_price >= base_price);
                        assert!(
                            spot_price(initial.virtual_gor_offset - 1, 0, inventory, decimals)
                                .unwrap()
                                < base_price
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn buy_fee_order_and_partial_refunds() {
        assert_eq!(buy_pricing_budget(10_010, 10), Ok(10_000));
        assert_eq!(
            buy_amounts(10_010, 6_000, 10),
            Ok(BuyAmounts {
                principal_gor_spent: 4_000,
                engine_fee: 4,
                consumed_gor_input: 4_004,
                refunded_gor_input: 6_006,
            })
        );
        assert_eq!(buy_amounts(1_200, 0, 2_000).unwrap().engine_fee, 200);
        assert_eq!(buy_amounts(1_002, 0, 10).unwrap().refunded_gor_input, 1);
        assert_eq!(buy_amounts(1_000, 0, 10), Err(MathError::BuyNoFill));
        assert_eq!(buy_amounts(10_000, 0, 0), Err(MathError::BuyNoFill));
        assert_eq!(buy_pricing_budget(10_000, 0), Ok(10_000));
        assert_eq!(buy_amounts(1_001, 1_001, 10), Err(MathError::InvalidAmount));
        for fee in [1, 11, 2_010, u16::MAX] {
            assert_eq!(buy_pricing_budget(10_000, fee), Err(MathError::InvalidFee));
        }
        for fee in [10, 2_000] {
            let amounts = buy_amounts(u64::MAX, 0, fee).unwrap();
            assert_eq!(
                amounts.consumed_gor_input + amounts.refunded_gor_input,
                u64::MAX
            );
        }
    }

    #[test]
    fn cpamm_inverse_rounds_up_and_reprices_each_bin() {
        assert_eq!(cpamm_tokens_out(1_000, 100, 0, 20), Ok(166));
        assert_eq!(exact_bin_cost(1_000, 100, 0, 100), Ok(12));
        assert_eq!(exact_bin_cost(900, 100, 12, 100), Ok(14));
        assert_eq!(exact_bin_cost(1_000, 100, 0, 200), Ok(25));
        assert_eq!(
            exact_bin_cost(1_000, 100, 0, 1_000),
            Err(MathError::InvalidAmount)
        );
        assert_eq!(
            cpamm_tokens_out(1_000, 0, 0, 1),
            Err(MathError::InvalidAmount)
        );
        assert_eq!(
            cpamm_tokens_out(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
            Ok(u64::MAX / 3)
        );
        assert_eq!(
            exact_bin_cost(u64::MAX, u64::MAX, u64::MAX, u64::MAX - 1),
            Err(MathError::ArithmeticOverflow)
        );
        for budget in 1..=1_000 {
            let tokens = cpamm_tokens_out(10_000, 1_000, 700, budget).unwrap();
            let cost = exact_bin_cost(10_000, 1_000, 700, tokens).unwrap();
            assert!(cost <= budget);
            assert!(cpamm_tokens_out(10_000, 1_000, 700, cost).unwrap() >= tokens);
            assert!(cpamm_tokens_out(10_000, 1_000, 700, cost - 1).unwrap() < tokens);
        }
    }

    #[test]
    fn exact_bin_cost_matches_wide_reference_at_fast_path_boundaries() {
        let values = [0, 1, 2, 17, u32::MAX as u64, u64::MAX / 2, u64::MAX];
        for reserve in values {
            for tokens in values {
                for virtual_gor in values {
                    for principal in values {
                        let expected = if tokens == 0 || tokens >= reserve {
                            Err(MathError::InvalidAmount)
                        } else {
                            let pricing = u128::from(virtual_gor) + u128::from(principal);
                            if pricing == 0 {
                                Err(MathError::InvalidAmount)
                            } else if let Some(numerator) = pricing.checked_mul(u128::from(tokens))
                            {
                                u64::try_from(numerator.div_ceil(u128::from(reserve - tokens)))
                                    .map_err(|_| MathError::ArithmeticOverflow)
                            } else {
                                Err(MathError::ArithmeticOverflow)
                            }
                        };
                        assert_eq!(
                            exact_bin_cost(reserve, virtual_gor, principal, tokens),
                            expected,
                            "reserve={reserve}, tokens={tokens}, virtual={virtual_gor}, principal={principal}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sell_plan_reverses_bins_without_mutating_the_input() {
        let bins = [
            SellBin {
                index: 2,
                original_capacity: 5,
                tokens_remaining: 2,
                gor_locked: 1_001,
            },
            SellBin {
                index: 1,
                original_capacity: 10,
                tokens_remaining: 4,
                gor_locked: 1_200,
            },
            SellBin {
                index: 0,
                original_capacity: 10,
                tokens_remaining: 10,
                gor_locked: 0,
            },
        ];
        let original = bins;
        let plan = plan_sell(&bins, 5, 2_201, 280, 0, 100).unwrap();
        assert_eq!(plan.net_tokens, 5);
        assert_eq!(plan.gross_gor_payout, 1_401);
        assert_eq!(
            plan.amounts,
            SellAmounts {
                engine_fee: 14,
                net_gor_output: 1_387
            }
        );
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.changes[0].after.tokens_remaining, 5);
        assert_eq!(plan.changes[0].after.gor_locked, 0);
        assert_eq!(plan.changes[1].after.tokens_remaining, 6);
        assert_eq!(plan.changes[1].after.gor_locked, 800);
        assert_eq!(plan.next_active_bin, Some(1));
        assert_eq!(bins, original);
    }

    #[test]
    fn sell_plan_affordability_inverse_matches_exhaustive_small_values() {
        for locked in 1..=32 {
            for outstanding in 1..=16 {
                for budget in 0..=locked {
                    let expected = (0..=outstanding)
                        .filter(|tokens| locked * tokens / outstanding <= budget)
                        .max()
                        .unwrap();
                    assert_eq!(
                        affordable_bin_tokens(locked, outstanding, budget),
                        Ok(expected)
                    );
                }
            }
        }
        assert_eq!(
            affordable_bin_tokens(u64::MAX, u64::MAX, u64::MAX - 1),
            Ok(u64::MAX - 1)
        );
        assert_eq!(affordable_bin_tokens(1, u64::MAX, 0), Ok(u64::MAX - 1));
    }

    #[test]
    fn sell_plan_bounds_input_principal_and_loaded_bins() {
        let bins = [
            SellBin {
                index: 4,
                original_capacity: 3,
                tokens_remaining: 0,
                gor_locked: 1_001,
            },
            SellBin {
                index: 3,
                original_capacity: 5,
                tokens_remaining: 0,
                gor_locked: 100,
            },
        ];
        let input_limited = plan_sell(&bins, 1, 1_101, 1, 0, 100).unwrap();
        assert_eq!(
            (input_limited.net_tokens, input_limited.gross_gor_payout),
            (1, 333)
        );
        let principal_limited = plan_sell(&bins, 8, 667, 1, 0, 100).unwrap();
        assert_eq!(
            (
                principal_limited.net_tokens,
                principal_limited.gross_gor_payout
            ),
            (2, 667)
        );
        assert_eq!(principal_limited.changes.len(), 1);
        assert_eq!(principal_limited.next_active_bin, Some(4));
        let page_limited = plan_sell(&bins[..1], 8, 1_101, 1, 0, 100).unwrap();
        assert_eq!(
            (page_limited.net_tokens, page_limited.gross_gor_payout),
            (3, 1_001)
        );
        assert_eq!(page_limited.next_active_bin, None);
        let full = plan_sell(&bins, 100, 1_101, 1, 0, 100).unwrap();
        assert_eq!((full.net_tokens, full.gross_gor_payout), (8, 1_101));
        assert!(full
            .changes
            .iter()
            .all(
                |change| change.after.tokens_remaining == change.after.original_capacity
                    && change.after.gor_locked == 0
            ));
    }

    #[test]
    fn sell_plan_never_searches_smaller_fills_to_pass_the_floor() {
        let bins = [
            SellBin {
                index: 1,
                original_capacity: 2,
                tokens_remaining: 0,
                gor_locked: 1_000,
            },
            SellBin {
                index: 0,
                original_capacity: 3,
                tokens_remaining: 0,
                gor_locked: 3,
            },
        ];
        assert!(plan_sell(&bins, 2, 1_003, 300, 0, 100).is_ok());
        assert_eq!(
            plan_sell(&bins, 4, 1_003, 300, 0, 100),
            Err(MathError::PriceBelowFloor)
        );
        assert_eq!(
            plan_sell(&bins, 5, 1_003, 300, 0, 100),
            Err(MathError::PriceBelowFloor)
        );
        let dust = [SellBin {
            index: 0,
            original_capacity: 3,
            tokens_remaining: 0,
            gor_locked: 99,
        }];
        assert_eq!(
            plan_sell(&dust, 3, 99, 1, 0, 100),
            Err(MathError::SellNoFill)
        );
        assert_eq!(
            plan_sell(&bins, 2, 1_003, 1, 0, 0),
            Err(MathError::SellNoFill)
        );
    }

    #[test]
    fn sell_plan_partial_then_full_reversal_preserves_all_locked_gor() {
        let bin = SellBin {
            index: 0,
            original_capacity: 3,
            tokens_remaining: 0,
            gor_locked: 1_001,
        };
        let partial = plan_sell(&[bin], 1, 1_001, 1, 0, 100).unwrap();
        let remaining = partial.changes[0].after;
        assert_eq!((remaining.tokens_remaining, remaining.gor_locked), (1, 668));
        let full = plan_sell(&[remaining], 2, 668, 1, 0, 100).unwrap();
        assert_eq!(partial.gross_gor_payout + full.gross_gor_payout, 1_001);
        assert_eq!(full.changes[0].after.gor_locked, 0);
        assert_eq!(full.next_active_bin, Some(0));
        let wide = SellBin {
            original_capacity: u64::MAX,
            gor_locked: u64::MAX,
            ..bin
        };
        let full = plan_sell(&[wide], u64::MAX, u64::MAX, 1, 0, 100).unwrap();
        assert_eq!(full.net_tokens, u64::MAX);
        assert_eq!(full.gross_gor_payout, u64::MAX);
        assert_eq!(full.changes[0].after.tokens_remaining, u64::MAX);
    }

    #[test]
    fn sell_plan_validates_even_unconsumed_bins_and_skips_empty_bins() {
        let full = SellBin {
            index: 2,
            original_capacity: 3,
            tokens_remaining: 0,
            gor_locked: 1_000,
        };
        let empty = SellBin {
            index: 1,
            original_capacity: 0,
            tokens_remaining: 0,
            gor_locked: 0,
        };
        let lower = SellBin { index: 0, ..full };
        let plan = plan_sell(&[full, empty, lower], 6, 2_000, 1, 0, 100).unwrap();
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.net_tokens, 6);
        assert_eq!(plan.next_active_bin, Some(0));
        for invalid in [
            SellBin { index: 2, ..empty },
            SellBin { index: 0, ..empty },
            SellBin {
                index: TOTAL_BINS,
                ..empty
            },
        ] {
            assert_eq!(
                plan_sell(&[full, invalid], 1, 2_000, 1, 0, 100),
                Err(MathError::InvalidBinIndex)
            );
        }
        for invalid in [
            SellBin {
                tokens_remaining: 1,
                ..empty
            },
            SellBin {
                gor_locked: 1,
                ..empty
            },
            SellBin {
                original_capacity: 1,
                ..empty
            },
        ] {
            assert_eq!(
                plan_sell(&[full, invalid], 1, 2_000, 1, 0, 100),
                Err(MathError::InvalidAmount)
            );
        }
        assert_eq!(
            plan_sell(&[], 1, 1_000, 1, 0, 100),
            Err(MathError::SellNoFill)
        );
        assert_eq!(
            plan_sell(&[full], 0, 1_000, 1, 0, 100),
            Err(MathError::SellNoFill)
        );
        assert_eq!(
            plan_sell(&[full], 3, 0, 1, 0, 100),
            Err(MathError::SellNoFill)
        );
        assert_eq!(
            plan_sell(&[full], 3, 1_000, 0, 0, 100),
            Err(MathError::InvalidBasePrice)
        );
        assert_eq!(
            plan_sell(&[full], 3, 1_000, 1, 20, 100),
            Err(MathError::UnsupportedDecimals)
        );
        assert_eq!(
            plan_sell(&[full], 3, 1_000, 1, 0, 101),
            Err(MathError::InvalidFee)
        );
    }

    #[test]
    fn sell_reverses_locked_principal_and_checks_aggregate_floor() {
        assert_eq!(bin_sell_payout(1_001, 1, 3), Ok(333));
        assert_eq!(bin_sell_payout(668, 2, 2), Ok(668));
        assert_eq!(bin_sell_payout(u64::MAX, u64::MAX, u64::MAX), Ok(u64::MAX));
        assert_eq!(bin_sell_payout(1_000, 2, 1), Err(MathError::InvalidAmount));
        assert_eq!(bin_sell_payout(1_000, 0, 0), Err(MathError::InvalidAmount));
        assert_eq!(
            sell_amounts(1_000, 3, 333, 0, 10),
            Ok(SellAmounts {
                engine_fee: 1,
                net_gor_output: 999,
            })
        );
        assert_eq!(
            sell_amounts(1_000, 3, 334, 0, 10),
            Err(MathError::PriceBelowFloor)
        );
        assert_eq!(sell_amounts(999, 1, 1, 0, 10), Err(MathError::SellNoFill));
        assert_eq!(sell_amounts(1_000, 1, 1, 0, 0), Err(MathError::SellNoFill));
        assert_eq!(sell_amounts(1_000, 1, 1, 0, 2_000).unwrap().engine_fee, 200);
        assert_eq!(
            sell_amounts(u64::MAX, 1, 1, 19, 10),
            Err(MathError::ArithmeticOverflow)
        );
    }
}
