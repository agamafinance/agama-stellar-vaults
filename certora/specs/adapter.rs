//! Certora Sunbeam rules for the private-credit (fund share) adapter and
//! for `agama_interfaces::value_of`, the valuation it applies to its units.
//!
//! `agama-interfaces` is a plain rlib with no contract, so its rules are
//! compiled into the adapter's Wasm (the contract that calls `value_of`).
//!
//! The adapter rules read the USDC balance and the oracle through
//! cross-contract calls; they rely on the prover returning the same value
//! for the same read when no state changed in between.

use agama_interfaces::UnlockedPriceClient;
use agama_interfaces::{value_of, StrategyAdapter, BPS};
use cvlr::asserts::{cvlr_assert, cvlr_assume, cvlr_satisfy};
use cvlr::nondet::nondet;
use cvlr_soroban_derive::rule;
use soroban_sdk::{token, Env};

use crate::{
    check_fill, config, deferred, get, idle, loss_budget_bps, loss_window, loss_windows,
    units_value, withdrawable, DataKey, Fill, PrivateCreditAdapter, Read, MAX_LOSS_BUDGET_BPS,
};

/// Realistic bounds, from `scripts/deploy-testnet.sh`: fund share 6 dp, USDC 7 dp,
/// Agama oracle 7 dp (also checked at a Reflector-style 14 dp).
/// - 7 dp oracle: units up to 10^18 (10^12 fund share), price up to 10^9 (100 USDC);
/// - 14 dp oracle: units up to 10^15 (10^9 fund share), price up to 10^16 (100 USDC).
const MAX_UNITS: i128 = 1_000_000_000_000_000_000;
const MAX_PRICE: i128 = 1_000_000_000;
const MAX_UNITS_14: i128 = 1_000_000_000_000_000;
const MAX_PRICE_14: i128 = 10_000_000_000_000_000;

fn decimals() -> (u32, u32, u32) {
    let unit_dp: u32 = nondet();
    let price_dp: u32 = nondet();
    let asset_dp: u32 = nondet();
    cvlr_assume!(unit_dp <= 18 && price_dp <= 18 && asset_dp <= 18);
    (unit_dp, price_dp, asset_dp)
}

/// No overflow (`None`) within the realistic bounds of the production feed.
#[rule]
pub fn value_of_no_overflow_realistic(_e: Env) {
    let units: i128 = nondet();
    let price: i128 = nondet();
    cvlr_assume!(units >= 0 && units <= MAX_UNITS);
    cvlr_assume!(price >= 0 && price <= MAX_PRICE);
    let v = value_of(units, price, 6, 7, 7);
    cvlr_assert!(v.is_some());
    cvlr_assert!(v.unwrap() >= 0);
}

/// Same with a 14-decimal (Reflector-style) price.
///
/// The price decimals are a nondet pinned to 14, not a literal: with the
/// literal, rustc folds `10^6 * 10^14` into one i128 constant and the prover
/// crashes on it ("Expected 100000000000000 to be an Int", certora-cli 8.21).
#[rule]
pub fn value_of_no_overflow_realistic_14dp(_e: Env) {
    let units: i128 = nondet();
    let price: i128 = nondet();
    let price_dp: u32 = nondet();
    cvlr_assume!(price_dp == 14);
    cvlr_assume!(units >= 0 && units <= MAX_UNITS_14);
    cvlr_assume!(price >= 0 && price <= MAX_PRICE_14);
    let v = value_of(units, price, 6, price_dp, 7);
    cvlr_assert!(v.is_some());
    cvlr_assert!(v.unwrap() >= 0);
}

/// More units never value lower.
#[rule]
pub fn value_of_monotonic_in_units(_e: Env) {
    let (ud, pd, ad) = decimals();
    let u1: i128 = nondet();
    let u2: i128 = nondet();
    let price: i128 = nondet();
    cvlr_assume!(u1 >= 0 && u1 <= u2 && price >= 0);
    let v1 = value_of(u1, price, ud, pd, ad);
    let v2 = value_of(u2, price, ud, pd, ad);
    // Overflow is monotonic too: if the larger position fits, so does the smaller.
    if let Some(v2) = v2 {
        cvlr_assert!(v1.is_some());
        cvlr_assert!(v1.unwrap() <= v2);
    }
}

/// A higher price never values lower.
#[rule]
pub fn value_of_monotonic_in_price(_e: Env) {
    let (ud, pd, ad) = decimals();
    let units: i128 = nondet();
    let p1: i128 = nondet();
    let p2: i128 = nondet();
    cvlr_assume!(units >= 0 && p1 >= 0 && p1 <= p2);
    let v1 = value_of(units, p1, ud, pd, ad);
    let v2 = value_of(units, p2, ud, pd, ad);
    if let Some(v2) = v2 {
        cvlr_assert!(v1.is_some());
        cvlr_assert!(v1.unwrap() <= v2);
    }
}

