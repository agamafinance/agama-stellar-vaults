//! The share math on its own: exhaustive on a small domain, and by proptest up
//! to 10^30, where the products need the I256 path the prover does not model.
//! Local counterparts of the Sunbeam rules (`certora/specs/vault.rs`).
extern crate std;

use proptest::prelude::*;
use soroban_sdk::{testutils::EnvTestConfig, Env};
use std::vec::Vec;
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};

use crate::{
    accounting::{Price, PPS_SCALE},
    fees::{self, BPS, YEAR},
    settlement::compliant,
    storage::SettleData,
    FeeRates, Guardrails, MAX_FEE_RATES,
};

const MAX: i128 = 1_000_000_000_000_000_000_000_000_000_000; // 10^30

fn env() -> Env {
    Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    })
}

fn check_price(e: &Env, p: Price, a: i128) {
    let lo = p.to_shares(e, a, Rounding::Floor);
    let hi = p.to_shares(e, a, Rounding::Ceil);
    assert!(lo <= hi && hi - lo <= 1);
    let alo = p.to_assets(e, a, Rounding::Floor);
    let ahi = p.to_assets(e, a, Rounding::Ceil);
    assert!(alo <= ahi && ahi - alo <= 1);
    assert!(p.to_assets(e, lo, Rounding::Floor) <= a);
    assert!(p.to_shares(e, alo, Rounding::Floor) <= a);
    // a deposit is never worth more than it paid, and never impairs
    let after = Price {
        assets: p.assets + a,
        supply: p.supply + lo,
    };
    if after.supply <= MAX {
        assert!(after.to_assets(e, lo, Rounding::Floor) <= a);
        assert!(p.impaired() || !after.impaired());
    }
    // a redemption never pays more than there is
    if a <= p.supply {
        assert!(alo <= p.assets);
    }
}

/// A settlement split between requests: what they are owed one by one never
/// exceeds what the settlement minted or reserved.
fn check_split(e: &Env, total_assets: i128, total_supply: i128, fee_bps: u32, parts: &[i128]) {
    let data = SettleData {
        total_assets,
        total_supply,
        assets: 0,
        shares: 0,
        fee_bps,
        settled_at: 0,
    };
    let sum: i128 = parts.iter().sum();
    let n = parts.len() as i128;
    let shares: i128 = parts.iter().map(|a| data.shares_for(e, *a)).sum();
    let minted = data.shares_for(e, sum);
    assert!(shares <= minted, "{shares} > {minted}");
    assert!(minted - shares <= 2 * n);
    if sum <= total_supply {
        let assets: i128 = parts.iter().map(|s| data.assets_for(e, *s)).sum();
        let reserved = data.assets_for(e, sum);
        assert!(assets <= reserved, "{assets} > {reserved}");
        assert!(reserved <= total_assets);
    }
}

#[test]
fn exhaustive_small_domain() {
    let e = env();
    for assets in 0..=16 {
        for supply in 0..=16 {
            for a in 0..=32 {
                check_price(&e, Price { assets, supply }, a);
            }
            for fee in [0, 1, 200] {
                for x in 0..=6 {
                    for y in 0..=6 {
                        check_split(&e, assets, supply, fee, &[x, y, x]);
                    }
                }
            }
        }
    }
}

