//! Certora Sunbeam rules for the agUSD vault (`contracts/vault`).
//!
//! Compiled only with `--features certora` (see `certora/justfile`), which
//! adds this module to the vault crate so the rules can reach crate-private
//! items (`accounting::Snapshot`, `queue`, `storage`).
//!
//! Bounds: every amount is assumed in `[0, MAX_AMOUNT]`, 10^17 stroops
//! (10^10 USDC), above any real vault, and small enough that every product
//! in `mul_div_with_rounding` fits in i128 (`<= ~10^20 x 10^18`), so its
//! I256 fallback is never taken. The prover does not model the I256 host
//! functions: with the earlier bound of 10^30 the fallback was reachable and
//! produced spurious counterexamples (`withdraw_burns_at_least_fair_shares`,
//! first cloud run). The I256 path is covered by the property tests up to
//! 10^30.
//!
//! Rules on `Snapshot` model a vault state directly (liquid, deployed,
//! supply, held): every entry point takes one `Snapshot` per call and prices
//! every conversion and limit in that call with it. `held` is the queue
//! surplus not released yet, `min(raw, gross / 2)` (`held_surplus_of`), so
//! the share math rules take any `raw >= 0`. The queue
//! rules run the real `queue::request` / `queue::process` / `queue::cancel`;
//! they read the USDC balance through the token client, which the prover must
//! model as a function of the (unchanged) ledger state between two reads in
//! one rule.

use cvlr::asserts::{cvlr_assert, cvlr_assume, cvlr_satisfy};
use cvlr::nondet::nondet;
use cvlr_soroban::nondet_address;
use cvlr_soroban_derive::rule;
use soroban_sdk::Env;
use stellar_contract_utils::{math::Rounding, pausable};
use stellar_tokens::{fungible::total_supply::total_supply, vault::VaultOverrides};

use crate::accounting::{impaired, Snapshot};
use crate::queue::{self, MAX_CANCEL_DELAY_LEDGERS, MIN_REQUEST_ASSETS};
use crate::{storage, AgamaVault, AgamaVaultContract};

const MAX_AMOUNT: i128 = 100_000_000_000_000_000; // 10^17

fn amount() -> i128 {
    let v: i128 = nondet();
    cvlr_assume!(v >= 0 && v <= MAX_AMOUNT);
    v
}

/// `held_surplus_of` for a raw (unreleased, uncapped) surplus `raw`.
fn held_of(raw: i128, gross: i128) -> i128 {
    raw.min(gross.max(0) / 2)
}

/// A vault state with a raw held surplus `raw` (returned so a rule can
/// recompute `held` after a deposit changes the gross, as the contract does).
fn snapshot_raw() -> (Snapshot, i128) {
    let liquid = amount();
    let deployed = amount();
    let raw = amount();
    (
        Snapshot {
            liquid,
            deployed,
            supply: amount(),
            held: held_of(raw, liquid + deployed),
        },
        raw,
    )
}

fn snapshot() -> Snapshot {
    snapshot_raw().0
}

// ------------------------------------------------------------ rounding

/// `to_shares(Floor) <= to_shares(Ceil) <= to_shares(Floor) + 1`.
#[rule]
pub fn to_shares_floor_le_ceil(e: Env) {
    let s = snapshot();
    let a = amount();
    let lo = s.to_shares(&e, a, Rounding::Floor);
    let hi = s.to_shares(&e, a, Rounding::Ceil);
    cvlr_assert!(lo <= hi);
    cvlr_assert!(hi - lo <= 1);
}

/// `to_assets(Floor) <= to_assets(Ceil) <= to_assets(Floor) + 1`.
#[rule]
pub fn to_assets_floor_le_ceil(e: Env) {
    let s = snapshot();
    let sh = amount();
    let lo = s.to_assets(&e, sh, Rounding::Floor);
    let hi = s.to_assets(&e, sh, Rounding::Ceil);
    cvlr_assert!(lo <= hi);
    cvlr_assert!(hi - lo <= 1);
}

