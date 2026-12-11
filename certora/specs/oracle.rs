//! Certora Sunbeam rules for the SEP-40 push oracle (`contracts/oracle`).
//!
//! The oracle makes no cross-contract call: these rules run the real
//! `set_price` / `force_price` / reads against nondeterministic storage.

use agama_interfaces::{Asset, PriceData, Sep40Oracle, UnlockedPrice, BPS};
use cvlr::asserts::{cvlr_assert, cvlr_assume, cvlr_satisfy};
use cvlr::nondet::nondet;
use cvlr_soroban::nondet_address;
use cvlr_soroban_derive::rule;
use soroban_sdk::{symbol_short, Env};

use crate::{
    halted, last, unlock_state, within_bound, AgamaOracle, DataKey, FeedConfig, Unlock, MAX_FEEDS,
    MAX_UNLOCK_SECS,
};

fn feed_asset() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

/// Realistic price range: positive, at most 10^25 (a 14-decimal price of
/// 10^11), so `|p - a| * BPS` and `a * bps` cannot overflow for any
/// `bps: u32`, nor the unlock interpolation. `within_bound` is checked: past
/// i128 it reports out of bound (see `overflowing_push_halts`).
const MAX_PRICE: i128 = 10_000_000_000_000_000_000_000_000;

fn anchor_of(e: &Env, asset: &Asset) -> Option<PriceData> {
    e.storage()
        .persistent()
        .get(&DataKey::Anchor(asset.clone()))
}

fn prev_anchor_of(e: &Env, asset: &Asset) -> Option<i128> {
    e.storage()
        .persistent()
        .get(&DataKey::PrevAnchor(asset.clone()))
}

/// A reporter push either halts the feed (price unchanged) or records a
/// price within `max_deviation_bps` of both anchors it was measured against.
#[rule]
pub fn reporter_push_bounded_or_halts(e: Env) {
    let asset = feed_asset();
    let reporter = nondet_address();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    cvlr_assume!(price > 0 && price <= MAX_PRICE);

    let cfg: Option<FeedConfig> = e.storage().persistent().get(&DataKey::Feed(asset.clone()));
    cvlr_assume!(cfg.is_some());
    let bps = cfg.unwrap().max_deviation_bps;
    cvlr_assume!(bps > 0);
    cvlr_assume!(!halted(&e, &asset));
    let before = last(&e, &asset);
    cvlr_assume!(before.is_some());
    let before = before.unwrap();
    cvlr_assume!(before.price > 0 && before.price <= MAX_PRICE);
    if let Some(a) = anchor_of(&e, &asset) {
        cvlr_assume!(a.price > 0 && a.price <= MAX_PRICE);
    }
    if let Some(p) = prev_anchor_of(&e, &asset) {
        cvlr_assume!(p > 0 && p <= MAX_PRICE);
    }

    AgamaOracle::set_price(&e, reporter, asset.clone(), price, ts);

    if halted(&e, &asset) {
        // Halted: the reported price was not recorded.
        cvlr_assert!(last(&e, &asset) == Some(before));
    } else {
        let now = last(&e, &asset).unwrap();
        cvlr_assert!(now.price == price && now.timestamp == ts);
        let anchor = anchor_of(&e, &asset).unwrap().price;
        let prev = prev_anchor_of(&e, &asset).unwrap_or(anchor);
        cvlr_assert!(within_bound(price, anchor, bps));
        cvlr_assert!(within_bound(price, prev, bps));
    }
}

/// The bound in plain terms: a recorded push moves the price by at most
/// `bps` of the window anchor, in either direction.
#[rule]
pub fn within_bound_means_relative_move(_e: Env) {
    let price: i128 = nondet();
    let anchor: i128 = nondet();
    let bps: u32 = nondet();
    cvlr_assume!(price > 0 && price <= MAX_PRICE && anchor > 0 && anchor <= MAX_PRICE);
    cvlr_assume!(within_bound(price, anchor, bps));
    cvlr_assert!(price * BPS <= anchor * (BPS + bps as i128));
    cvlr_assert!(price * BPS >= anchor * (BPS - bps as i128));
}

/// A halted feed reads `None` through every SEP-40 read.
#[rule]
pub fn halted_feed_reads_none(e: Env) {
    let asset = feed_asset();
    cvlr_assume!(halted(&e, &asset));
    let ts: u64 = nondet();
    let n: u32 = nondet();
    cvlr_assert!(AgamaOracle::lastprice(e.clone(), asset.clone()).is_none());
    cvlr_assert!(AgamaOracle::price(e.clone(), asset.clone(), ts).is_none());
    cvlr_assert!(AgamaOracle::prices(e.clone(), asset.clone(), n).is_none());
    cvlr_assert!(AgamaOracle::unlocked_price(e.clone(), asset).is_none());
}