/// Rounds down: never more than the exact value.
#[rule]
pub fn value_of_rounds_down(_e: Env) {
    let units: i128 = nondet();
    let price: i128 = nondet();
    cvlr_assume!(units >= 0 && units <= MAX_UNITS && price >= 0 && price <= MAX_PRICE);
    // 6 dp units, 7 dp price, 7 dp asset: value = units * price / 10^6.
    let v = value_of(units, price, 6, 7, 7).unwrap();
    cvlr_assert!(v * 1_000_000 <= units * price);
    cvlr_assert!(units * price < (v + 1) * 1_000_000);
}

// ------------------------------------------------------------ unbooked USDC

/// Bound on every amount in the adapter rules (10^30 stroops).
const MAX_AMOUNT: i128 = 1_000_000_000_000_000_000_000_000_000_000;

fn usdc_balance(e: &Env) -> i128 {
    let c = config(e);
    token::Client::new(e, &c.asset).balance(&e.current_contract_address())
}

/// `total_value` is `idle + in_transit + units x unlocked price - deferred`,
/// capped at `idle + in_transit + units x raw price`, with
/// `idle = balance - unbooked`: USDC held unbooked is never counted, and the
/// value never exceeds what the units are worth at the raw price.
/// `available` is idle less any positive (gain) deferral, never negative.
#[rule]
pub fn total_value_excludes_unbooked(e: Env) {
    let c = config(&e);
    let bal = usdc_balance(&e);
    let unbooked = get(&e, &DataKey::Unbooked);
    let in_transit = get(&e, &DataKey::InTransit);
    let held = get(&e, &DataKey::Units);
    let unlocked = units_value(&e, &c, held, Read::Unlocked);
    let raw = units_value(&e, &c, held, Read::Raw);
    let d = deferred(&e);
    let cash = bal - unbooked + in_transit;
    let tv = PrivateCreditAdapter::total_value(e.clone());
    cvlr_assert!(tv == (cash + unlocked - d).min(cash + raw));
    cvlr_assert!(tv <= cash + raw);
    let av = PrivateCreditAdapter::available(e.clone());
    cvlr_assert!(av == (bal - unbooked - d.max(0)).max(0));
    cvlr_assert!(av >= 0);
}

/// Setting USDC aside as unbooked lowers `total_value` by exactly that much.
#[rule]
pub fn hold_received_lowers_value(e: Env) {
    let usdc: i128 = nondet();
    let before = PrivateCreditAdapter::total_value(e.clone());
    cvlr_assume!(before >= 0 && before <= MAX_AMOUNT);
    let unbooked = get(&e, &DataKey::Unbooked);
    cvlr_assume!(unbooked >= 0 && unbooked <= MAX_AMOUNT);
    PrivateCreditAdapter::hold_received(&e, usdc);
    let after = PrivateCreditAdapter::total_value(e.clone());
    cvlr_assert!(usdc > 0);
    cvlr_assert!(after == before - usdc);
    cvlr_assert!(get(&e, &DataKey::Unbooked) == unbooked + usdc);
}

/// Booking unbooked USDC moves it to idle and removes the units it paid for.
#[rule]
pub fn book_received_moves_unbooked_to_idle(e: Env) {
    let units: i128 = nondet();
    let usdc: i128 = nondet();
    let c = config(&e);
    let held = get(&e, &DataKey::Units);
    let unbooked = get(&e, &DataKey::Unbooked);
    let idle_before = idle(&e, &c);
    cvlr_assume!(held >= 0 && held <= MAX_AMOUNT && unbooked >= 0 && unbooked <= MAX_AMOUNT);
    cvlr_assume!(idle_before >= 0 && idle_before <= MAX_AMOUNT);
    PrivateCreditAdapter::book_received(&e, units, usdc);
    cvlr_assert!(usdc > 0 && usdc <= unbooked);
    cvlr_assert!(units > 0 && units <= held);
    cvlr_assert!(get(&e, &DataKey::Unbooked) == unbooked - usdc);
    cvlr_assert!(get(&e, &DataKey::Units) == held - units);
    cvlr_assert!(idle(&e, &c) == idle_before + usdc);
}

/// The engine can never withdraw more than `withdrawable`: idle USDC (so
/// never unbooked USDC) less any gain still being released.
#[rule]
pub fn withdraw_never_spends_unbooked(e: Env) {
    let amount: i128 = nondet();
    let to = cvlr_soroban::nondet_address();
    let c = config(&e);
    let idle_now = idle(&e, &c);
    let w = withdrawable(&e, &c);
    cvlr_assert!(idle_now < 0 || w <= idle_now);
    cvlr_assume!(amount > w);
    PrivateCreditAdapter::withdraw(e.clone(), amount, to);
    cvlr_assert!(false); // unreachable: withdraw must have panicked
}