/// Same state, assets -> shares (floor) -> assets (floor) never grows.
#[rule]
pub fn round_trip_assets_never_grows(e: Env) {
    let s = snapshot();
    let a = amount();
    let sh = s.to_shares(&e, a, Rounding::Floor);
    let back = s.to_assets(&e, sh, Rounding::Floor);
    cvlr_assert!(back <= a);
}

/// Same state, shares -> assets (floor) -> shares (floor) never grows.
#[rule]
pub fn round_trip_shares_never_grows(e: Env) {
    let s = snapshot();
    let sh = amount();
    let a = s.to_assets(&e, sh, Rounding::Floor);
    let back = s.to_shares(&e, a, Rounding::Floor);
    cvlr_assert!(back <= sh);
}

/// `deposit(a)` then a queued request for the minted shares is quoted at
/// most `a` (the queue pays at most the quote).
/// The post-deposit state is the one `deposit` leaves: `a` more USDC on the
/// vault (`liquid + a`), `shares` more supply, and the held surplus re-capped
/// on the new gross.
#[rule]
pub fn deposit_then_redeem_never_profits(e: Env) {
    let (s, raw) = snapshot_raw();
    cvlr_assume!(!s.impaired()); // `deposit` panics otherwise
    let a = amount();
    cvlr_assume!(a > 0);
    let shares = s.to_shares(&e, a, Rounding::Floor);
    cvlr_assume!(shares > 0); // `deposit` panics on zero shares
    let after = Snapshot {
        liquid: s.liquid + a,
        deployed: s.deployed,
        supply: s.supply + shares,
        held: held_of(raw, s.liquid + a + s.deployed),
    };
    let out = after.to_assets(&e, shares, Rounding::Floor);
    cvlr_assert!(out <= a);
}

/// `mint(shares)` (pays `to_assets(Ceil)`) then a queued request for them is
/// quoted at most what was paid.
#[rule]
pub fn mint_then_redeem_never_profits(e: Env) {
    let (s, raw) = snapshot_raw();
    cvlr_assume!(!s.impaired());
    let shares = amount();
    cvlr_assume!(shares > 0);
    let paid = s.to_assets(&e, shares, Rounding::Ceil);
    let after = Snapshot {
        liquid: s.liquid + paid,
        deployed: s.deployed,
        supply: s.supply + shares,
        held: held_of(raw, s.liquid + paid + s.deployed),
    };
    let out = after.to_assets(&e, shares, Rounding::Floor);
    cvlr_assert!(out <= paid);
}

/// `preview_withdraw(a)` quotes `to_shares(Ceil)`: never fewer shares than the
/// floor conversion, so a request sized from it never costs less than its
/// fair share.
#[rule]
pub fn withdraw_burns_at_least_fair_shares(e: Env) {
    let s = snapshot();
    let a = amount();
    let burned = s.to_shares(&e, a, Rounding::Ceil);
    let fair = s.to_shares(&e, a, Rounding::Floor);
    cvlr_assert!(burned >= fair);
}

// ------------------------------------------------------------ impairment

/// Less assets (same supply) can only keep a vault impaired.
#[rule]
pub fn impaired_monotonic_in_total(_e: Env) {
    let supply = amount();
    let t1 = amount();
    let t2 = amount();
    cvlr_assume!(t1 <= t2);
    cvlr_assume!(impaired(supply, t2));
    cvlr_assert!(impaired(supply, t1));
}

/// More supply (same assets) can only keep a vault impaired.
#[rule]
pub fn impaired_monotonic_in_supply(_e: Env) {
    let total = amount();
    let s1 = amount();
    let s2 = amount();
    cvlr_assume!(s1 <= s2);
    cvlr_assume!(impaired(s1, total));
    cvlr_assert!(impaired(s2, total));
}

/// A positive deposit into a non-impaired vault never makes it impaired.
/// The state after is the one `deposit` leaves, held surplus re-capped on
/// the new gross.
#[rule]
pub fn deposit_never_impairs(e: Env) {
    let (s, raw) = snapshot_raw();
    cvlr_assume!(!s.impaired());
    let a = amount();
    let shares = s.to_shares(&e, a, Rounding::Floor);
    let after = Snapshot {
        liquid: s.liquid + a,
        deployed: s.deployed,
        supply: s.supply + shares,
        held: held_of(raw, s.liquid + a + s.deployed),
    };
    cvlr_assert!(!after.impaired());
}

