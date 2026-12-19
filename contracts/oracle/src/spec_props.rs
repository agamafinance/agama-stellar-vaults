//! Local counterparts of the Sunbeam oracle rules (`certora/specs/oracle.rs`).
extern crate std;

use agama_interfaces::{Asset, PriceData, Sep40OracleClient, BPS};
use proptest::prelude::*;
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, EnvTestConfig, Ledger},
    Address, Env, Symbol,
};

use crate::{
    within_bound, AgamaOracle, AgamaOracleClient, DataKey, Unlock, MAX_FEEDS, MAX_UNLOCK_SECS,
};

const ONE: i128 = 10_000_000;
const RES: u64 = 86_400;

/// A reporter push as before the confirmer existed: a rise is confirmed at
/// once (the confirmer's own checks are tested in `nav_guard`).
fn rpush(c: &AgamaOracleClient, rep: &Address, asset: &Asset, price: &i128, ts: &u64) {
    c.set_price(rep, asset, price, ts);
    if c.pending_price(asset).is_some_and(|p| p.price == *price) {
        c.confirm_price(&c.confirmer().unwrap(), asset, price);
    }
}

/// Test oracles: a confirmer, sources up to a day old, no push interval.
fn open_guard(e: &Env, c: &AgamaOracleClient, asset: &Asset) {
    c.set_confirmer(&Some(Address::generate(e)));
    c.set_guard(
        asset,
        &crate::Guard {
            max_source_age: crate::MAX_SOURCE_AGE,
            min_interval: 0,
            floor_secs: crate::DEFAULT_FLOOR_SECS,
            confirm: true,
        },
    );
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

fn setup<'a>(bps: u32, unlock_secs: u64) -> (Env, Address, AgamaOracleClient<'a>) {
    let e = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    e.mock_all_auths();
    e.cost_estimate().budget().reset_unlimited();
    e.ledger().set_timestamp(1_000_000);
    let owner = Address::generate(&e);
    let usdc = Address::generate(&e);
    let id = e.register(AgamaOracle, (owner, Asset::Stellar(usdc), 7u32, RES as u32));
    let c = AgamaOracleClient::new(&e, &id);
    let reporter = Address::generate(&e);
    c.set_reporter(&reporter, &true);
    c.add_feed(&fshare(), &bps, &unlock_secs);
    open_guard(&e, &c, &fshare());
    c.force_price(&fshare(), &ONE, &1_000_000);
    (e, reporter, c)
}

fn anchors(e: &Env, c: &AgamaOracleClient) -> (i128, i128) {
    e.as_contract(&c.address, || {
        let p = e.storage().persistent();
        let a: PriceData = p.get(&DataKey::Anchor(fshare())).unwrap();
        let prev: i128 = p.get(&DataKey::PrevAnchor(fshare())).unwrap_or(a.price);
        (a.price, prev)
    })
}