/// A reporter cannot write to a halted feed.
#[rule]
pub fn reporter_cannot_write_halted_feed(e: Env) {
    let asset = feed_asset();
    let reporter = nondet_address();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    cvlr_assume!(halted(&e, &asset));
    AgamaOracle::set_price(&e, reporter, asset, price, ts);
    cvlr_assert!(false);
}

/// Only `force_price` clears a halt; a reporter push never does.
#[rule]
pub fn reporter_never_unhalts(e: Env) {
    let asset = feed_asset();
    let reporter = nondet_address();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    let was = halted(&e, &asset);
    AgamaOracle::set_price(&e, reporter, asset.clone(), price, ts);
    cvlr_assert!(!was || halted(&e, &asset));
}

/// Reachability: a push can halt the feed.
#[rule]
pub fn push_can_halt(e: Env) {
    let asset = feed_asset();
    let reporter = nondet_address();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    cvlr_assume!(!halted(&e, &asset));
    AgamaOracle::set_price(&e, reporter, asset.clone(), price, ts);
    cvlr_satisfy!(halted(&e, &asset));
}

// ------------------------------------------------------------ checked bound

/// A move too large to compute in i128 is out of bound: `within_bound`
/// returns false instead of trapping.
#[rule]
pub fn within_bound_overflow_is_out_of_bound(_e: Env) {
    let price: i128 = nondet();
    let anchor: i128 = nondet();
    let bps: u32 = nondet();
    cvlr_assume!(anchor > 0 && price > 0);
    cvlr_assume!(price - anchor > i128::MAX / BPS);
    cvlr_assert!(!within_bound(price, anchor, bps));
}

/// A reporter push whose move overflows the bound computation halts the
/// feed and records nothing, like any other out-of-bound push.
#[rule]
pub fn overflowing_push_halts(e: Env) {
    let asset = feed_asset();
    let reporter = nondet_address();
    let ts: u64 = nondet();
    let price: i128 = nondet();
    let cfg: Option<FeedConfig> = e.storage().persistent().get(&DataKey::Feed(asset.clone()));
    cvlr_assume!(cfg.is_some());
    cvlr_assume!(cfg.unwrap().max_deviation_bps > 0);
    cvlr_assume!(!halted(&e, &asset));
    let before = last(&e, &asset);
    cvlr_assume!(before.is_some());
    let before = before.unwrap();
    cvlr_assume!(before.price > 0 && before.price <= MAX_PRICE);
    if let Some(a) = anchor_of(&e, &asset) {
        cvlr_assume!(a.price > 0 && a.price <= MAX_PRICE);
    }
    if let Some(p) = prev_anchor_of(&e, &asset) {
        cvlr_assume!(p > 0 && p <= MAX_PRICE);
    }
    cvlr_assume!(price > MAX_PRICE + i128::MAX / BPS);

    AgamaOracle::set_price(&e, reporter, asset.clone(), price, ts);

    cvlr_assert!(halted(&e, &asset));
    cvlr_assert!(last(&e, &asset) == Some(before));
}

// ------------------------------------------------------------ profit unlocking

/// `unlocked_price` is `None` exactly when `lastprice` is, never above it,
/// and carries its timestamp.
#[rule]
pub fn unlocked_le_raw(e: Env) {
    let asset = feed_asset();
    let raw = AgamaOracle::lastprice(e.clone(), asset.clone());
    let un = AgamaOracle::unlocked_price(e.clone(), asset);
    cvlr_assert!(raw.is_some() == un.is_some());
    if let (Some(r), Some(u)) = (raw, un) {
        cvlr_assert!(u.price <= r.price);
        cvlr_assert!(u.timestamp == r.timestamp);
    }
}

/// An unlock moves from `base` to `target` and never leaves that range; a
/// fall (`target <= base`) is the target at once; time only moves it up.
#[rule]
pub fn unlock_between_base_and_target(_e: Env) {
    let u = Unlock {
        base: nondet(),
        target: nondet(),
        start: nondet(),
        secs: nondet(),
    };
    cvlr_assume!(u.base > 0 && u.base <= MAX_PRICE && u.target > 0 && u.target <= MAX_PRICE);
    cvlr_assume!(u.secs <= MAX_UNLOCK_SECS);
    let t1: u64 = nondet();
    let t2: u64 = nondet();
    cvlr_assume!(t1 <= t2);
    let p1 = u.at(t1);
    let p2 = u.at(t2);
    if u.target <= u.base {
        cvlr_assert!(p1 == u.target);
    } else {
        cvlr_assert!(u.base <= p1 && p1 <= u.target);
        cvlr_assert!(p1 <= p2);
    }
}