/// The held queue surplus is never negative and never more than half the
/// gross assets, so a solvent vault never reads as written off because of it.
#[rule]
pub fn held_surplus_capped(e: Env) {
    let gross: i128 = nondet();
    cvlr_assume!(gross >= -MAX_AMOUNT && gross <= MAX_AMOUNT);
    if let Some((amount, _, _)) = storage::queue_surplus(&e) {
        cvlr_assume!(amount >= 0 && amount <= MAX_AMOUNT);
    }
    let held = crate::accounting::held_surplus_of(&e, gross);
    cvlr_assert!(held >= 0);
    cvlr_assert!(held <= gross.max(0) / 2);
}

/// Reachability: the vault can be impaired at all (guards vacuity above).
#[rule]
pub fn impaired_reachable(_e: Env) {
    let s = snapshot();
    cvlr_satisfy!(s.impaired());
}

// ------------------------------------------------------------ queue

/// `request` refuses anything worth less than `MIN_REQUEST_ASSETS`.
#[rule]
pub fn request_refuses_dust(e: Env) {
    let owner = nondet_address();
    let shares: i128 = nondet();
    cvlr_assume!(shares > 0);
    cvlr_assume!(AgamaVault::convert_to_assets_floor(&e, shares) < MIN_REQUEST_ASSETS);
    queue::request(&e, &owner, shares);
    cvlr_assert!(false); // unreachable: request must have panicked
}

/// `request` adds exactly `shares` to `pending_shares`, and records the
/// quote (the floor value of the shares when requested) and the ledger from
/// which it can be cancelled (now + the cancel delay at request time).
#[rule]
pub fn request_updates_pending(e: Env) {
    let owner = nondet_address();
    let shares: i128 = nondet();
    let before = storage::pending_shares(&e);
    cvlr_assume!(before >= 0 && before <= MAX_AMOUNT);
    let quote = AgamaVault::convert_to_assets_floor(&e, shares);
    let id = queue::request(&e, &owner, shares);
    let after = storage::pending_shares(&e);
    cvlr_assert!(shares > 0);
    cvlr_assert!(after == before + shares);
    cvlr_assert!(after >= 0);
    let r = storage::request(&e, id).unwrap();
    cvlr_assert!(r.shares == shares);
    cvlr_assert!(r.assets == quote);
    cvlr_assert!(r.assets >= MIN_REQUEST_ASSETS);
    cvlr_assert!(
        r.unlock_ledger
            == e.ledger()
                .sequence()
                .saturating_add(storage::cancel_delay(&e))
    );
}

/// One `process` call never sets aside more USDC than was liquid when it
/// started, and `liquid_assets` never goes negative.
#[rule]
pub fn process_never_pays_more_than_liquid(e: Env) {
    let max: u32 = nondet();
    let liquid_before = crate::accounting::liquid_assets(&e);
    cvlr_assume!(liquid_before >= 0);
    let reserved_before = storage::reserved_assets(&e);
    cvlr_assume!(reserved_before >= 0 && reserved_before <= MAX_AMOUNT);
    queue::process(&e, max);
    let paid = storage::reserved_assets(&e) - reserved_before;
    cvlr_assert!(paid >= 0);
    cvlr_assert!(paid <= liquid_before);
    cvlr_assert!(crate::accounting::liquid_assets(&e) >= 0);
}

/// Inductive step for `pending_shares >= 0` on `process`: if pending covers
/// the head request (the invariant `pending = sum of live requests`, each
/// positive), it stays non-negative after one step.
#[rule]
pub fn process_keeps_pending_nonneg(e: Env) {
    let (head, _tail) = queue::bounds(&e);
    let before = storage::pending_shares(&e);
    if let Some(r) = storage::request(&e, head) {
        cvlr_assume!(r.shares > 0 && r.shares <= before);
    }
    cvlr_assume!(before >= 0);
    queue::process(&e, 1);
    cvlr_assert!(storage::pending_shares(&e) >= 0);
}

