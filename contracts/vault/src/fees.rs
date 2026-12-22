//! Fees, all paid in new shares to the fee receiver: no USDC leaves.
//!
//! Management (a yearly rate on the assets) and performance (a rate on the
//! gain above the high-water mark) are taken when a valuation is settled,
//! rounded down: never above the rate. Entry, exit and haircut are a part of
//! the shares of an operation, rounded up: what the requests of a settlement
//! are charged one by one is never less than what the settlement charged.

use soroban_sdk::{contracttype, Env};
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};
use stellar_tokens::fungible::total_supply::{total_supply, TotalSupply};

use crate::{
    accounting::{Price, PPS_SCALE},
    events::FeeTaken,
    storage,
};

pub const BPS: i128 = 10_000;
pub const YEAR: i128 = 365 * 86_400;

/// Basis points.
#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FeeRates {
    /// A year, on the assets.
    pub management: u32,
    /// On the gain above the high-water mark.
    pub performance: u32,
    /// On the shares of a deposit.
    pub entry: u32,
    /// On the shares of a redemption. Can only decrease once deployed.
    pub exit: u32,
    /// On the shares of a synchronous redemption, left to the other holders.
    pub haircut: u32,
}

pub const MAX_FEE_RATES: FeeRates = FeeRates {
    management: 500,
    performance: 3_000,
    entry: 200,
    exit: 200,
    haircut: 200,
};

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeeKind {
    Management,
    Performance,
    Entry,
    Exit,
}

impl FeeRates {
    pub fn within_caps(&self) -> bool {
        self.management <= MAX_FEE_RATES.management
            && self.performance <= MAX_FEE_RATES.performance
            && self.entry <= MAX_FEE_RATES.entry
            && self.exit <= MAX_FEE_RATES.exit
            && self.haircut <= MAX_FEE_RATES.haircut
    }
}

/// The part of `shares` a rate takes, rounded up.
pub fn part_of(e: &Env, shares: i128, bps: u32) -> i128 {
    mul_div_with_rounding(e, shares, bps as i128, BPS, Rounding::Ceil)
}

/// The smallest gross amount that leaves at least `net` after the rate.
pub fn gross_of(e: &Env, net: i128, bps: u32) -> i128 {
    mul_div_with_rounding(e, net, BPS, BPS - bps as i128, Rounding::Ceil)
}

/// Mints fee shares to the fee receiver.
pub fn mint(e: &Env, kind: FeeKind, shares: i128, bps: u32) {
    if shares == 0 {
        return;
    }
    let receiver = storage::fee_receiver(e);
    TotalSupply::mint(e, &receiver, shares);
    FeeTaken {
        receiver,
        kind,
        shares,
        bps,
    }
    .publish(e);
}

/// Management and performance fees, in assets, for the valuation `now` that
/// follows `previous` after `elapsed` seconds.
pub fn accrued(
    e: &Env,
    rates: &FeeRates,
    now: Price,
    previous: i128,
    elapsed: u64,
    high_water_mark: i128,
) -> (i128, i128) {
    let floor = |x, y, d| mul_div_with_rounding(e, x, y, d, Rounding::Floor);
    let average = (now.assets + previous) / 2;
    let yearly = floor(average, rates.management as i128, BPS);
    let management = floor(yearly, elapsed as i128, YEAR).min(now.assets);
    // the gain is measured after the management fee
    let left = Price {
        assets: now.assets - management,
        supply: now.supply,
    };
    let gain = (left.per_share(e) - high_water_mark).max(0);
    let profit = floor(gain, now.supply, PPS_SCALE);
    let performance = floor(profit, rates.performance as i128, BPS).min(left.assets);
    (management, performance)
}

/// Takes the management and performance fees on the valuation just stored and
/// raises the high-water mark. The mark follows the price even with every
/// rate at 0, so a rate set later never charges a gain made before it.
pub fn take(e: &Env, previous: i128) {
    let rates = storage::fee_rates(e);
    let now = e.ledger().timestamp();
    let price = Price::stored(e);
    let mark = storage::high_water_mark(e);
    let elapsed = now.saturating_sub(storage::fees_since(e));
    let (management, performance) = accrued(e, &rates, price, previous, elapsed, mark);
    // The new shares are worth the fee once minted: priced on what is left.
    let left = Price {
        assets: price.assets - management - performance,
        supply: price.supply,
    };
    let m = left.to_shares(e, management, Rounding::Floor);
    let p = left.to_shares(e, performance, Rounding::Floor);
    mint(e, FeeKind::Management, m, rates.management);
    mint(e, FeeKind::Performance, p, rates.performance);
    if total_supply(e) > 0 {
        let pps = Price::stored(e).per_share(e);
        if pps > mark {
            storage::set_high_water_mark(e, pps);
        }
    }
    storage::set_fees_since(e, now);
}
