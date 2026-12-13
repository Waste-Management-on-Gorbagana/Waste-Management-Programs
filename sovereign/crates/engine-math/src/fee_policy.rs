use alloc::vec::Vec;

use crate::{
    exact_bin_cost, BuyAmounts, BuyBin, BuyBinChange, BuyPlan, MathError, MAX_SWAP_FEE_BPS,
    TOTAL_BINS,
};

pub const MAX_BUY_FEE_TIERS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeePolicyError {
    InvalidInventory,
    InvalidTierCount,
    InvalidThreshold,
    InvalidFee,
    FeeExceedsProtocolCap,
    TraderFeeExceeded,
    InvalidExposure,
    InvalidAmount,
    ArithmeticOverflow,
    InsufficientBudget,
    BuyNoFill,
    Math(MathError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuyFeeTier {
    pub starts_at_outstanding: u64,
    pub fee_bps: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryFeePolicy {
    initial_inventory: u64,
    sell_fee_bps: u16,
    buy_tiers: Vec<BuyFeeTier>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuyFeeSegment {
    pub starts_at_outstanding: u64,
    pub gross_tokens: u64,
    pub configured_fee_bps: u16,
    pub effective_fee_bps: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TieredBuyRequest {
    pub gor_input: u64,
    pub spendable_token_reserve: u64,
    pub virtual_gor_offset: u64,
    pub principal_gor_reserve: u64,
    pub protocol_cap_bps: u16,
    pub max_swap_fee_bps: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierBuyFill {
    pub tier_index: u8,
    pub gross_tokens: u64,
    pub principal_gor_spent: u64,
    pub configured_fee_bps: u16,
    pub effective_fee_bps: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "A tiered buy plan requires authenticated runtime settlement and verified token receipt"]
pub struct TieredBuyPlan {
    pub buy: BuyPlan,
    pub tiers: Vec<TierBuyFill>,
}

fn validate_fee(fee_bps: u16) -> Result<(), FeePolicyError> {
    if !(10..=MAX_SWAP_FEE_BPS).contains(&fee_bps) || !fee_bps.is_multiple_of(10) {
        return Err(FeePolicyError::InvalidFee);
    }
    Ok(())
}

fn effective_fee(
    configured: u16,
    protocol_cap: u16,
    trader_max: u16,
) -> Result<u16, FeePolicyError> {
    validate_fee(protocol_cap)?;
    let effective = configured.min(protocol_cap);
    if effective > trader_max {
        return Err(FeePolicyError::TraderFeeExceeded);
    }
    Ok(effective)
}

impl InventoryFeePolicy {
    pub fn new(
        initial_inventory: u64,
        sell_fee_bps: u16,
        buy_tiers: &[BuyFeeTier],
        protocol_cap: u16,
    ) -> Result<Self, FeePolicyError> {
        if initial_inventory == 0 {
            return Err(FeePolicyError::InvalidInventory);
        }
        if buy_tiers.is_empty() || buy_tiers.len() > MAX_BUY_FEE_TIERS {
            return Err(FeePolicyError::InvalidTierCount);
        }
        validate_fee(protocol_cap)?;
        validate_fee(sell_fee_bps)?;
        if sell_fee_bps > protocol_cap {
            return Err(FeePolicyError::FeeExceedsProtocolCap);
        }
        for (index, tier) in buy_tiers.iter().enumerate() {
            validate_fee(tier.fee_bps)?;
            if tier.fee_bps > protocol_cap {
                return Err(FeePolicyError::FeeExceedsProtocolCap);
            }
            if tier.starts_at_outstanding >= initial_inventory
                || (index == 0 && tier.starts_at_outstanding != 0)
                || (index > 0
                    && tier.starts_at_outstanding <= buy_tiers[index - 1].starts_at_outstanding)
            {
                return Err(FeePolicyError::InvalidThreshold);
            }
            if index > 0 && tier.fee_bps < buy_tiers[index - 1].fee_bps {
                return Err(FeePolicyError::InvalidFee);
            }
        }
        Ok(Self {
            initial_inventory,
            sell_fee_bps,
            buy_tiers: buy_tiers.to_vec(),
        })
    }

    pub fn initial_inventory(&self) -> u64 {
        self.initial_inventory
    }
    pub fn sell_fee_bps(&self) -> u16 {
        self.sell_fee_bps
    }
    pub fn buy_tiers(&self) -> &[BuyFeeTier] {
        &self.buy_tiers
    }

    pub fn effective_sell_fee(
        &self,
        protocol_cap: u16,
        trader_max: u16,
    ) -> Result<u16, FeePolicyError> {
        effective_fee(self.sell_fee_bps, protocol_cap, trader_max)
    }

    pub fn plan_buy(
        &self,
        bins: &[BuyBin],
        request: &TieredBuyRequest,
    ) -> Result<TieredBuyPlan, FeePolicyError> {
        self.plan_buy_by_index(bins.len(), |position| Ok(bins[position]), request)
    }

    /// The reader must return stable bins throughout planning.
    pub fn plan_buy_by_index(
        &self,
        bin_count: usize,
        mut bin_at: impl FnMut(usize) -> Result<BuyBin, MathError>,
        request: &TieredBuyRequest,
    ) -> Result<TieredBuyPlan, FeePolicyError> {
        validate_fee(request.protocol_cap_bps)?;
        let mut outstanding = self
            .initial_inventory
            .checked_sub(request.spendable_token_reserve)
            .ok_or(FeePolicyError::InvalidExposure)?;
        if bin_count > usize::from(TOTAL_BINS) {
            return Err(FeePolicyError::Math(MathError::InvalidBinIndex));
        }
        let mut supplied_locks = 0_u64;
        let mut supplied_exposure = 0_u64;
        // Defer bound errors until after the original validation checks.
        let mut token_bound = crate::cpamm_tokens_out(
            request.spendable_token_reserve,
            request.virtual_gor_offset,
            request.principal_gor_reserve,
            request.gor_input,
        );
        let mut change_capacity = 0;
        let mut previous_index: Option<u16> = None;
        for position in 0..bin_count {
            let bin = bin_at(position).map_err(FeePolicyError::Math)?;
            if bin.index >= TOTAL_BINS
                || previous_index.is_some_and(|previous| previous.checked_add(1) != Some(bin.index))
            {
                return Err(FeePolicyError::Math(MathError::InvalidBinIndex));
            }
            previous_index = Some(bin.index);
            let exposure = bin
                .original_capacity
                .checked_sub(bin.tokens_remaining)
                .ok_or(FeePolicyError::InvalidAmount)?;
            if (exposure == 0) != (bin.gor_locked == 0) || (position > 0 && exposure != 0) {
                return Err(FeePolicyError::InvalidAmount);
            }
            supplied_locks = supplied_locks
                .checked_add(bin.gor_locked)
                .ok_or(FeePolicyError::ArithmeticOverflow)?;
            supplied_exposure = supplied_exposure
                .checked_add(exposure)
                .ok_or(FeePolicyError::ArithmeticOverflow)?;
            if let Ok(bound) = &mut token_bound {
                if *bound > 0 && bin.tokens_remaining > 0 {
                    change_capacity += 1;
                    *bound = bound.saturating_sub(bin.tokens_remaining);
                }
            }
        }
        if supplied_locks > request.principal_gor_reserve || supplied_exposure > outstanding {
            return Err(FeePolicyError::InvalidExposure);
        }
        if request.spendable_token_reserve <= 1 || request.gor_input == 0 {
            return Err(FeePolicyError::BuyNoFill);
        }
        if request.virtual_gor_offset == 0 && request.principal_gor_reserve == 0 {
            return Err(FeePolicyError::InvalidAmount);
        }
        let mut reserve = request.spendable_token_reserve;
        let mut principal = request.principal_gor_reserve;
        let mut fees = BuyFeeAccumulator::default();
        // Ignoring fees and per-bin ceiling costs bounds tokens from above.
        // Reserve only reachable nonempty bins, avoiding bump-heap Vec growth.
        token_bound.map_err(FeePolicyError::Math)?;
        let mut changes = Vec::with_capacity(change_capacity);
        let mut tiers: Vec<TierBuyFill> = Vec::with_capacity(self.buy_tiers.len());
        let mut tier_index = self
            .buy_tiers
            .iter()
            .rposition(|tier| tier.starts_at_outstanding <= outstanding)
            .ok_or(FeePolicyError::InvalidThreshold)?;
        let mut exhausted = false;
        for position in 0..bin_count {
            let bin = bin_at(position).map_err(FeePolicyError::Math)?;
            let mut after = bin;
            while after.tokens_remaining > 0 && reserve > 1 {
                while tier_index + 1 < self.buy_tiers.len()
                    && outstanding >= self.buy_tiers[tier_index + 1].starts_at_outstanding
                {
                    tier_index += 1;
                }
                let tier = self.buy_tiers[tier_index];
                let next = self
                    .buy_tiers
                    .get(tier_index + 1)
                    .map_or(self.initial_inventory, |tier| tier.starts_at_outstanding);
                let maximum = after
                    .tokens_remaining
                    .min(next - outstanding)
                    .min(reserve - 1);
                let rate = tier.fee_bps.min(request.protocol_cap_bps);
                let mut lower = 0_u64;
                let mut upper = maximum;
                let mut probe_maximum = true;
                let mut filled_cost = 0;
                while lower < upper {
                    // Fully affordable bins need no binary search.
                    let candidate = if probe_maximum {
                        probe_maximum = false;
                        maximum
                    } else {
                        lower + (upper - lower).div_ceil(2)
                    };
                    let cost = match exact_bin_cost(
                        reserve,
                        request.virtual_gor_offset,
                        principal,
                        candidate,
                    ) {
                        Ok(cost) => cost,
                        Err(MathError::ArithmeticOverflow) => {
                            upper = candidate - 1;
                            continue;
                        }
                        Err(error) => return Err(FeePolicyError::Math(error)),
                    };
                    let candidate_principal = u128::from(fees.principal) + u128::from(cost);
                    let candidate_fee = (fees.weighted_fee_numerator
                        + u128::from(cost) * u128::from(rate))
                        / 10_000;
                    if candidate_principal + candidate_fee <= u128::from(request.gor_input) {
                        lower = candidate;
                        filled_cost = cost;
                    } else {
                        upper = candidate - 1;
                    }
                }
                if lower == 0 {
                    exhausted = true;
                    break;
                }
                effective_fee(
                    tier.fee_bps,
                    request.protocol_cap_bps,
                    request.max_swap_fee_bps,
                )?;
                let cost = filled_cost;
                fees.record_principal(cost, rate)?;
                principal = principal
                    .checked_add(cost)
                    .ok_or(FeePolicyError::ArithmeticOverflow)?;
                after.gor_locked = after
                    .gor_locked
                    .checked_add(cost)
                    .ok_or(FeePolicyError::ArithmeticOverflow)?;
                after.tokens_remaining -= lower;
                reserve -= lower;
                outstanding = self.initial_inventory - reserve;
                if let Some(fill) = tiers
                    .last_mut()
                    .filter(|fill| usize::from(fill.tier_index) == tier_index)
                {
                    fill.gross_tokens = fill
                        .gross_tokens
                        .checked_add(lower)
                        .ok_or(FeePolicyError::ArithmeticOverflow)?;
                    fill.principal_gor_spent = fill
                        .principal_gor_spent
                        .checked_add(cost)
                        .ok_or(FeePolicyError::ArithmeticOverflow)?;
                } else {
                    tiers.push(TierBuyFill {
                        tier_index: tier_index as u8,
                        gross_tokens: lower,
                        principal_gor_spent: cost,
                        configured_fee_bps: tier.fee_bps,
                        effective_fee_bps: rate,
                    });
                }
                if lower < maximum {
                    exhausted = true;
                    break;
                }
            }
            if after != bin {
                changes.push(BuyBinChange { before: bin, after });
            }
            if exhausted || reserve <= 1 {
                break;
            }
        }
        let amounts = fees.amounts(request.gor_input)?;
        let next_active_bin = changes.last().ok_or(FeePolicyError::BuyNoFill)?.after.index;
        Ok(TieredBuyPlan {
            buy: BuyPlan {
                gross_tokens: request.spendable_token_reserve - reserve,
                amounts,
                spendable_token_reserve: reserve,
                principal_gor_reserve: principal,
                changes,
                next_active_bin,
            },
            tiers,
        })
    }

    pub fn buy_segments(
        &self,
        outstanding: u64,
        gross_tokens: u64,
        protocol_cap: u16,
        trader_max: u16,
    ) -> Result<Vec<BuyFeeSegment>, FeePolicyError> {
        validate_fee(protocol_cap)?;
        if outstanding > self.initial_inventory {
            return Err(FeePolicyError::InvalidExposure);
        }
        if gross_tokens == 0 || gross_tokens > self.initial_inventory - outstanding {
            return Err(FeePolicyError::InvalidAmount);
        }
        let end = outstanding
            .checked_add(gross_tokens)
            .ok_or(FeePolicyError::ArithmeticOverflow)?;
        let mut segments = Vec::with_capacity(self.buy_tiers.len());
        for (index, tier) in self.buy_tiers.iter().enumerate() {
            let next_threshold = self
                .buy_tiers
                .get(index + 1)
                .map_or(self.initial_inventory, |next| next.starts_at_outstanding);
            let start = outstanding.max(tier.starts_at_outstanding);
            let segment_end = end.min(next_threshold);
            if start >= segment_end {
                continue;
            }
            segments.push(BuyFeeSegment {
                starts_at_outstanding: start,
                gross_tokens: segment_end - start,
                configured_fee_bps: tier.fee_bps,
                effective_fee_bps: effective_fee(tier.fee_bps, protocol_cap, trader_max)?,
            });
        }
        Ok(segments)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BuyFeeAccumulator {
    principal: u64,
    weighted_fee_numerator: u128,
}

impl BuyFeeAccumulator {
    pub fn record_principal(
        &mut self,
        principal: u64,
        effective_fee_bps: u16,
    ) -> Result<(), FeePolicyError> {
        validate_fee(effective_fee_bps)?;
        if principal == 0 {
            return Err(FeePolicyError::InvalidAmount);
        }
        let next_principal = self
            .principal
            .checked_add(principal)
            .ok_or(FeePolicyError::ArithmeticOverflow)?;
        let fee_numerator = u128::from(principal)
            .checked_mul(u128::from(effective_fee_bps))
            .and_then(|fee| self.weighted_fee_numerator.checked_add(fee))
            .ok_or(FeePolicyError::ArithmeticOverflow)?;
        self.principal = next_principal;
        self.weighted_fee_numerator = fee_numerator;
        Ok(())
    }

    pub fn amounts(&self, gross_budget: u64) -> Result<BuyAmounts, FeePolicyError> {
        let engine_fee = u64::try_from(self.weighted_fee_numerator / 10_000)
            .map_err(|_| FeePolicyError::ArithmeticOverflow)?;
        if self.principal == 0 || engine_fee == 0 {
            return Err(FeePolicyError::BuyNoFill);
        }
        let consumed_gor_input = self
            .principal
            .checked_add(engine_fee)
            .ok_or(FeePolicyError::ArithmeticOverflow)?;
        let refunded_gor_input = gross_budget
            .checked_sub(consumed_gor_input)
            .ok_or(FeePolicyError::InsufficientBudget)?;
        Ok(BuyAmounts {
            principal_gor_spent: self.principal,
            engine_fee,
            consumed_gor_input,
            refunded_gor_input,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiered_buy_splits_inside_one_bin_and_carries_weighted_fees() {
        let policy = InventoryFeePolicy::new(
            1_000,
            10,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: 20,
                    fee_bps: 500,
                },
                BuyFeeTier {
                    starts_at_outstanding: 40,
                    fee_bps: 1_000,
                },
            ],
            2_000,
        )
        .unwrap();
        let bin = BuyBin {
            index: 0,
            original_capacity: 80,
            tokens_remaining: 80,
            gor_locked: 0,
        };
        let request = TieredBuyRequest {
            gor_input: 5_482,
            spendable_token_reserve: 1_000,
            virtual_gor_offset: 100_000,
            principal_gor_reserve: 0,
            protocol_cap_bps: 2_000,
            max_swap_fee_bps: 1_000,
        };
        let plan = policy.plan_buy(&[bin], &request).unwrap();
        assert_eq!(
            plan.tiers
                .iter()
                .map(|fill| (
                    fill.gross_tokens,
                    fill.principal_gor_spent,
                    fill.effective_fee_bps
                ))
                .collect::<Vec<_>>(),
            alloc::vec![(20, 2_041, 10), (20, 2_126, 500), (10, 1_097, 1_000)]
        );
        assert_eq!(
            plan.buy.amounts,
            BuyAmounts {
                principal_gor_spent: 5_264,
                engine_fee: 218,
                consumed_gor_input: 5_482,
                refunded_gor_input: 0
            }
        );
        assert_eq!(plan.buy.gross_tokens, 50);
        assert_eq!(plan.buy.spendable_token_reserve, 950);
        assert_eq!(plan.buy.principal_gor_reserve, 5_264);
        assert_eq!(
            plan.buy.changes,
            alloc::vec![BuyBinChange {
                before: bin,
                after: BuyBin {
                    tokens_remaining: 30,
                    gor_locked: 5_264,
                    ..bin
                }
            }]
        );
        assert_eq!(
            policy.plan_buy(
                &[bin],
                &TieredBuyRequest {
                    max_swap_fee_bps: 10,
                    ..request
                }
            ),
            Err(FeePolicyError::TraderFeeExceeded)
        );
        let at_threshold = policy
            .plan_buy(
                &[bin],
                &TieredBuyRequest {
                    gor_input: 2_043,
                    max_swap_fee_bps: 10,
                    ..request
                },
            )
            .unwrap();
        assert_eq!(at_threshold.buy.gross_tokens, 20);
        assert_eq!(at_threshold.tiers.len(), 1);
        let purchased = plan.buy.changes[0].after;
        let sell = crate::plan_sell(
            &[crate::SellBin {
                index: purchased.index,
                original_capacity: purchased.original_capacity,
                tokens_remaining: purchased.tokens_remaining,
                gor_locked: purchased.gor_locked,
            }],
            50,
            plan.buy.principal_gor_reserve,
            100,
            0,
            policy.effective_sell_fee(2_000, 10).unwrap(),
        )
        .unwrap();
        assert_eq!(sell.gross_gor_payout, 5_264);
        assert_eq!(sell.amounts.engine_fee, 5);
        assert_eq!(sell.amounts.net_gor_output, 5_259);
        assert_eq!(sell.changes[0].after.tokens_remaining, 80);
        assert_eq!(sell.changes[0].after.gor_locked, 0);
        let returned = policy
            .plan_buy(
                &[bin],
                &TieredBuyRequest {
                    gor_input: 2_043,
                    spendable_token_reserve: plan.buy.spendable_token_reserve + sell.net_tokens,
                    principal_gor_reserve: plan.buy.principal_gor_reserve - sell.gross_gor_payout,
                    max_swap_fee_bps: 10,
                    ..request
                },
            )
            .unwrap();
        assert_eq!(returned.buy.gross_tokens, 20);
        assert_eq!(returned.tiers[0].effective_fee_bps, 10);
    }

    #[test]
    fn tiered_buy_supports_eight_capped_tiers_and_retains_last_raw_token() {
        let tiers: Vec<_> = (0..8_u16)
            .map(|index| BuyFeeTier {
                starts_at_outstanding: u64::from(index) * 100,
                fee_bps: (index + 1) * 10,
            })
            .collect();
        let policy = InventoryFeePolicy::new(1_000, 10, &tiers, 2_000).unwrap();
        let bin = BuyBin {
            index: 0,
            original_capacity: 1_000,
            tokens_remaining: 1_000,
            gor_locked: 0,
        };
        let plan = policy
            .plan_buy(
                &[bin],
                &TieredBuyRequest {
                    gor_input: 1_000_000_000,
                    protocol_cap_bps: 30,
                    max_swap_fee_bps: 30,
                    ..request()
                },
            )
            .unwrap();
        assert_eq!(plan.tiers.len(), 8);
        assert_eq!(plan.buy.changes.len(), 1);
        assert_eq!(plan.buy.gross_tokens, 999);
        assert_eq!(plan.buy.spendable_token_reserve, 1);
        assert!(plan.buy.amounts.refunded_gor_input > 0);
        for (index, fill) in plan.tiers.iter().enumerate() {
            assert_eq!(fill.gross_tokens, if index == 7 { 299 } else { 100 });
            assert_eq!(fill.effective_fee_bps, tiers[index].fee_bps.min(30));
            assert_eq!(fill.configured_fee_bps, tiers[index].fee_bps);
        }
    }

    fn request() -> TieredBuyRequest {
        TieredBuyRequest {
            gor_input: 100_000,
            spendable_token_reserve: 1_000,
            virtual_gor_offset: 100_000,
            principal_gor_reserve: 0,
            protocol_cap_bps: 2_000,
            max_swap_fee_bps: 2_000,
        }
    }

    #[test]
    fn tiered_buy_enumerating_reference_matches_small_budget_and_page_ranges() {
        let policy = InventoryFeePolicy::new(
            17,
            10,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: 4,
                    fee_bps: 500,
                },
                BuyFeeTier {
                    starts_at_outstanding: 10,
                    fee_bps: 1_000,
                },
            ],
            2_000,
        )
        .unwrap();
        let mut cases = 0;
        let mut successes = 0;
        for outstanding in [0, 3, 4, 8, 10, 14] {
            let previous = outstanding.min(2);
            let bins = [
                BuyBin {
                    index: 126,
                    original_capacity: 2 + previous,
                    tokens_remaining: 2,
                    gor_locked: if previous == 0 { 0 } else { 7 },
                },
                BuyBin {
                    index: 127,
                    original_capacity: 0,
                    tokens_remaining: 0,
                    gor_locked: 0,
                },
                BuyBin {
                    index: 128,
                    original_capacity: 5,
                    tokens_remaining: 5,
                    gor_locked: 0,
                },
                BuyBin {
                    index: 129,
                    original_capacity: 11,
                    tokens_remaining: 11,
                    gor_locked: 0,
                },
            ];
            for virtual_gor_offset in [7, 1_000] {
                for protocol_cap_bps in [300, 2_000] {
                    for max_swap_fee_bps in [10, 300, 1_000] {
                        for gor_input in 0..=120 {
                            for count in 1..=bins.len() {
                                let request = TieredBuyRequest {
                                    gor_input,
                                    spendable_token_reserve: 17 - outstanding,
                                    virtual_gor_offset,
                                    principal_gor_reserve: outstanding * 13,
                                    protocol_cap_bps,
                                    max_swap_fee_bps,
                                };
                                let actual = policy.plan_buy(&bins[..count], &request);
                                let reference = enumerate_buy(&policy, &bins[..count], &request);
                                assert_eq!(
                                    actual, reference,
                                    "exposure={outstanding}, bins={count}, request={request:?}"
                                );
                                if let Ok(plan) = actual {
                                    successes += 1;
                                    assert_eq!(
                                        plan.tiers
                                            .iter()
                                            .map(|fill| fill.gross_tokens)
                                            .sum::<u64>(),
                                        plan.buy.gross_tokens
                                    );
                                    assert_eq!(
                                        plan.tiers
                                            .iter()
                                            .map(|fill| fill.principal_gor_spent)
                                            .sum::<u64>(),
                                        plan.buy.amounts.principal_gor_spent
                                    );
                                    assert_eq!(
                                        plan.buy.amounts.consumed_gor_input
                                            + plan.buy.amounts.refunded_gor_input,
                                        gor_input
                                    );
                                    assert!(plan.buy.spendable_token_reserve > 0);
                                }
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 34_848);
        assert!(successes > 1_000);
    }

    fn enumerate_buy(
        policy: &InventoryFeePolicy,
        bins: &[BuyBin],
        request: &TieredBuyRequest,
    ) -> Result<TieredBuyPlan, FeePolicyError> {
        let mut reserve = request.spendable_token_reserve;
        let mut principal = request.principal_gor_reserve;
        let mut spent = 0_u64;
        let mut numerator = 0_u128;
        let mut changes = Vec::new();
        let mut tiers: Vec<TierBuyFill> = Vec::new();
        let mut stop = false;
        for bin in bins {
            let mut after = *bin;
            while after.tokens_remaining > 0 && reserve > 1 {
                let exposure = policy.initial_inventory - reserve;
                let tier_index = policy
                    .buy_tiers
                    .iter()
                    .enumerate()
                    .rfind(|(_, tier)| tier.starts_at_outstanding <= exposure)
                    .unwrap()
                    .0;
                let tier = policy.buy_tiers[tier_index];
                let boundary = policy
                    .buy_tiers
                    .get(tier_index + 1)
                    .map_or(policy.initial_inventory, |next| next.starts_at_outstanding);
                let rate = tier.fee_bps.min(request.protocol_cap_bps);
                let mut selected = 0;
                let mut selected_cost = 0;
                for quantity in 1..=after.tokens_remaining.min(reserve - 1) {
                    if quantity > boundary - exposure {
                        break;
                    }
                    let product = (u128::from(request.virtual_gor_offset) + u128::from(principal))
                        * u128::from(quantity);
                    let denominator = u128::from(reserve - quantity);
                    let cost = u64::try_from(
                        product / denominator + u128::from(product % denominator != 0),
                    )
                    .unwrap();
                    let fee = (numerator + u128::from(cost) * u128::from(rate)) / 10_000;
                    if u128::from(spent) + u128::from(cost) + fee > u128::from(request.gor_input) {
                        break;
                    }
                    selected = quantity;
                    selected_cost = cost;
                }
                if selected == 0 {
                    stop = true;
                    break;
                }
                if rate > request.max_swap_fee_bps {
                    return Err(FeePolicyError::TraderFeeExceeded);
                }
                reserve -= selected;
                principal += selected_cost;
                spent += selected_cost;
                numerator += u128::from(selected_cost) * u128::from(rate);
                after.tokens_remaining -= selected;
                after.gor_locked += selected_cost;
                if let Some(fill) = tiers
                    .last_mut()
                    .filter(|fill| usize::from(fill.tier_index) == tier_index)
                {
                    fill.gross_tokens += selected;
                    fill.principal_gor_spent += selected_cost;
                } else {
                    tiers.push(TierBuyFill {
                        tier_index: tier_index as u8,
                        gross_tokens: selected,
                        principal_gor_spent: selected_cost,
                        configured_fee_bps: tier.fee_bps,
                        effective_fee_bps: rate,
                    });
                }
                if after.tokens_remaining > 0 && policy.initial_inventory - reserve < boundary {
                    stop = true;
                    break;
                }
            }
            if after != *bin {
                changes.push(BuyBinChange {
                    before: *bin,
                    after,
                });
            }
            if stop || reserve <= 1 {
                break;
            }
        }
        let fee = (numerator / 10_000) as u64;
        if spent == 0 || fee == 0 {
            return Err(FeePolicyError::BuyNoFill);
        }
        let next_active_bin = changes.last().unwrap().after.index;
        Ok(TieredBuyPlan {
            buy: BuyPlan {
                gross_tokens: request.spendable_token_reserve - reserve,
                amounts: BuyAmounts {
                    principal_gor_spent: spent,
                    engine_fee: fee,
                    consumed_gor_input: spent + fee,
                    refunded_gor_input: request.gor_input - spent - fee,
                },
                spendable_token_reserve: reserve,
                principal_gor_reserve: principal,
                changes,
                next_active_bin,
            },
            tiers,
        })
    }

    #[test]
    fn tiered_buy_carries_fee_dust_across_bins_and_refunds_page_limited_input() {
        let policy = InventoryFeePolicy::new(
            100_000,
            10,
            &[BuyFeeTier {
                starts_at_outstanding: 0,
                fee_bps: 10,
            }],
            2_000,
        )
        .unwrap();
        let bins = [
            BuyBin {
                index: 127,
                original_capacity: 500,
                tokens_remaining: 500,
                gor_locked: 0,
            },
            BuyBin {
                index: 128,
                original_capacity: 500,
                tokens_remaining: 500,
                gor_locked: 0,
            },
        ];
        let request = TieredBuyRequest {
            gor_input: 2_000,
            spendable_token_reserve: 100_000,
            virtual_gor_offset: 100_000,
            ..request()
        };
        assert_eq!(
            policy.plan_buy(&bins[..1], &request),
            Err(FeePolicyError::BuyNoFill)
        );
        let plan = policy.plan_buy(&bins, &request).unwrap();
        assert_eq!(
            plan.buy.amounts,
            BuyAmounts {
                principal_gor_spent: 1_011,
                engine_fee: 1,
                consumed_gor_input: 1_012,
                refunded_gor_input: 988
            }
        );
        assert_eq!(plan.buy.gross_tokens, 1_000);
        assert_eq!(plan.buy.next_active_bin, 128);
        assert_eq!(plan.buy.changes.len(), 2);
        assert_eq!(plan.tiers.len(), 1);
        assert_eq!(plan.tiers[0].principal_gor_spent, 1_011);
    }

    #[test]
    fn tiered_buy_rejects_invalid_unused_bins_and_exposure() {
        let policy = InventoryFeePolicy::new(
            1_000,
            10,
            &[BuyFeeTier {
                starts_at_outstanding: 0,
                fee_bps: 10,
            }],
            2_000,
        )
        .unwrap();
        let first = BuyBin {
            index: 0,
            original_capacity: 80,
            tokens_remaining: 80,
            gor_locked: 0,
        };
        for bad in [
            BuyBin { index: 2, ..first },
            BuyBin {
                index: TOTAL_BINS,
                ..first
            },
            BuyBin {
                index: 1,
                tokens_remaining: 81,
                ..first
            },
            BuyBin {
                index: 1,
                gor_locked: 1,
                ..first
            },
            BuyBin {
                index: 1,
                tokens_remaining: 79,
                gor_locked: 1,
                ..first
            },
        ] {
            assert!(policy
                .plan_buy(
                    &[first, bad],
                    &TieredBuyRequest {
                        gor_input: 1,
                        ..request()
                    }
                )
                .is_err());
        }
        assert_eq!(
            policy.plan_buy(&alloc::vec![first; usize::from(TOTAL_BINS) + 1], &request()),
            Err(FeePolicyError::Math(MathError::InvalidBinIndex))
        );
        assert_eq!(
            policy.plan_buy(
                &[first],
                &TieredBuyRequest {
                    spendable_token_reserve: 1_001,
                    ..request()
                }
            ),
            Err(FeePolicyError::InvalidExposure)
        );
        let purchased = BuyBin {
            tokens_remaining: 79,
            gor_locked: 1,
            ..first
        };
        assert_eq!(
            policy.plan_buy(&[purchased], &request()),
            Err(FeePolicyError::InvalidExposure)
        );
        assert_eq!(
            policy.plan_buy(
                &[purchased],
                &TieredBuyRequest {
                    spendable_token_reserve: 999,
                    ..request()
                }
            ),
            Err(FeePolicyError::InvalidExposure)
        );
        assert_eq!(
            policy.plan_buy(&[], &request()),
            Err(FeePolicyError::BuyNoFill)
        );
        assert_eq!(
            policy.plan_buy(
                &[first],
                &TieredBuyRequest {
                    virtual_gor_offset: 0,
                    ..request()
                }
            ),
            Err(FeePolicyError::InvalidAmount)
        );
        assert_eq!(
            policy.plan_buy(
                &[first],
                &TieredBuyRequest {
                    protocol_cap_bps: 0,
                    ..request()
                }
            ),
            Err(FeePolicyError::InvalidFee)
        );
    }

    #[test]
    fn tiered_buy_handles_large_search_probes_and_rejects_live_reserve_overflow() {
        let policy = InventoryFeePolicy::new(
            u64::MAX,
            10,
            &[BuyFeeTier {
                starts_at_outstanding: 0,
                fee_bps: 10,
            }],
            2_000,
        )
        .unwrap();
        let bin = BuyBin {
            index: 0,
            original_capacity: u64::MAX,
            tokens_remaining: u64::MAX,
            gor_locked: 0,
        };
        let request = TieredBuyRequest {
            gor_input: 1_001,
            spendable_token_reserve: u64::MAX,
            virtual_gor_offset: u64::MAX,
            ..request()
        };
        let plan = policy.plan_buy(&[bin], &request).unwrap();
        assert_eq!(plan.buy.gross_tokens, 999);
        assert_eq!(plan.buy.amounts.principal_gor_spent, 1_000);
        assert_eq!(plan.buy.amounts.engine_fee, 1);
        assert_eq!(plan.buy.amounts.refunded_gor_input, 0);
        assert_eq!(
            policy.plan_buy(
                &[bin],
                &TieredBuyRequest {
                    gor_input: 10_000,
                    principal_gor_reserve: u64::MAX - 1,
                    spendable_token_reserve: u64::MAX - 1,
                    ..request
                }
            ),
            Err(FeePolicyError::ArithmeticOverflow)
        );
        let small = InventoryFeePolicy::new(
            2,
            10,
            &[BuyFeeTier {
                starts_at_outstanding: 0,
                fee_bps: 10,
            }],
            2_000,
        )
        .unwrap();
        let plan = small
            .plan_buy(
                &[bin],
                &TieredBuyRequest {
                    gor_input: u64::MAX,
                    spendable_token_reserve: 2,
                    virtual_gor_offset: 1_000,
                    principal_gor_reserve: 0,
                    ..request
                },
            )
            .unwrap();
        assert_eq!(plan.buy.gross_tokens, 1);
        assert_eq!(plan.buy.spendable_token_reserve, 1);
    }

    fn policy() -> InventoryFeePolicy {
        InventoryFeePolicy::new(
            1_000_000,
            10,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: 200_000,
                    fee_bps: 500,
                },
                BuyFeeTier {
                    starts_at_outstanding: 400_000,
                    fee_bps: 1_000,
                },
            ],
            2_000,
        )
        .unwrap()
    }

    #[test]
    fn fee_policy_splits_crossings_and_steps_down_when_inventory_returns() {
        let policy = policy();
        let segments = policy.buy_segments(190_000, 260_000, 2_000, 1_000).unwrap();
        assert_eq!(
            segments
                .iter()
                .map(|segment| (segment.gross_tokens, segment.effective_fee_bps))
                .collect::<Vec<_>>(),
            alloc::vec![(10_000, 10), (200_000, 500), (50_000, 1_000)]
        );
        assert_eq!(
            policy.buy_segments(400_000, 1, 2_000, 1_000).unwrap()[0].effective_fee_bps,
            1_000
        );
        assert_eq!(
            policy.buy_segments(199_999, 1, 2_000, 10).unwrap()[0].effective_fee_bps,
            10
        );
        assert_eq!(
            policy.buy_segments(200_000, 1, 2_000, 500).unwrap()[0].effective_fee_bps,
            500
        );
        assert_eq!(policy.effective_sell_fee(2_000, 10), Ok(10));
    }

    #[test]
    fn fee_policy_caps_each_consumed_tier_and_rejects_trader_limit_bypass() {
        let policy = policy();
        assert_eq!(
            policy.buy_segments(190_000, 60_000, 2_000, 10),
            Err(FeePolicyError::TraderFeeExceeded)
        );
        let capped = policy.buy_segments(190_000, 260_000, 300, 300).unwrap();
        assert_eq!(
            capped
                .iter()
                .map(|segment| segment.effective_fee_bps)
                .collect::<Vec<_>>(),
            alloc::vec![10, 300, 300]
        );
        assert_eq!(
            policy.buy_segments(400_000, 1, 2_000, 999),
            Err(FeePolicyError::TraderFeeExceeded)
        );
        assert_eq!(
            policy.buy_segments(400_000, 1, 2_000, 1_000).unwrap()[0].configured_fee_bps,
            1_000
        );
    }

    #[test]
    fn fee_policy_accumulates_fractional_fees_across_bin_and_tier_boundaries() {
        let mut fees = BuyFeeAccumulator::default();
        fees.record_principal(500, 10).unwrap();
        fees.record_principal(5, 1_000).unwrap();
        assert_eq!(
            fees.amounts(510),
            Ok(BuyAmounts {
                principal_gor_spent: 505,
                engine_fee: 1,
                consumed_gor_input: 506,
                refunded_gor_input: 4
            })
        );
        assert_eq!(fees.amounts(505), Err(FeePolicyError::InsufficientBudget));
        let mut whole = BuyFeeAccumulator::default();
        whole.record_principal(10_001, 500).unwrap();
        let mut split = BuyFeeAccumulator::default();
        for principal in [1, 10, 90, 900, 9_000] {
            split.record_principal(principal, 500).unwrap();
        }
        assert_eq!(split, whole);
    }

    #[test]
    fn fee_policy_validates_all_fee_values_and_schedule_bounds() {
        for fee in 0..=2_010_u16 {
            let tiers = [BuyFeeTier {
                starts_at_outstanding: 0,
                fee_bps: fee,
            }];
            let valid = (10..=2_000).contains(&fee) && fee.is_multiple_of(10);
            assert_eq!(
                InventoryFeePolicy::new(100, 10, &tiers, 2_000).is_ok(),
                valid
            );
            assert_eq!(
                InventoryFeePolicy::new(
                    100,
                    fee,
                    &[BuyFeeTier {
                        starts_at_outstanding: 0,
                        fee_bps: 10
                    }],
                    2_000
                )
                .is_ok(),
                valid
            );
        }
        let first = BuyFeeTier {
            starts_at_outstanding: 0,
            fee_bps: 10,
        };
        assert_eq!(
            InventoryFeePolicy::new(0, 10, &[first], 2_000),
            Err(FeePolicyError::InvalidInventory)
        );
        assert_eq!(
            InventoryFeePolicy::new(100, 10, &[], 2_000),
            Err(FeePolicyError::InvalidTierCount)
        );
        assert_eq!(
            InventoryFeePolicy::new(100, 10, &[first; 9], 2_000),
            Err(FeePolicyError::InvalidTierCount)
        );
        for threshold in [0, 100, u64::MAX] {
            assert_eq!(
                InventoryFeePolicy::new(
                    100,
                    10,
                    &[
                        first,
                        BuyFeeTier {
                            starts_at_outstanding: threshold,
                            fee_bps: 500
                        }
                    ],
                    2_000
                ),
                Err(FeePolicyError::InvalidThreshold)
            );
        }
        assert_eq!(
            InventoryFeePolicy::new(
                100,
                10,
                &[BuyFeeTier {
                    starts_at_outstanding: 1,
                    fee_bps: 10
                }],
                2_000
            ),
            Err(FeePolicyError::InvalidThreshold)
        );
        assert_eq!(
            InventoryFeePolicy::new(
                100,
                10,
                &[
                    BuyFeeTier {
                        fee_bps: 500,
                        ..first
                    },
                    BuyFeeTier {
                        starts_at_outstanding: 20,
                        fee_bps: 10
                    }
                ],
                2_000
            ),
            Err(FeePolicyError::InvalidFee)
        );
        assert_eq!(
            InventoryFeePolicy::new(
                100,
                10,
                &[BuyFeeTier {
                    fee_bps: 500,
                    ..first
                }],
                100
            ),
            Err(FeePolicyError::FeeExceedsProtocolCap)
        );
        assert_eq!(
            InventoryFeePolicy::new(100, 500, &[first], 100),
            Err(FeePolicyError::FeeExceedsProtocolCap)
        );
        for cap in [0, 9, 11, 2_001, u16::MAX] {
            assert_eq!(
                InventoryFeePolicy::new(100, 10, &[first], cap),
                Err(FeePolicyError::InvalidFee)
            );
            assert_eq!(
                policy().buy_segments(0, 1, cap, 2_000),
                Err(FeePolicyError::InvalidFee)
            );
            assert_eq!(
                policy().effective_sell_fee(cap, 2_000),
                Err(FeePolicyError::InvalidFee)
            );
        }
        let tiers: Vec<_> = (0..8_u64)
            .map(|index| BuyFeeTier {
                starts_at_outstanding: index * 10,
                fee_bps: 10,
            })
            .collect();
        let maximum = InventoryFeePolicy::new(80, 10, &tiers, 2_000).unwrap();
        assert_eq!(maximum.buy_tiers(), tiers);
        assert_eq!(maximum.buy_segments(0, 80, 2_000, 10).unwrap().len(), 8);
    }

    #[test]
    fn fee_policy_exhaustively_partitions_selected_tokens_without_gaps() {
        let policy = InventoryFeePolicy::new(
            64,
            50,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: 16,
                    fee_bps: 500,
                },
                BuyFeeTier {
                    starts_at_outstanding: 32,
                    fee_bps: 1_000,
                },
            ],
            2_000,
        )
        .unwrap();
        for outstanding in 0..64 {
            for amount in 1..=64 - outstanding {
                let segments = policy
                    .buy_segments(outstanding, amount, 2_000, 1_000)
                    .unwrap();
                let mut cursor = outstanding;
                for segment in &segments {
                    assert_eq!(segment.starts_at_outstanding, cursor);
                    assert!(segment.gross_tokens > 0);
                    for exposure in cursor..cursor + segment.gross_tokens {
                        let expected = if exposure < 16 {
                            10
                        } else if exposure < 32 {
                            500
                        } else {
                            1_000
                        };
                        assert_eq!(segment.effective_fee_bps, expected);
                    }
                    cursor += segment.gross_tokens;
                }
                assert_eq!(cursor, outstanding + amount);
                assert!(segments.len() <= MAX_BUY_FEE_TIERS);
            }
        }
        assert_eq!(policy.effective_sell_fee(20, 20), Ok(20));
        assert_eq!(
            policy.effective_sell_fee(2_000, 49),
            Err(FeePolicyError::TraderFeeExceeded)
        );
        assert_eq!(policy.sell_fee_bps(), 50);
        assert_eq!(policy.initial_inventory(), 64);
        assert_eq!(
            policy.buy_segments(65, 1, 2_000, 2_000),
            Err(FeePolicyError::InvalidExposure)
        );
        assert_eq!(
            policy.buy_segments(0, 0, 2_000, 2_000),
            Err(FeePolicyError::InvalidAmount)
        );
        assert_eq!(
            policy.buy_segments(63, 2, 2_000, 2_000),
            Err(FeePolicyError::InvalidAmount)
        );
        assert_eq!(
            policy.buy_segments(64, 1, 2_000, 2_000),
            Err(FeePolicyError::InvalidAmount)
        );
        let maximum = InventoryFeePolicy::new(
            u64::MAX,
            10,
            &[
                BuyFeeTier {
                    starts_at_outstanding: 0,
                    fee_bps: 10,
                },
                BuyFeeTier {
                    starts_at_outstanding: u64::MAX - 1,
                    fee_bps: 20,
                },
            ],
            2_000,
        )
        .unwrap();
        assert_eq!(
            maximum.buy_segments(u64::MAX - 1, 1, 2_000, 20).unwrap()[0].gross_tokens,
            1
        );
        assert_eq!(
            maximum.buy_segments(1, u64::MAX, 2_000, 20),
            Err(FeePolicyError::InvalidAmount)
        );
    }

    #[test]
    fn fee_policy_accumulator_rejects_dust_overflow_and_preserves_state_on_error() {
        let mut fees = BuyFeeAccumulator::default();
        assert_eq!(fees.amounts(0), Err(FeePolicyError::BuyNoFill));
        for invalid in [0, 1, 11, 2_001, u16::MAX] {
            assert_eq!(
                fees.record_principal(1, invalid),
                Err(FeePolicyError::InvalidFee)
            );
            assert_eq!(fees, BuyFeeAccumulator::default());
        }
        assert_eq!(
            fees.record_principal(0, 10),
            Err(FeePolicyError::InvalidAmount)
        );
        fees.record_principal(999, 10).unwrap();
        assert_eq!(fees.amounts(1_000), Err(FeePolicyError::BuyNoFill));
        fees.record_principal(1, 10).unwrap();
        assert_eq!(fees.amounts(1_001).unwrap().engine_fee, 1);
        assert_eq!(fees.amounts(1_000), Err(FeePolicyError::InsufficientBudget));
        let mut maximum = BuyFeeAccumulator::default();
        maximum.record_principal(u64::MAX, 2_000).unwrap();
        let before = maximum;
        assert_eq!(
            maximum.record_principal(1, 10),
            Err(FeePolicyError::ArithmeticOverflow)
        );
        assert_eq!(maximum, before);
        assert_eq!(
            maximum.amounts(u64::MAX),
            Err(FeePolicyError::ArithmeticOverflow)
        );
    }
}