/// Inductive step for `pending_shares >= 0` on `cancel`.
#[rule]
pub fn cancel_keeps_pending_nonneg(e: Env) {
    let id: u64 = nondet();
    let before = storage::pending_shares(&e);
    cvlr_assume!(before >= 0);
    if let Some(r) = storage::request(&e, id) {
        cvlr_assume!(r.shares > 0 && r.shares <= before);
    }
    queue::cancel(&e, id);
    cvlr_assert!(storage::pending_shares(&e) >= 0);
}

/// A processed request is never paid more than the `assets` quoted when it
/// was requested, nor more than its shares are worth at processing: the
/// head entry is paid `min(quote, value now)`, all of it credited to its
/// owner.
#[rule]
pub fn process_pays_at_most_quoted(e: Env) {
    let (head, tail) = queue::bounds(&e);
    cvlr_assume!(head < tail);
    let r = storage::request(&e, head);
    cvlr_assume!(r.is_some());
    let r = r.unwrap();
    let supply = total_supply(&e);
    cvlr_assume!(r.shares > 0 && r.shares <= supply && supply <= MAX_AMOUNT);
    cvlr_assume!(r.assets >= 0 && r.assets <= MAX_AMOUNT);
    let reserved_before = storage::reserved_assets(&e);
    cvlr_assume!(reserved_before >= 0 && reserved_before <= MAX_AMOUNT);
    let claim_before = storage::claimable(&e, &r.owner);
    cvlr_assume!(claim_before >= 0 && claim_before <= MAX_AMOUNT);
    let now = Snapshot::take(&e);
    cvlr_assume!(now.liquid >= 0 && now.liquid <= MAX_AMOUNT);
    cvlr_assume!(now.deployed >= 0 && now.deployed <= MAX_AMOUNT);
    let worth = now.to_assets(&e, r.shares, Rounding::Floor);

    queue::process(&e, 1);

    let paid = storage::reserved_assets(&e) - reserved_before;
    cvlr_assert!(paid >= 0);
    cvlr_assert!(paid <= r.assets);
    cvlr_assert!(paid <= worth);
    cvlr_assert!(storage::claimable(&e, &r.owner) - claim_before == paid);
}

/// Reachability for the rule above: a head request can be paid less than
/// its quote (a loss after the request reaches queued shares).
#[rule]
pub fn process_can_pay_below_quote(e: Env) {
    let (head, _tail) = queue::bounds(&e);
    let r = storage::request(&e, head);
    cvlr_assume!(r.is_some());
    let r = r.unwrap();
    cvlr_assume!(r.shares > 0 && r.assets > 0 && r.assets <= MAX_AMOUNT);
    let reserved_before = storage::reserved_assets(&e);
    cvlr_assume!(reserved_before >= 0 && reserved_before <= MAX_AMOUNT);
    queue::process(&e, 1);
    let paid = storage::reserved_assets(&e) - reserved_before;
    cvlr_satisfy!(paid > 0 && paid < r.assets);
}

/// `cancel` is refused while `ledger < unlock_ledger` (requested + the
/// cancel delay in force when it was requested).
#[rule]
pub fn cancel_refused_before_delay(e: Env) {
    let id: u64 = nondet();
    let r = storage::request(&e, id);
    cvlr_assume!(r.is_some());
    let r = r.unwrap();
    cvlr_assume!(e.ledger().sequence() < r.unlock_ledger);
    queue::cancel(&e, id);
    cvlr_assert!(false); // unreachable: cancel must have panicked
}

/// Reachability: once the delay has passed, a request can be cancelled.
#[rule]
pub fn cancel_possible_after_delay(e: Env) {
    let id: u64 = nondet();
    let r = storage::request(&e, id);
    cvlr_assume!(r.is_some());
    let r = r.unwrap();
    cvlr_assume!(r.shares > 0 && r.shares <= storage::pending_shares(&e));
    queue::cancel(&e, id);
    cvlr_satisfy!(storage::request(&e, id).is_none());
}

