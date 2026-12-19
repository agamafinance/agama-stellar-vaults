//! Local counterparts of the Sunbeam vault rules (`certora/specs/vault.rs`):
//! exhaustive checks on a small domain plus proptests up to 10^30 on the real
//! `Snapshot` / `mul_div_with_rounding` (I256 fallback included), and
//! proptests of the queue rules on the real contract.
extern crate std;

use proptest::prelude::*;
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token::{StellarAssetClient, TokenClient},
    Address, Env, String, I256,
};
use std::vec::Vec;
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};

use crate::accounting::{impaired, Snapshot};
use crate::queue::{MAX_CANCEL_DELAY_LEDGERS, MIN_REQUEST_ASSETS};
use crate::test::{MockEngine, MockEngineClient};
use crate::{AgamaVaultContract, AgamaVaultContractClient, VaultError};

const MAX: i128 = 1_000_000_000_000_000_000_000_000_000_000; // 10^30
const USDC: i128 = 10_000_000;

fn env() -> Env {
    Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    })
}

fn snap(liquid: i128, deployed: i128, supply: i128) -> Snapshot {
    Snapshot {
        liquid,
        deployed,
        supply,
        held: 0,
    }
}

/// Every Snapshot property of the Sunbeam rules on one state and one amount.
fn check_all(e: &Env, s: &Snapshot, a: i128) {
    let sh_lo = s.to_shares(e, a, Rounding::Floor);
    let sh_hi = s.to_shares(e, a, Rounding::Ceil);
    assert!(sh_lo <= sh_hi && sh_hi - sh_lo <= 1, "to_shares rounding");
    let as_lo = s.to_assets(e, a, Rounding::Floor);
    let as_hi = s.to_assets(e, a, Rounding::Ceil);
    assert!(as_lo <= as_hi && as_hi - as_lo <= 1, "to_assets rounding");

    // round trips, same state
    assert!(
        s.to_assets(e, sh_lo, Rounding::Floor) <= a,
        "assets round trip"
    );
    assert!(
        s.to_shares(e, as_lo, Rounding::Floor) <= a,
        "shares round trip"
    );
    // withdraw burns at least the fair (floor) number of shares
    assert!(sh_hi >= sh_lo);

    if !s.impaired() && a > 0 {
        // deposit(a) then redeem(shares)
        if sh_lo > 0 {
            let after = snap(s.liquid + a, s.deployed, s.supply + sh_lo);
            let out = after.to_assets(e, sh_lo, Rounding::Floor);
            assert!(out <= a, "deposit->redeem profit: {a} in, {out} out");
            assert!(!after.impaired(), "deposit impaired the vault");
        }
        // mint(a shares) then redeem(a shares); past 10^30 the deposit itself
        // would not fit (Sunbeam assumes every amount <= 10^30)
        let paid = s.to_assets(e, a, Rounding::Ceil);
        if paid <= MAX {
            let after = snap(s.liquid + paid, s.deployed, s.supply + a);
            let out = after.to_assets(e, a, Rounding::Floor);
            assert!(out <= paid, "mint->redeem profit: {paid} paid, {out} out");
        }
    }
}

fn wide(e: &Env, x: i128) -> I256 {
    I256::from_i128(e, x)
}

/// One queue step as `process` prices it: `min(value now, quote)`, and the
/// remaining holders' share price never falls.
fn check_queue_step(e: &Env, total: i128, supply: i128, shares: i128, quote: i128) {
    if shares <= 0 || shares > supply || impaired(supply, total) {
        return;
    }
    let worth = mul_div_with_rounding(e, shares, total + 1, supply + 1, Rounding::Floor);
    let paid = worth.min(quote);
    assert!(paid <= quote && paid <= worth);
    // (total - paid + 1) / (supply - shares + 1) >= (total + 1) / (supply + 1),
    // cross-multiplied in 256 bits.
    let after = wide(e, total - paid + 1).mul(&wide(e, supply + 1));
    let before = wide(e, total + 1).mul(&wide(e, supply - shares + 1));
    assert!(after >= before, "processing lowered the share price");
}