/// `within_bound` against the exact relation, in 256 bits.
fn exact_within(e: &Env, price: i128, anchor: i128, bps: u32) -> bool {
    use soroban_sdk::I256;
    let w = |x: i128| I256::from_i128(e, x);
    let d = w(price).sub(&w(anchor));
    let abs = if d < w(0) { w(0).sub(&d) } else { d };
    abs.mul(&w(BPS)) <= w(anchor).mul(&w(bps as i128))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Every recorded reporter push is within the bound of both anchors it
    /// was measured against; every push past it halts and records nothing;
    /// a halted feed reads None everywhere (unlocked included) until
    /// `force_price`; `unlocked_price` never exceeds `lastprice`.
    #[test]
    fn prop_push_bounded_or_halts(
        bps in 1u32..=2_000,
        unlock in prop_oneof![Just(0u64), 1u64..=MAX_UNLOCK_SECS],
        steps in proptest::collection::vec((0u64..3 * RES, -3_000i128..=3_000, any::<bool>()), 1..25),
    ) {
        let (e, rep, c) = setup(bps, unlock);
        let r = Sep40OracleClient::new(&e, &c.address);
        for (dt, mv_bps, force) in steps {
            let now = e.ledger().timestamp() + dt + 1;
            e.ledger().set_timestamp(now);
            let before = c.lastprice(&fshare());
            let halted_before = c.is_halted(&fshare());
            let base = before.as_ref().map(|p| p.price).unwrap_or(ONE);
            let price = (base + base * mv_bps / BPS).max(1);
            if halted_before {
                prop_assert!(before.is_none());
                prop_assert!(r.price(&fshare(), &now).is_none());
                prop_assert!(r.prices(&fshare(), &5).is_none());
                prop_assert!(c.unlocked_price(&fshare()).is_none());
                prop_assert!(c.try_set_price(&rep, &fshare(), &price, &now).is_err());
                if force { c.force_price(&fshare(), &price, &now); }
                continue;
            }
            let last = before.unwrap();
            rpush(&c, &rep, &fshare(), &price, &now);
            if c.is_halted(&fshare()) {
                // not recorded: the raw record is still the previous one
                let raw: Option<PriceData> = e.as_contract(&c.address, || crate::last(&e, &fshare()));
                prop_assert_eq!(raw, Some(last));
                prop_assert!(c.lastprice(&fshare()).is_none());
                prop_assert!(c.unlocked_price(&fshare()).is_none());
            } else {
                prop_assert_eq!(c.lastprice(&fshare()).unwrap().price, price);
                let (a, prev) = anchors(&e, &c);
                prop_assert!(within_bound(price, a, bps));
                prop_assert!(within_bound(price, prev, bps));
                let u = c.unlocked_price(&fshare()).unwrap();
                prop_assert!(u.price <= price);
                prop_assert_eq!(u.timestamp, now);
            }
        }
    }

    /// Black-box rate limit: without `force_price`, a reporter can move the
    /// price by at most `(1 + bps)^k` over `k` resolutions, plus one window.
    #[test]
    fn prop_walk_rate_limited(
        bps in 1u32..=500,
        steps in proptest::collection::vec(0u64..RES / 2, 1..40),
    ) {
        let (e, rep, c) = setup(bps, 0);
        let t0 = e.ledger().timestamp();
        for dt in steps {
            let now = e.ledger().timestamp() + dt + 1;
            e.ledger().set_timestamp(now);
            let p = c.lastprice(&fshare()).unwrap().price;
            // greedy walker: always the largest upward step that stays in bound
            let step = p + p * bps as i128 / BPS;
            rpush(&c, &rep, &fshare(), &step, &now);
            if c.is_halted(&fshare()) { break; }
            let windows = ((now - t0) / RES) as u32 + 1;
            let mut cap = ONE as f64;
            for _ in 0..windows { cap *= 1.0 + bps as f64 / BPS as f64; }
            prop_assert!((c.lastprice(&fshare()).unwrap().price as f64) <= cap * 1.000001);
        }
    }

    /// Realistic range: the checked bound is exactly the relative band.
    #[test]
    fn prop_within_bound_relative(price in 1i128..=10i128.pow(25), anchor in 1i128..=10i128.pow(25), bps in any::<u32>()) {
        let ok = within_bound(price, anchor, bps);
        let rel = price * BPS <= anchor * (BPS + bps as i128) && price * BPS >= anchor * (BPS - bps as i128);
        prop_assert_eq!(ok, rel);
    }

    /// All of i128: never traps, and true only if the exact relation holds.
    #[test]
    fn prop_within_bound_sound(price in any::<i128>(), anchor in any::<i128>(), bps in any::<u32>()) {
        let e = Env::default();
        if within_bound(price, anchor, bps) {
            prop_assert!(exact_within(&e, price, anchor, bps));
        }
    }

    /// An unlock stays between base and target, rises with time, and a fall
    /// (`target <= base`) is the target at once.
    #[test]
    fn prop_unlock_range(base in 1i128..=10i128.pow(25), target in 1i128..=10i128.pow(25), start in 0u64..1u64 << 40, secs in 0u64..=MAX_UNLOCK_SECS, t1 in 0u64..1u64 << 41, dt in 0u64..=2 * MAX_UNLOCK_SECS) {
        let u = Unlock { base, target, start, secs };
        let (p1, p2) = (u.at(t1), u.at(t1 + dt));
        if target <= base {
            prop_assert_eq!(p1, target);
        } else {
            prop_assert!(base <= p1 && p1 <= target);
            prop_assert!(p1 <= p2);
        }
    }

    /// Any sequence of pushes and forced prices: after each recorded one,
    /// `unlocked_price <= price`, and `== price` when the push is at or
    /// below what was released before it (a fall applies at once).
    #[test]
    fn prop_fall_applies_at_once(
        unlock in 1u64..=MAX_UNLOCK_SECS,
        steps in proptest::collection::vec((1u64..RES, -150i128..=200, any::<bool>()), 1..30),
    ) {
        let (e, rep, c) = setup(200, unlock);
        for (dt, mv_bps, force) in steps {
            let now = e.ledger().timestamp() + dt;
            e.ledger().set_timestamp(now);
            let Some(before) = c.unlocked_price(&fshare()) else { break };
            let last = c.lastprice(&fshare()).unwrap().price;
            prop_assert!(before.price <= last);
            let price = (last + last * mv_bps / BPS).max(1);
            if force {
                c.force_price(&fshare(), &price, &now);
            } else {
                rpush(&c, &rep, &fshare(), &price, &now);
            }
            if c.is_halted(&fshare()) { break; }
            let after = c.unlocked_price(&fshare()).unwrap().price;
            prop_assert!(after <= price);
            if price <= before.price {
                prop_assert_eq!(after, price);
            }
        }
    }

    /// `add_feed` stops at `MAX_FEEDS`.
    #[test]
    fn prop_max_feeds(n in 0u32..=MAX_FEEDS + 4) {
        let (e, _, c) = setup(200, 0);
        for i in 1..n {
            let a = Asset::Other(Symbol::new(&e, &std::format!("F{i}")));
            let r = c.try_add_feed(&a, &100, &0);
            prop_assert_eq!(r.is_ok(), i < MAX_FEEDS);
            prop_assert!(Sep40OracleClient::new(&e, &c.address).assets().len() <= MAX_FEEDS);
        }
    }
}

/// The old FINDING O-1: a reporter push whose move overflows
/// `|price - anchor| * BPS` used to trap and leave the feed running. The
/// checked bound now halts the feed, like any push past the bound.
#[test]
fn overflowing_push_halts_the_feed() {
    let (e, rep, c) = setup(200, 0);
    e.ledger().set_timestamp(1_000_100);
    let huge = i128::MAX / BPS + ONE + 1; // ~1.7e34
    rpush(&c, &rep, &fshare(), &huge, &1_000_100);
    assert!(c.is_halted(&fshare()));
    let raw: Option<PriceData> = e.as_contract(&c.address, || crate::last(&e, &fshare()));
    assert_eq!(raw.unwrap().price, ONE);
    // i128::MAX itself
    let (e, rep, c) = setup(200, 0);
    e.ledger().set_timestamp(1_000_100);
    rpush(&c, &rep, &fshare(), &i128::MAX, &1_000_100);
    assert!(c.is_halted(&fshare()));
}