/// The owner cannot set a cancel delay above one day.
#[rule]
pub fn cancel_delay_bounded(e: Env) {
    let ledgers: u32 = nondet();
    AgamaVaultContract::set_cancel_delay(&e, ledgers);
    cvlr_assert!(ledgers <= MAX_CANCEL_DELAY_LEDGERS);
    cvlr_assert!(storage::cancel_delay(&e) == ledgers);
}

/// While paused every `max_*` view returns 0 (and does not revert).
#[rule]
pub fn max_views_zero_when_paused(e: Env) {
    cvlr_assume!(pausable::paused(&e));
    let who = nondet_address();
    cvlr_assert!(AgamaVault::max_deposit(&e, who.clone()) == 0);
    cvlr_assert!(AgamaVault::max_mint(&e, who.clone()) == 0);
    cvlr_assert!(AgamaVault::max_withdraw(&e, who.clone()) == 0);
    cvlr_assert!(AgamaVault::max_redeem(&e, who) == 0);
}

/// Exits are queue-only: the synchronous `max_*` views are always 0.
#[rule]
pub fn sync_exits_closed(e: Env) {
    let who = nondet_address();
    cvlr_assert!(AgamaVault::max_withdraw(&e, who.clone()) == 0);
    cvlr_assert!(AgamaVault::max_redeem(&e, who) == 0);
}

/// SEP-41 `burn`: the supply falls by exactly the amount burned, and the
/// queue's books (escrowed shares, USDC owed to claims) do not move.
#[rule]
pub fn burn_lowers_supply_by_amount(e: Env) {
    let from = nondet_address();
    let amount = amount();
    let supply = total_supply(&e);
    let pending = storage::pending_shares(&e);
    let reserved = storage::reserved_assets(&e);
    AgamaVaultContract::burn(e.clone(), from, amount);
    cvlr_assert!(total_supply(&e) == supply - amount);
    cvlr_assert!(storage::pending_shares(&e) == pending);
    cvlr_assert!(storage::reserved_assets(&e) == reserved);
}

/// `burn_from` moves the books the same way as `burn`.
#[rule]
pub fn burn_from_lowers_supply_by_amount(e: Env) {
    let spender = nondet_address();
    let from = nondet_address();
    let amount = amount();
    let supply = total_supply(&e);
    let pending = storage::pending_shares(&e);
    AgamaVaultContract::burn_from(e.clone(), spender, from, amount);
    cvlr_assert!(total_supply(&e) == supply - amount);
    cvlr_assert!(storage::pending_shares(&e) == pending);
}

// ------------------------------------------------------------ vacuity guards

/// Reachability: `burn` can succeed.
#[rule]
pub fn burn_reachable(e: Env) {
    let from = nondet_address();
    let amount = amount();
    cvlr_assume!(amount > 0);
    AgamaVaultContract::burn(e, from, amount);
    cvlr_satisfy!(true);
}

/// Reachability: a stored request can be read (the queue rules that assume
/// one are not vacuous).
#[rule]
pub fn request_readable(e: Env) {
    let id: u64 = nondet();
    let r = storage::request(&e, id);
    cvlr_satisfy!(r.is_some());
}

/// Reachability: `request` can succeed.
#[rule]
pub fn request_reachable(e: Env) {
    let owner = nondet_address();
    let shares: i128 = nondet();
    queue::request(&e, &owner, shares);
    cvlr_satisfy!(true);
}

/// Reachability: `cancel` of a stored request can succeed.
#[rule]
pub fn cancel_reachable(e: Env) {
    let id: u64 = nondet();
    queue::cancel(&e, id);
    cvlr_satisfy!(true);
}

/// Reachability: `process` can pay a request.
#[rule]
pub fn process_pays_reachable(e: Env) {
    let reserved_before = storage::reserved_assets(&e);
    queue::process(&e, 1);
    cvlr_satisfy!(storage::reserved_assets(&e) > reserved_before);
}