#[test]
fn mul_div_rounding_exact_small_domain() {
    let e = env();
    for x in 0..=60i128 {
        for y in 0..=60i128 {
            for d in 1..=60i128 {
                let f = mul_div_with_rounding(&e, x, y, d, Rounding::Floor);
                let c = mul_div_with_rounding(&e, x, y, d, Rounding::Ceil);
                assert!(f * d <= x * y && x * y < (f + 1) * d);
                assert!(c * d >= x * y && x * y > (c - 1) * d);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4_000))]

    #[test]
    fn prop_price(assets in 0..=MAX, supply in 0..=MAX, a in 0..=MAX) {
        check_price(&env(), Price { assets, supply }, a);
    }

    #[test]
    fn prop_split(
        total in 0i128..=1_000_000_000_000_000_000,
        price_bp in 100i128..=1_000_000,
        fee in 0u32..=200,
        parts in proptest::collection::vec(0i128..=10_000_000_000_000_000, 1..12),
    ) {
        check_split(&env(), total, total * 10_000 / price_bp, fee, &parts);
    }

    /// The fee taken from a gross amount leaves at least the net asked for,
    /// and the gross is the smallest that does (within a unit).
    #[test]
    fn prop_gross(net in 0i128..=1_000_000_000_000_000_000, bps in 0u32..=200) {
        let e = env();
        let gross = fees::gross_of(&e, net, bps);
        prop_assert!(gross - fees::part_of(&e, gross, bps) >= net);
        if gross > 0 {
            let less = gross - 1;
            prop_assert!(less - fees::part_of(&e, less, bps) <= net);
        }
        prop_assert!(fees::part_of(&e, net, bps) * BPS < net * bps as i128 + BPS);
    }

    /// Management and performance never exceed their rates, nor the assets.
    #[test]
    fn prop_fee_caps(
        assets in 0i128..=1_000_000_000_000_000_000,
        previous in 0i128..=1_000_000_000_000_000_000,
        supply in 0i128..=1_000_000_000_000_000_000,
        elapsed in 0u64..=4 * YEAR as u64,
        mark in 0i128..=10 * PPS_SCALE,
        m in 0u32..=500, p in 0u32..=3_000,
    ) {
        let e = env();
        let rates = FeeRates { management: m, performance: p, ..FeeRates::default() };
        prop_assert!(rates.within_caps() && MAX_FEE_RATES.within_caps());
        let now = Price { assets, supply };
        let (mf, pf) = fees::accrued(&e, &rates, now, previous, elapsed, mark);
        prop_assert!(mf >= 0 && pf >= 0 && mf + pf <= assets);
        let average = (assets + previous) / 2;
        let cap = mul_div_with_rounding(&e, average * m as i128, elapsed as i128, BPS * YEAR, Rounding::Floor);
        prop_assert!(mf <= cap);
        if now.per_share(&e) <= mark { prop_assert_eq!(pf, 0); }
        // at most the rate on the assets above what the mark gives the supply
        let base = mul_div_with_rounding(&e, supply, mark, PPS_SCALE, Rounding::Floor);
        let gain = (assets + 1 - base).max(0);
        prop_assert!(pf <= gain * p as i128 / BPS + 1);
    }

    /// The bounds are exact, and widen with time.
    #[test]
    fn prop_guardrails(
        current in 1i128..=100 * PPS_SCALE,
        change_ppm in -900_000i128..=2_000_000,
        elapsed in 1u64..=2 * YEAR as u64,
        upper in 0u32..=100_000,
        lower in -10_000i32..=0,
    ) {
        let next = current + current * change_ppm / 1_000_000;
        let g = Guardrails { upper_rate: upper, lower_rate: lower };
        let ok = compliant(&g, current, next, elapsed);
        // (next - current) / current * YEAR / elapsed, in bps
        let yearly = (next - current) * BPS * YEAR;
        let unit = current * elapsed as i128;
        prop_assert_eq!(ok, yearly <= unit * upper as i128 && yearly >= unit * lower as i128);
        if ok { prop_assert!(compliant(&g, current, next, elapsed + 1)); }
        prop_assert!(compliant(&g, current, current, 0));
        if next != current { prop_assert!(!compliant(&g, current, next, 0)); }
        if next < current {
            let strict = Guardrails { lower_rate: 0, ..g };
            prop_assert!(!compliant(&strict, current, next, elapsed));
        }
    }
}

#[test]
fn split_of_many_equal_dust_requests() {
    let e = env();
    let parts: Vec<i128> = (0..1_000).map(|_| 1).collect();
    check_split(&e, 1_234_567, 1_000_000, 200, &parts);
    check_split(&e, 999_999, 1_000_000, 0, &parts);
}