#[test]
fn exhaustive_small_domain() {
    let e = env();
    for liquid in 0..=12 {
        for deployed in 0..=6 {
            for supply in 0..=18 {
                let s = snap(liquid, deployed, supply);
                for a in 0..=40 {
                    check_all(&e, &s, a);
                    check_queue_step(&e, liquid + deployed, supply, a, a / 2);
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

#[test]
fn impaired_monotonic_exhaustive() {
    for supply in 0..=300i128 {
        for t1 in 0..=5i128 {
            for t2 in t1..=5i128 {
                if impaired(supply, t2) {
                    assert!(impaired(supply, t1));
                }
                if impaired(supply, t1) {
                    assert!(impaired(supply + 1, t1));
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn prop_snapshot_large(liquid in 0..=MAX, deployed in 0..=MAX, supply in 0..=MAX, a in 0..=MAX, q in 0..=MAX) {
        let e = env();
        check_all(&e, &snap(liquid, deployed, supply), a);
        check_queue_step(&e, liquid + deployed, supply, a.min(supply), q);
    }

    /// Realistic magnitudes: up to 10^18 stroops (10^11 USDC); share price
    /// between 0.01 and 100 (`supply` derived from `total`).
    #[test]
    fn prop_snapshot_realistic(total in 0i128..=1_000_000_000_000_000_000, price_bp in 100i128..=1_000_000, liq_pct in 0i128..=100, a in 0i128..=1_000_000_000_000_000_000) {
        let e = env();
        let liquid = total * liq_pct / 100;
        let supply = total * 10_000 / price_bp;
        check_all(&e, &snap(liquid, total - liquid, supply), a);
    }

    #[test]
    fn prop_mul_div_exact(x in 0i128..=1_000_000_000_000_000_000, y in 0i128..=1_000_000_000_000_000_000, d in 1i128..=1_000_000_000_000_000_000) {
        let e = env();
        let f = mul_div_with_rounding(&e, x, y, d, Rounding::Floor);
        let c = mul_div_with_rounding(&e, x, y, d, Rounding::Ceil);
        // x*y <= 10^36 fits i128: exact check
        prop_assert!(f * d <= x * y && x * y < (f + 1) * d);
        prop_assert!(c * d >= x * y && x * y > (c - 1) * d);
    }

    #[test]
    fn prop_impaired_monotonic(s1 in 0..=MAX, s2 in 0..=MAX, t1 in 0..=MAX, t2 in 0..=MAX) {
        let (s1, s2) = (s1.min(s2), s1.max(s2));
        let (t1, t2) = (t1.min(t2), t1.max(t2));
        if impaired(s1, t2) { prop_assert!(impaired(s2, t1)); }
    }
}

// ---------------------------------------------------------------- queue, on the contract

struct W<'a> {
    e: Env,
    usdc: TokenClient<'a>,
    mint: StellarAssetClient<'a>,
    vault: AgamaVaultContractClient<'a>,
    engine: MockEngineClient<'a>,
}

fn world<'a>() -> W<'a> {
    let e = env();
    e.mock_all_auths();
    e.cost_estimate().budget().reset_unlimited();
    let owner = Address::generate(&e);
    let sac = e.register_stellar_asset_contract_v2(owner.clone());
    let vault_id = e.register(
        AgamaVaultContract,
        (
            owner,
            sac.address(),
            String::from_str(&e, "Agama USD"),
            String::from_str(&e, "agUSD"),
        ),
    );
    let engine_id = e.register(MockEngine, ());
    let engine = MockEngineClient::new(&e, &engine_id);
    engine.set_vault(&vault_id);
    let vault = AgamaVaultContractClient::new(&e, &vault_id);
    vault.set_limits(&crate::OPEN_LIMITS);
    vault.set_engine(&engine_id);
    vault.set_cancel_delay(&0);
    W {
        usdc: TokenClient::new(&e, &sac.address()),
        mint: StellarAssetClient::new(&e, &sac.address()),
        vault,
        engine,
        e,
    }
}

impl W<'_> {
    fn user(&self, deposit: i128) -> Address {
        let u = Address::generate(&self.e);
        self.mint.mint(&u, &deposit);
        self.vault.deposit(&deposit, &u, &u, &u);
        u
    }
    /// Moves the engine's value by `pct` percent (gain or loss).
    fn mark(&self, pct: i128) {
        let v = self.engine.total_value();
        self.engine.set_value(&(v + v * pct / 100));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// request refuses exactly the requests worth < MIN_REQUEST_ASSETS, and
    /// records the quote and the ledger.
    #[test]
    fn prop_request_min(dep in 1i128..2_000_000_000, gain_pct in -99i128..300, shares_frac in 1i128..=1000, pull_pct in 0i128..=100) {
        let w = world();
        let u = w.user(dep);
        let pulled = dep * pull_pct / 100;
        if pulled > 0 { w.engine.pull(&pulled); }
        w.mark(gain_pct);
        let bal = w.vault.balance(&u);
        let shares = (bal * shares_frac / 1000).max(1);
        let value = w.vault.convert_to_assets(&shares);
        let r = w.vault.try_request_redeem(&shares, &u);
        if value < MIN_REQUEST_ASSETS {
            prop_assert_eq!(r, Err(Ok(VaultError::RequestTooSmall.into())));
        } else {
            let id = r.unwrap().unwrap();
            prop_assert_eq!(w.vault.pending_shares(), shares);
            let req = w.vault.redeem_request(&id).unwrap();
            prop_assert_eq!(req.assets, value);
            prop_assert_eq!(
                req.unlock_ledger,
                w.e.ledger().sequence() + w.vault.cancel_delay()
            );
        }
    }

    /// process never sets aside more than the liquid USDC it started with,
    /// never pays a request more than its quote nor more than its shares
    /// are worth, and liquid, pending and the USDC backing stay sound.
    #[test]
    fn prop_process_bounded(
        deps in proptest::collection::vec(10_000_000i128..500_000_000, 2..6),
        pull_pct in 0i128..=100,
        moves in proptest::collection::vec(-40i128..60, 1..4),
        cancel_mask in any::<u8>(),
        max in 1u32..10,
    ) {
        let w = world();
        let users: Vec<Address> = deps.iter().map(|d| w.user(*d)).collect();
        let total: i128 = deps.iter().sum();
        // deploy part of the capital, then queue every position
        let pulled = total * pull_pct / 100;
        if pulled > 0 { w.engine.pull(&pulled); }
        let mut ids = Vec::new();
        for u in &users {
            let b = w.vault.balance(u);
            if let Ok(Ok(id)) = w.vault.try_request_redeem(&b, u) { ids.push(id); }
        }
        for (i, id) in ids.iter().enumerate() {
            if cancel_mask & (1 << (i % 8)) != 0 { let _ = w.vault.try_cancel_redeem(id); }
        }
        // the market moves after the requests
        for m in &moves {
            w.mark(*m);
            if *m > 0 && w.engine.total_value() > 0 {
                // part of the gain comes home as liquidity
                let back = w.engine.total_value() * m / 200;
                w.mint.mint(&w.vault.address, &back);
                w.engine.set_value(&(w.engine.total_value() - back));
            }
        }
        let quotes: Vec<_> = ids.iter().map(|id| (*id, w.vault.redeem_request(id))).collect();
        let claim_before: Vec<i128> = users.iter().map(|u| w.vault.claimable(u)).collect();
        let liquid_before = w.vault.liquid_assets();
        let reserved_before = w.vault.reserved_assets();
        // The value each entry has when `process` reaches it: total and
        // supply carried forward as it pays.
        let mut total = w.vault.total_assets();
        let mut supply = w.vault.total_supply();
        let _ = w.vault.try_process_redeems(&max);
        let paid = w.vault.reserved_assets() - reserved_before;
        prop_assert!(paid >= 0 && paid <= liquid_before);
        prop_assert!(w.vault.liquid_assets() >= 0);
        prop_assert!(w.vault.pending_shares() >= 0);
        prop_assert!(w.usdc.balance(&w.vault.address) >= w.vault.reserved_assets());
        for (id, r) in &quotes {
            let Some(r) = r else { continue };
            if w.vault.redeem_request(id).is_some() { break; } // not processed
            let i = users.iter().position(|u| *u == r.owner).unwrap();
            let got = w.vault.claimable(&r.owner) - claim_before[i];
            let worth = mul_div_with_rounding(&w.e, r.shares, total + 1, supply + 1, Rounding::Floor);
            prop_assert!(got <= r.assets, "paid {} over quote {}", got, r.assets);
            prop_assert!(got <= worth, "paid {} over value {}", got, worth);
            prop_assert_eq!(got, worth.min(r.assets));
            total -= got;
            supply -= r.shares;
        }
    }

    /// cancel is refused before `cancel_delay` ledgers and allowed after.
    #[test]
    fn prop_cancel_delay(delay in 0u32..=MAX_CANCEL_DELAY_LEDGERS, wait in 0u32..=2 * MAX_CANCEL_DELAY_LEDGERS) {
        let w = world();
        w.vault.set_cancel_delay(&delay);
        let u = w.user(100 * USDC);
        let id = w.vault.request_redeem(&w.vault.balance(&u), &u);
        w.e.ledger().with_mut(|l| l.sequence_number += wait);
        let r = w.vault.try_cancel_redeem(&id);
        if wait < delay {
            prop_assert_eq!(r, Err(Ok(VaultError::RequestLocked.into())));
            prop_assert!(w.vault.redeem_request(&id).is_some());
        } else {
            prop_assert!(r.is_ok());
            prop_assert_eq!(w.vault.pending_shares(), 0);
        }
    }

    /// The owner cannot set a delay above one day.
    #[test]
    fn prop_cancel_delay_bounded(delay in any::<u32>()) {
        let w = world();
        let r = w.vault.try_set_cancel_delay(&delay);
        prop_assert_eq!(r.is_ok(), delay <= MAX_CANCEL_DELAY_LEDGERS);
    }

    /// Every `max_*` view is 0 while paused and never above free liquidity.
    #[test]
    fn prop_max_views(dep in 10_000_000i128..2_000_000_000, pull_pct in 0i128..=100, req_pct in 0i128..=100, paused in any::<bool>()) {
        let w = world();
        let u = w.user(dep);
        let v = w.user(dep);
        let pulled = 2 * dep * pull_pct / 100;
        if pulled > 0 { w.engine.pull(&pulled); }
        let shares = w.vault.balance(&v) * req_pct / 100;
        let _ = w.vault.try_request_redeem(&shares, &v);
        if paused { w.vault.pause(&u); }
        let free = w.vault.free_liquidity_given(&w.engine.total_value());
        let (md, mm, mw, mr) = (
            w.vault.max_deposit(&u),
            w.vault.max_mint(&u),
            w.vault.max_withdraw(&u),
            w.vault.max_redeem(&u),
        );
        if paused {
            prop_assert_eq!((md, mm, mw, mr), (0, 0, 0, 0));
        } else {
            prop_assert!(mw >= 0 && mw <= free);
            prop_assert!(w.vault.convert_to_assets(&mr) <= free);
        }
    }
}
