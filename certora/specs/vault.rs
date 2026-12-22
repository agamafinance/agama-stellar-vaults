//! Certora Sunbeam rules for the agUSD vault (`contracts/vault`).
//!
//! Compiled only with `--features certora` (see `certora/justfile`), which
//! adds this module to the vault crate so the rules can reach crate-private
//! items (`accounting::Price`, `requests`, `settlement`, `storage`).
//!
//! Bounds: every amount is assumed in `[0, MAX_AMOUNT]`, 10^17 stroops
//! (10^10 USDC), above any real vault, and small enough that every product
//! in `mul_div_with_rounding` fits in i128, so its I256 fallback, which the
//! prover does not model, is never taken. The I256 path is covered by the
//! property tests up to 10^30.
//!
//! Every conversion of the contract goes through one `Price` (assets,
//! supply), so the share math rules are stated on a `Price`. The state rules
//! run the real entry points.

use cvlr::asserts::{cvlr_assert, cvlr_assume, cvlr_satisfy};
use cvlr::nondet::nondet;
use cvlr_soroban::nondet_address;
use cvlr_soroban_derive::rule;
use soroban_sdk::{Env, Vec};
use stellar_contract_utils::{math::Rounding, pausable};
use stellar_tokens::{fungible::total_supply::total_supply, vault::VaultOverrides};

use crate::{
    accounting::Price,
    fees,
    settlement::{self, compliant, Guardrails},
    storage::{self, SettleData, Side},
    AgamaVault, AgamaVaultContract, SettleMode, MAX_FEE_RATES,
};

const MAX_AMOUNT: i128 = 100_000_000_000_000_000; // 10^17

fn amount() -> i128 {
    let a: i128 = nondet();
    cvlr_assume!((0..=MAX_AMOUNT).contains(&a));
    a
}

fn price() -> Price {
    Price {
        assets: amount(),
        supply: amount(),
    }
}

// ------------------------------------------------------------ rounding

/// `to_shares(Floor) <= to_shares(Ceil) <= to_shares(Floor) + 1`.
#[rule]
pub fn to_shares_floor_le_ceil(e: Env) {
    let p = price();
    let a = amount();
    let lo = p.to_shares(&e, a, Rounding::Floor);
    let hi = p.to_shares(&e, a, Rounding::Ceil);
    cvlr_assert!(lo <= hi);
    cvlr_assert!(hi - lo <= 1);
}

/// `to_assets(Floor) <= to_assets(Ceil) <= to_assets(Floor) + 1`.
#[rule]
pub fn to_assets_floor_le_ceil(e: Env) {
    let p = price();
    let sh = amount();
    let lo = p.to_assets(&e, sh, Rounding::Floor);
    let hi = p.to_assets(&e, sh, Rounding::Ceil);
    cvlr_assert!(lo <= hi);
    cvlr_assert!(hi - lo <= 1);
}

/// Same price, assets -> shares (floor) -> assets (floor) never grows.
#[rule]
pub fn round_trip_assets_never_grows(e: Env) {
    let p = price();
    let a = amount();
    let sh = p.to_shares(&e, a, Rounding::Floor);
    cvlr_assert!(p.to_assets(&e, sh, Rounding::Floor) <= a);
}

/// Same price, shares -> assets (floor) -> shares (floor) never grows.
#[rule]
pub fn round_trip_shares_never_grows(e: Env) {
    let p = price();
    let sh = amount();
    let a = p.to_assets(&e, sh, Rounding::Floor);
    cvlr_assert!(p.to_shares(&e, a, Rounding::Floor) <= sh);
}

/// `a` deposited, then the minted shares redeemed at the price the deposit
/// leaves: at most `a` comes back.
#[rule]
pub fn deposit_then_redeem_never_profits(e: Env) {
    let p = price();
    let a = amount();
    let shares = p.to_shares(&e, a, Rounding::Floor);
    let after = Price {
        assets: p.assets + a,
        supply: p.supply + shares,
    };
    cvlr_assert!(after.to_assets(&e, shares, Rounding::Floor) <= a);
}

/// A redemption of at most the supply never takes more than the assets.
#[rule]
pub fn redeem_never_exceeds_assets(e: Env) {
    let p = price();
    let shares = amount();
    cvlr_assume!(shares <= p.supply);
    cvlr_assert!(p.to_assets(&e, shares, Rounding::Floor) <= p.assets);
}

// ------------------------------------------------------------ settlements

/// Two requests of one settlement: what they are owed one by one never
/// exceeds what the settlement reserved (or minted) for both.
#[rule]
pub fn claims_never_exceed_their_settlement(e: Env) {
    let p = price();
    let fee_bps: u32 = nondet();
    cvlr_assume!(fee_bps <= MAX_FEE_RATES.exit);
    let d = SettleData {
        total_assets: p.assets,
        total_supply: p.supply,
        assets: 0,
        shares: 0,
        fee_bps,
        settled_at: 0,
    };
    let (a, b) = (amount(), amount());
    cvlr_assert!(d.assets_for(&e, a) + d.assets_for(&e, b) <= d.assets_for(&e, a + b));
    cvlr_assert!(d.shares_for(&e, a) + d.shares_for(&e, b) <= d.shares_for(&e, a + b));
}

/// A fee is a part of the amount: never negative, never more than it.
#[rule]
pub fn fee_is_a_part(e: Env) {
    let shares = amount();
    let bps: u32 = nondet();
    cvlr_assume!(bps as i128 <= fees::BPS);
    let fee = fees::part_of(&e, shares, bps);
    cvlr_assert!(fee >= 0);
    cvlr_assert!(fee <= shares);
}

