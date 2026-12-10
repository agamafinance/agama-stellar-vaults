//! Certora Sunbeam rules for the Allocation Engine cap check `within`.

use agama_interfaces::BPS;
use cvlr::asserts::{cvlr_assert, cvlr_assume};
use cvlr::nondet::nondet;
use cvlr_soroban_derive::rule;
use soroban_sdk::Env;

use crate::within;

const MAX_AMOUNT: i128 = 1_000_000_000_000_000_000_000_000_000_000; // 10^30

/// `within(v, cap, total)` is exactly `v <= floor(cap * total / BPS)`.
#[rule]
pub fn within_matches_division(_e: Env) {
    let v: i128 = nondet();
    let total: i128 = nondet();
    let cap: u32 = nondet();
    cvlr_assume!(v >= 0 && v <= MAX_AMOUNT && total >= 0 && total <= MAX_AMOUNT);
    cvlr_assume!(cap as i128 <= BPS); // `check_bps`
    let by_div = v <= cap as i128 * total / BPS;
    cvlr_assert!(within(v, cap, total) == by_div);
}

/// A 100% cap admits everything up to the total; a 0% cap only zero.
#[rule]
pub fn within_extremes(_e: Env) {
    let v: i128 = nondet();
    let total: i128 = nondet();
    cvlr_assume!(v >= 0 && v <= MAX_AMOUNT && total >= 0 && total <= MAX_AMOUNT);
    cvlr_assert!(within(v, BPS as u32, total) == (v <= total));
    cvlr_assert!(within(v, 0, total) == (v == 0));
}

/// Monotonic: a smaller value, a higher cap or a larger total stay within.
#[rule]
pub fn within_monotonic(_e: Env) {
    let v1: i128 = nondet();
    let v2: i128 = nondet();
    let c1: u32 = nondet();
    let c2: u32 = nondet();
    let total: i128 = nondet();
    cvlr_assume!(v1 >= 0 && v1 <= v2 && v2 <= MAX_AMOUNT && total >= 0 && total <= MAX_AMOUNT);
    cvlr_assume!(c1 <= c2 && c2 as i128 <= BPS);
    cvlr_assume!(within(v2, c1, total));
    cvlr_assert!(within(v1, c2, total));
}