// ------------------------------------------------------------ deferral

/// A subscription (negative) deferral is void for good once the feed's
/// target dropped after it was made (the oracle's `fall_count` moved from the
/// one stored with it), and every deferral is void once its span ended.
#[rule]
pub fn deferred_void_after_fall_or_end(e: Env) {
    let c = config(&e);
    let stored: Option<(i128, u64, u64, u64)> = e.storage().instance().get(&DataKey::Deferred);
    cvlr_assume!(stored.is_some());
    let (amount, start, end, falls) = stored.unwrap();
    cvlr_assume!(start <= e.ledger().timestamp()); // written at `start`
    let fall_count = UnlockedPriceClient::new(&e, &c.oracle).fall_count(&c.feed);
    let d = deferred(&e);
    let now = e.ledger().timestamp();
    if now >= end || (amount < 0 && fall_count != falls) {
        cvlr_assert!(d == 0);
    }
    // otherwise never more than the stored amount, same sign
    if amount >= 0 {
        cvlr_assert!(d >= 0 && d <= amount);
    } else {
        cvlr_assert!(d <= 0 && d >= amount);
    }
}

// ------------------------------------------------------------ loss budget

/// Every fill passes `check_fill`. When it is accepted, the window's realised
/// loss plus the loss carried from the previous window stays within
/// `loss_budget_bps` of the value it is measured on (today's value less
/// `uncounted`, never below the window's stored base, nor the previous
/// window's base while a loss is carried), never decreases within the window
/// (gains are not netted) and grows by exactly the fill's loss against the
/// raw oracle value.
#[rule]
pub fn fill_respects_loss_budget(e: Env) {
    let c = config(&e);
    let usdc: i128 = nondet();
    let units: i128 = nondet();
    let uncounted: i128 = nondet();
    let redemption: bool = nondet();
    cvlr_assume!(usdc > 0 && usdc <= MAX_AMOUNT && units > 0 && units <= MAX_AMOUNT);
    cvlr_assume!(uncounted >= 0 && uncounted <= MAX_AMOUNT);
    let fill = if redemption {
        Fill::Redemption
    } else {
        Fill::Subscription
    };
    let (start, used, prev, stored_base, prev_base) = loss_windows(&e);
    cvlr_assume!(used >= 0 && used <= MAX_AMOUNT && prev >= 0 && prev <= MAX_AMOUNT);
    cvlr_assume!(stored_base >= 0 && stored_base <= MAX_AMOUNT);
    cvlr_assume!(prev_base >= 0 && prev_base <= MAX_AMOUNT);
    let value = PrivateCreditAdapter::total_value(e.clone());
    cvlr_assume!(value >= uncounted && value <= MAX_AMOUNT);
    let measured = value - uncounted;
    let base = if used == 0 {
        measured
    } else {
        measured.max(stored_base)
    };
    let limit = if prev > 0 { base.max(prev_base) } else { base };
    let budget = limit * loss_budget_bps(&e) as i128 / BPS;
    let fair = units_value(&e, &c, units, Read::Raw);
    let loss = if redemption { fair - usdc } else { usdc - fair };

    check_fill(&e, &c, usdc, units, fill, uncounted);

    let (start_after, used_after) = loss_window(&e);
    cvlr_assert!(start_after == start);
    cvlr_assert!(used_after >= used);
    cvlr_assert!(used_after == used + loss.max(0));
    if loss > 0 {
        cvlr_assert!(prev + used_after <= budget);
    }
}

/// Reachability for the rule above: a fill can book a loss.
#[rule]
pub fn fill_loss_reachable(e: Env) {
    let c = config(&e);
    let usdc: i128 = nondet();
    let units: i128 = nondet();
    cvlr_assume!(usdc > 0 && usdc <= MAX_AMOUNT && units > 0 && units <= MAX_AMOUNT);
    let (_, used) = loss_window(&e);
    check_fill(&e, &c, usdc, units, Fill::Redemption, 0);
    let (_, used_after) = loss_window(&e);
    cvlr_satisfy!(used_after > used);
}

/// The owner cannot set a loss budget above `MAX_LOSS_BUDGET_BPS`.
#[rule]
pub fn loss_budget_bounded(e: Env) {
    let bps: u32 = nondet();
    PrivateCreditAdapter::set_loss_budget(&e, bps);
    cvlr_assert!(loss_budget_bps(&e) == bps);
    cvlr_assert!(bps <= MAX_LOSS_BUDGET_BPS);
}