/// A settlement never reserves more than was liquid, with the deposits it
/// settled first.
#[rule]
pub fn settle_never_reserves_more_than_liquid(e: Env) {
    let total: i128 = nondet();
    let liquid = crate::accounting::liquid_assets(&e);
    let deposits = storage::pending_assets(&e);
    let reserved = storage::reserved_assets(&e);
    cvlr_assume!((0..=MAX_AMOUNT).contains(&liquid));
    cvlr_assume!((0..=MAX_AMOUNT).contains(&deposits));
    cvlr_assume!((0..=MAX_AMOUNT).contains(&reserved));
    settlement::settle(&e, total, SettleMode::Both, Vec::new(&e));
    let set_aside = storage::reserved_assets(&e) - reserved;
    cvlr_assert!(set_aside >= 0);
    cvlr_assert!(set_aside <= liquid + deposits);
    cvlr_assert!(crate::accounting::liquid_assets(&e) >= 0);
}

/// Only the pending proposal can be settled, and once.
#[rule]
pub fn settle_consumes_the_proposal(e: Env) {
    let total: i128 = nondet();
    let proposed = storage::proposed(&e);
    settlement::settle(&e, total, SettleMode::None, Vec::new(&e));
    cvlr_assert!(proposed == Some(total));
    cvlr_assert!(storage::proposed(&e).is_none());
}

/// No proposal while synchronous operations may run.
#[rule]
pub fn propose_refused_while_fresh(e: Env) {
    cvlr_assume!(settlement::is_valid(&e));
    settlement::propose(&e, nondet(), nondet());
    cvlr_assert!(false); // unreachable: propose must have panicked
}

/// The guardrails allow no change without time, and widen with it.
#[rule]
pub fn guardrails_widen_with_time(_e: Env) {
    let g = Guardrails {
        upper_rate: nondet(),
        lower_rate: nondet(),
    };
    cvlr_assume!(g.upper_rate <= 1_000_000);
    cvlr_assume!(g.lower_rate <= 0 && g.lower_rate >= -10_000);
    let (current, next) = (amount(), amount());
    let t: u64 = nondet();
    cvlr_assume!(t < 10_000_000_000);
    cvlr_assert!(compliant(&g, current, next, 0) == (current == next));
    if t > 0 && compliant(&g, current, next, t) {
        cvlr_assert!(compliant(&g, current, next, t + 1));
    }
}

// ------------------------------------------------------------ requests

/// A deposit request adds exactly its assets to the pending ones, and
/// nothing to what the holders own.
#[rule]
pub fn request_deposit_is_pending(e: Env) {
    let controller = nondet_address();
    let owner = nondet_address();
    let assets: i128 = nondet();
    let pending = storage::pending_assets(&e);
    cvlr_assume!((0..=MAX_AMOUNT).contains(&pending));
    let total = storage::total_assets(&e);
    crate::requests::request_deposit(&e, assets, &controller, &owner);
    cvlr_assert!(assets > 0);
    cvlr_assert!(storage::pending_assets(&e) == pending + assets);
    cvlr_assert!(storage::total_assets(&e) == total);
}

/// A request frozen by the pending proposal cannot be cancelled.
#[rule]
pub fn frozen_request_not_cancelled(e: Env) {
    let controller = nondet_address();
    let r = storage::request(&e, Side::Deposit, &controller);
    cvlr_assume!(r.is_some());
    cvlr_assume!(storage::proposed(&e).is_some());
    cvlr_assume!(r.unwrap().epoch != storage::deposit_epoch(&e));
    crate::requests::cancel_deposit(&e, &controller);
    cvlr_assert!(false); // unreachable: cancel must have panicked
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

/// SEP-41 `burn`: the supply falls by exactly the amount burned, and the
/// vault's books do not move.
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

// ------------------------------------------------------------ settings

/// No owner call takes a rate above its cap, or the exit rate up.
#[rule]
pub fn fee_rates_bounded(e: Env) {
    let before = storage::fee_rates(&e).exit;
    let rates = fees::FeeRates {
        management: nondet(),
        performance: nondet(),
        entry: nondet(),
        exit: nondet(),
        haircut: nondet(),
    };
    AgamaVaultContract::set_fee_rates(&e, rates);
    let after = storage::fee_rates(&e);
    cvlr_assert!(after.within_caps());
    cvlr_assert!(after.exit <= before);
}

// ------------------------------------------------------------ vacuity guards

/// Reachability: the vault can be impaired at all.
#[rule]
pub fn impaired_reachable(_e: Env) {
    cvlr_satisfy!(price().impaired());
}

/// Reachability: a deposit request can succeed.
#[rule]
pub fn request_reachable(e: Env) {
    let who = nondet_address();
    crate::requests::request_deposit(&e, nondet(), &who, &who);
    cvlr_satisfy!(true);
}

/// Reachability: a settlement can reserve USDC.
#[rule]
pub fn settle_reserves_reachable(e: Env) {
    let reserved = storage::reserved_assets(&e);
    settlement::settle(&e, nondet(), SettleMode::Both, Vec::new(&e));
    cvlr_satisfy!(storage::reserved_assets(&e) > reserved);
}

/// Reachability: `burn` can succeed.
#[rule]
pub fn burn_reachable(e: Env) {
    let from = nondet_address();
    let amount = amount();
    cvlr_assume!(amount > 0);
    AgamaVaultContract::burn(e, from, amount);
    cvlr_satisfy!(true);
}