/// After any recorded push (reporter or owner), `unlocked_price` is at most
/// the pushed price (a fall is never smoothed), and equal to it when the
/// push is at or below the price released before it.
#[rule]
pub fn push_fall_applies_at_once(e: Env) {
    let asset = feed_asset();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    let forced: bool = nondet();
    cvlr_assume!(price > 0 && price <= MAX_PRICE);
    let before = AgamaOracle::unlocked_price(e.clone(), asset.clone());
    cvlr_assume!(before.is_some());
    let before = before.unwrap();
    if let Some(u) = unlock_state(&e, &asset) {
        // `target` is always the last recorded price.
        cvlr_assume!(Some(u.target) == last(&e, &asset).map(|p| p.price));
        cvlr_assume!(u.base > 0 && u.base <= MAX_PRICE && u.secs <= MAX_UNLOCK_SECS);
    }
    if forced {
        AgamaOracle::force_price(&e, asset.clone(), price, ts);
    } else {
        AgamaOracle::set_price(&e, nondet_address(), asset.clone(), price, ts);
    }
    cvlr_assume!(!halted(&e, &asset));
    let after = AgamaOracle::unlocked_price(e.clone(), asset).unwrap();
    cvlr_assert!(after.price <= price);
    if price <= before.price {
        cvlr_assert!(after.price == price);
    }
}

/// `add_feed` never takes the oracle past `MAX_FEEDS` feeds.
#[rule]
pub fn add_feed_respects_max_feeds(e: Env) {
    let before = AgamaOracle::assets(e.clone()).len();
    cvlr_assume!(before <= MAX_FEEDS);
    let asset = Asset::Other(cvlr_soroban::nondet_symbol());
    AgamaOracle::add_feed(&e, asset, nondet(), nondet());
    let after = AgamaOracle::assets(e.clone()).len();
    cvlr_assert!(after == before + 1);
    cvlr_assert!(after <= MAX_FEEDS);
}

/// `unlock_secs` stays within `MAX_UNLOCK_SECS`.
#[rule]
pub fn unlock_secs_bounded(e: Env) {
    let asset = feed_asset();
    let secs: u64 = nondet();
    AgamaOracle::set_unlock_secs(&e, asset.clone(), secs);
    let cfg: FeedConfig = e.storage().persistent().get(&DataKey::Feed(asset)).unwrap();
    cvlr_assert!(cfg.unlock_secs == secs);
    cvlr_assert!(secs <= MAX_UNLOCK_SECS);
}

/// `set_unlock_secs` never speeds up a running release: from now on, the
/// released price is never above what the old schedule would have released
/// (lowering the setting, to 0 included, only applies to later rises), and
/// the target is unchanged.
#[rule]
pub fn set_unlock_secs_never_speeds_up(e: Env) {
    let asset = feed_asset();
    let secs: u64 = nondet();
    let before = unlock_state(&e, &asset);
    cvlr_assume!(before.is_some());
    let before = before.unwrap();
    cvlr_assume!(before.base > 0 && before.base <= MAX_PRICE);
    cvlr_assume!(before.target > 0 && before.target <= MAX_PRICE);
    cvlr_assume!(before.secs <= MAX_UNLOCK_SECS);
    cvlr_assume!(before.start <= e.ledger().timestamp());
    AgamaOracle::set_unlock_secs(&e, asset.clone(), secs);
    let after = unlock_state(&e, &asset).unwrap();
    cvlr_assert!(after.target == before.target);
    let t: u64 = nondet();
    cvlr_assume!(t >= e.ledger().timestamp());
    cvlr_assert!(after.at(t) <= before.at(t));
}

/// Any recorded push (reporter or owner) below the current target dates the
/// drop in `last_fall`, so a subscription deferral made before it is voided
/// by the adapter; a push at or above the target leaves `last_fall` as is.
#[rule]
pub fn target_drop_dates_last_fall(e: Env) {
    let asset = feed_asset();
    let price: i128 = nondet();
    let ts: u64 = nondet();
    let forced: bool = nondet();
    let u = unlock_state(&e, &asset);
    cvlr_assume!(u.is_some());
    let target = u.unwrap().target;
    let fall_before = AgamaOracle::last_fall(e.clone(), asset.clone());
    let count_before = crate::count(&e, &asset);
    if forced {
        AgamaOracle::force_price(&e, asset.clone(), price, ts);
    } else {
        AgamaOracle::set_price(&e, nondet_address(), asset.clone(), price, ts);
    }
    let recorded = crate::count(&e, &asset) != count_before;
    let fall_after = AgamaOracle::last_fall(e.clone(), asset);
    if recorded && price < target {
        cvlr_assert!(fall_after == e.ledger().timestamp());
    } else {
        cvlr_assert!(fall_after == fall_before);
    }
}
