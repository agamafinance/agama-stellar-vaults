//! The vault contract type: OpenZeppelin's `Vault` with Agama's accounting.
//!
//! [`AgamaVault`] implements `VaultOverrides`, the hook the OpenZeppelin
//! `FungibleVault` trait routes every SEP-56 call through. The conversion
//! formula is OpenZeppelin's, unchanged (virtual offset, explicit rounding);
//! it is restated here only because the library version reads
//! `total_assets` as the vault's own balance, and Agama's assets include the
//! capital deployed through the Allocation Engine.

use agama_interfaces::{AllocationEngineViewClient, Side, BPS};
use soroban_sdk::{panic_with_error, token, Address, Env};
use stellar_contract_utils::{
    math::{i128_fixed_point::mul_div_with_rounding, Rounding},
    pausable,
};
use stellar_tokens::{
    fungible::{
        burnable::emit_burn,
        emit_mint,
        total_supply::{total_supply, TotalSupplyOverrides},
        ContractOverrides,
    },
    vault::{emit_deposit, emit_withdraw, Vault, VaultOverrides, VaultTokenError},
};

use crate::{storage, VaultError};

pub struct AgamaVault;

impl ContractOverrides for AgamaVault {
    fn decimals(e: &Env) -> u32 {
        Vault::decimals(e)
    }
}

impl TotalSupplyOverrides for AgamaVault {}

/// USDC on the vault that is not owed to processed redemptions.
pub fn liquid_assets(e: &Env) -> i128 {
    let balance =
        token::Client::new(e, &Vault::query_asset(e)).balance(&e.current_contract_address());
    balance - storage::reserved_assets(e)
}

/// Value of the capital deployed through the Allocation Engine.
pub fn deployed_assets(e: &Env) -> i128 {
    match storage::engine(e) {
        Some(engine) => AllocationEngineViewClient::new(e, &engine).total_value(),
        None => 0,
    }
}

/// The vault's state for one call: valuing it means a call into the engine
/// and every adapter (and their oracles), so it is done once per entry point
/// and every conversion and limit in that call reads the same numbers.
pub struct Snapshot {
    pub liquid: i128,
    pub deployed: i128,
    pub supply: i128,
    /// Queue surplus not released yet (`held_surplus`).
    pub held: i128,
}

/// Over how long the gap between a capped queue payment and the shares'
/// value is released to the remaining holders.
pub const SURPLUS_RELEASE_SECS: u64 = 7 * 86_400;

/// What is left of the queue surplus, released linearly, and never more than
/// half the gross assets: the surplus belongs to the remaining holders, so a
/// loss must not let it make a solvent vault read as written off (tenth-pass
/// review). A real surplus is a week's gain on a queued request (about 0.1%
/// of it): the cap binds only when that request is hundreds of times the
/// rest of the vault (stateful fuzz F-D found a tenth too tight).
pub fn held_surplus(e: &Env) -> i128 {
    held_surplus_of(e, liquid_assets(e) + deployed_assets(e))
}

/// `held_surplus` for a known gross (`liquid + deployed`).
pub fn held_surplus_of(e: &Env, gross: i128) -> i128 {
    raw_held_surplus(e).min(gross.max(0) / 2)
}

fn raw_held_surplus(e: &Env) -> i128 {
    let Some((amount, start, end)) = storage::queue_surplus(e) else {
        return 0;
    };
    let now = e.ledger().timestamp();
    if now >= end || end <= start {
        return 0;
    }
    amount
        .checked_mul((end - now) as i128)
        .map_or(amount, |v| v / (end - start) as i128)
}

/// Adds `amount` to the held surplus. The merged release ends at the
/// amount-weighted average of the remainder's end and a full
/// `SURPLUS_RELEASE_SECS` for the new part: a tiny addition barely moves it,
/// so cheap capped requests cannot keep postponing the release (tenth pass).
pub fn hold_surplus(e: &Env, amount: i128) {
    let now = e.ledger().timestamp();
    let rem = raw_held_surplus(e);
    let rem_left = storage::queue_surplus(e).map_or(0, |s| s.2.saturating_sub(now)) as i128;
    let total = rem + amount;
    let left = if total > 0 {
        (rem.saturating_mul(rem_left) + amount.saturating_mul(SURPLUS_RELEASE_SECS as i128)) / total
    } else {
        0
    };
    storage::set_queue_surplus(e, (total, now, now + (left.max(1) as u64)));
}

/// Before a deposit or mint: when the cap binds, the stored surplus is cut to
/// what is held now (same end), so the deposit's own assets cannot raise the
/// cap and lift the held part back up. Otherwise a deposit of `a` added only
/// `a/2` to the total while shares were minted at the old price, and the
/// depositor read as worth half the deposit until the release (Certora
/// Sunbeam, `deposit_never_impairs`). Nothing is released by the cut: the
/// held part, and so the share price, is unchanged.
fn pin_held_surplus(e: &Env, s: &Snapshot) {
    if let Some((_, _, end)) = storage::queue_surplus(e) {
        if raw_held_surplus(e) > s.held {
            storage::set_queue_surplus(e, (s.held, e.ledger().timestamp(), end));
        }
    }
}

impl Snapshot {
    pub fn take(e: &Env) -> Self {
        Self::with_deployed(e, deployed_assets(e))
    }

    /// Valued for a trade on `side`, refusing prices older than `max_age`
    /// (docs/NAV_PROTECTION.md): deposits on the entry side, exits on the
    /// exit side, so a wrong price cannot favour either at the expense of the
    /// holders who stay.
    pub fn take_side(e: &Env, side: Side, max_age: u64) -> Self {
        let deployed = match storage::engine(e) {
            Some(engine) => AllocationEngineViewClient::new(e, &engine).value_for(&side, &max_age),
            None => 0,
        };
        Self::with_deployed(e, deployed)
    }

    /// Same for the `max_*` views, which must not revert: `None` when the
    /// engine cannot value (stale for `max_age`, halted).
    pub fn try_take_side(e: &Env, side: Side, max_age: u64) -> Option<Self> {
        let deployed = match storage::engine(e) {
            Some(engine) => {
                match AllocationEngineViewClient::new(e, &engine).try_value_for(&side, &max_age) {
                    Ok(Ok(v)) => v,
                    _ => return None,
                }
            }
            None => 0,
        };
        Some(Self::with_deployed(e, deployed))
    }

    /// With the engine's value supplied by the caller (the engine or an
    /// adapter, which the vault cannot call back while they are on the stack).
    pub fn with_deployed(e: &Env, deployed: i128) -> Self {
        Snapshot {
            liquid: liquid_assets(e),
            deployed,
            supply: total_supply(e),
            held: held_surplus_of(e, liquid_assets(e) + deployed),
        }
    }

    pub fn total(&self) -> i128 {
        (self.liquid + self.deployed - self.held).max(0)
    }

    pub fn to_shares(&self, e: &Env, assets: i128, rounding: Rounding) -> i128 {
        if assets < 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
        }
        if assets == 0 {
            return 0;
        }
        // virtual offset 10^0 on both sides
        mul_div_with_rounding(e, assets, self.supply + 1, self.total() + 1, rounding)
    }

    pub fn to_assets(&self, e: &Env, shares: i128, rounding: Rounding) -> i128 {
        if shares < 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        if shares == 0 {
            return 0;
        }
        mul_div_with_rounding(e, shares, self.total() + 1, self.supply + 1, rounding)
    }

    /// Current value of the shares waiting in the queue, rounded up.
    pub fn owed(&self, e: &Env) -> i128 {
        let pending = storage::pending_shares(e);
        if pending == 0 {
            return 0;
        }
        mul_div_with_rounding(
            e,
            pending,
            self.total() + 1,
            self.supply + 1,
            Rounding::Ceil,
        )
    }

    pub fn free(&self, e: &Env) -> i128 {
        (self.liquid - self.owed(e)).max(0)
    }

    pub fn impaired(&self) -> bool {
        impaired(self.supply, self.total())
    }
}

fn to_shares(e: &Env, assets: i128, rounding: Rounding) -> i128 {
    Snapshot::take(e).to_shares(e, assets, rounding)
}

fn to_assets(e: &Env, shares: i128, rounding: Rounding) -> i128 {
    Snapshot::take(e).to_assets(e, shares, rounding)
}

/// Liquid USDC not already spoken for by queued requests, valued at today's
/// price and rounded up. Synchronous exits and releases to the engine draw
/// only on this, so the queue is always served first, while a small request
/// cannot close the door on everyone else.
/// The engine's value is supplied by the caller (the engine itself, which
/// the vault cannot call back while it is the one calling).
pub fn free_liquidity_given(e: &Env, deployed: i128) -> i128 {
    Snapshot::with_deployed(e, deployed).free(e)
}

/// What the queue is owed beyond the vault's liquid assets.
pub fn queue_shortfall_given(e: &Env, deployed: i128) -> i128 {
    let s = Snapshot::with_deployed(e, deployed);
    (s.owed(e) - s.liquid).max(0)
}

/// Deposits close if every asset has been written off while shares are still
/// out: a new deposit would be priced at nothing and capture any recovery.
fn check_deposit(e: &Env, s: &Snapshot) {
    if storage::deposits_closed(e) {
        panic_with_error!(e, VaultError::DepositsClosed);
    }
    if s.impaired() {
        panic_with_error!(e, VaultError::NoAssets);
    }
}

/// Below this share price (assets per share, as a fraction) the vault counts as
/// written off: deposits and queue processing close. A bare `total <= 0` test
/// is reopened by donating one stroop; 1% of par is not cheap to fake, and a
/// real write-down is done with the vault paused anyway.
pub const IMPAIRED_PRICE_DEN: i128 = 100;

pub fn impaired(supply: i128, total: i128) -> bool {
    supply > 0 && total.saturating_mul(IMPAIRED_PRICE_DEN) < supply
}

impl AgamaVault {
    pub fn convert_to_assets_floor(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Floor)
    }
}

impl VaultOverrides for AgamaVault {
    fn total_assets(e: &Env) -> i128 {
        let gross = liquid_assets(e) + deployed_assets(e);
        (gross - held_surplus_of(e, gross)).max(0)
    }

    fn convert_to_shares(e: &Env, assets: i128) -> i128 {
        to_shares(e, assets, Rounding::Floor)
    }

    fn convert_to_assets(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Floor)
    }

    fn max_deposit(e: &Env, _receiver: Address) -> i128 {
        deposit_limit(e)
    }

    fn preview_deposit(e: &Env, assets: i128) -> i128 {
        entry(e).to_shares(e, assets, Rounding::Floor)
    }

    fn deposit(e: &Env, assets: i128, receiver: Address, from: Address, operator: Address) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        if assets <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
        }
        storage::bump_instance(e);
        let snap = entry(e);
        check_deposit(e, &snap);
        pin_held_surplus(e, &snap);
        let shares = snap.to_shares(e, assets, Rounding::Floor);
        if shares == 0 {
            panic_with_error!(e, VaultTokenError::VaultZeroShares);
        }
        Vault::deposit_internal(e, &receiver, assets, shares, &from, &operator);
        emit_deposit(e, &operator, &from, &receiver, assets, shares);
        // SEP-41 trail: share balances can be rebuilt from token events alone.
        emit_mint(e, &receiver, shares);
        shares
    }

    fn max_mint(e: &Env, _receiver: Address) -> i128 {
        deposit_limit(e)
    }

    fn preview_mint(e: &Env, shares: i128) -> i128 {
        entry(e).to_assets(e, shares, Rounding::Ceil)
    }

    fn mint(e: &Env, shares: i128, receiver: Address, from: Address, operator: Address) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        if shares <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        storage::bump_instance(e);
        let snap = entry(e);
        check_deposit(e, &snap);
        pin_held_surplus(e, &snap);
        let assets = snap.to_assets(e, shares, Rounding::Ceil);
        Vault::deposit_internal(e, &receiver, assets, shares, &from, &operator);
        emit_deposit(e, &operator, &from, &receiver, assets, shares);
        // SEP-41 trail: share balances can be rebuilt from token events alone.
        emit_mint(e, &receiver, shares);
        assets
    }

    fn max_withdraw(e: &Env, owner: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        try_exit(e).map_or(0, |s| max_withdraw_at(e, &s, &owner))
    }

    fn preview_withdraw(e: &Env, assets: i128) -> i128 {
        exit(e).to_shares(e, gross_of(e, assets), Rounding::Ceil)
    }

    fn withdraw(
        e: &Env,
        assets: i128,
        receiver: Address,
        owner: Address,
        operator: Address,
    ) -> i128 {
        operator.require_auth();
        if assets <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
        }
        storage::bump_instance(e);
        let snap = exit(e);
        if pausable::paused(e) || assets > max_withdraw_at(e, &snap, &owner) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxWithdraw);
        }
        // `assets` reach the receiver; the fee on top stays in the vault
        let gross = gross_of(e, assets);
        spend_flow(e, &snap, &owner, gross);
        let shares = snap.to_shares(e, gross, Rounding::Ceil);
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        shares
    }

    fn max_redeem(e: &Env, owner: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        try_exit(e).map_or(0, |s| max_redeem_at(e, &s, &owner))
    }

    fn preview_redeem(e: &Env, shares: i128) -> i128 {
        net_of(e, exit(e).to_assets(e, shares, Rounding::Floor))
    }

    fn redeem(e: &Env, shares: i128, receiver: Address, owner: Address, operator: Address) -> i128 {
        operator.require_auth();
        if shares <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        storage::bump_instance(e);
        let snap = exit(e);
        if pausable::paused(e) || shares > max_redeem_at(e, &snap, &owner) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxRedeem);
        }
        let gross = snap.to_assets(e, shares, Rounding::Floor);
        spend_flow(e, &snap, &owner, gross);
        // the fee stays in the vault: the holders who stay keep it
        let assets = net_of(e, gross);
        if assets == 0 {
            panic_with_error!(e, VaultTokenError::VaultZeroAssets);
        }
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        assets
    }
}

/// Gross value an owner can take out instantly: their shares' value, the
/// free liquidity and both rolling budgets, whichever is lowest.
fn instant_gross(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    let owned = s.to_assets(e, Vault::balance(e, owner), Rounding::Floor);
    owned.min(instant_room(e, s, owner))
}

/// Free liquidity and both rolling budgets, whichever is lowest.
fn instant_room(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    let (global, user) = flow_left(e, s, owner);
    s.free(e).min(global).min(user).max(0)
}

fn max_withdraw_at(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    net_of(e, instant_gross(e, s, owner))
}

fn max_redeem_at(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    let balance = Vault::balance(e, owner);
    let liquid_shares = s.to_shares(e, instant_room(e, s, owner), Rounding::Floor);
    let shares = balance.min(liquid_shares);
    if net_of(e, s.to_assets(e, shares, Rounding::Floor)) == 0 {
        return 0;
    }
    shares
}

// ------------------------------------------------ NAV protection (docs/NAV_PROTECTION.md)

/// Deposits: the entry valuation, prices at most `trade_max_age` old.
fn entry(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Entry, storage::limits(e).trade_max_age)
}

/// Instant exits: the exit valuation, prices at most `trade_max_age` old.
fn exit(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Exit, storage::limits(e).trade_max_age)
}

fn try_exit(e: &Env) -> Option<Snapshot> {
    Snapshot::try_take_side(e, Side::Exit, storage::limits(e).trade_max_age)
}

/// Queue processing: the exit valuation, prices at most `queue_max_age` old.
pub fn queue_snapshot(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Exit, storage::limits(e).queue_max_age)
}

/// What the owner receives for `gross` of value: the fee, rounded up, stays.
pub fn net_of(e: &Env, gross: i128) -> i128 {
    let fee = storage::limits(e).fee_bps as i128;
    if gross <= 0 || fee == 0 {
        return gross.max(0);
    }
    gross - mul_div_with_rounding(e, gross, fee, BPS, Rounding::Ceil)
}

/// Value that must leave for `net` to reach the owner after the fee.
pub fn gross_of(e: &Env, net: i128) -> i128 {
    let fee = storage::limits(e).fee_bps as i128;
    if net <= 0 || fee == 0 {
        return net.max(0);
    }
    let mut gross = mul_div_with_rounding(e, net, BPS, BPS - fee, Rounding::Ceil);
    while net_of(e, gross) < net {
        gross += 1;
    }
    gross
}

/// Budget left in a rolling day: `cap` refills linearly over 24 h.
fn left(cap: i128, flow: (i128, u64), now: u64) -> i128 {
    cap - used_now(cap, flow, now)
}

/// What still counts of past exits: it decays at `cap` a day, or faster when
/// more was used than the cap is now (the vault shrank), so a full day
/// always clears it.
fn used_now(cap: i128, flow: (i128, u64), now: u64) -> i128 {
    let rate = cap.max(flow.0);
    let refill = rate.saturating_mul(now.saturating_sub(flow.1).min(DAY) as i128) / DAY as i128;
    (flow.0 - refill).max(0)
}

const DAY: u64 = 86_400;

/// (vault-wide, per-owner) caps for the rolling day, in USDC. Measured on
/// the vault before today's instant exits (`total + used`), so a large exit
/// does not shrink the budget of the ones after it.
fn caps(e: &Env, s: &Snapshot, l: &storage::Limits, now: u64) -> (i128, i128) {
    // fixed point: the cap depends on the base, which includes what is used
    // under the previous cap; one step from the stored flow is enough since
    // refill only lowers `used`
    let (used, at) = storage::global_flow(e);
    let base0 = s.total().saturating_add(used);
    let g0 = base0.saturating_mul(l.global_bps as i128) / BPS;
    let base = s.total().saturating_add(used_now(g0, (used, at), now));
    (
        base.saturating_mul(l.global_bps as i128) / BPS,
        base.saturating_mul(l.user_bps as i128) / BPS,
    )
}

/// (vault-wide, per-owner) instant-exit budget left now.
pub fn flow_left(e: &Env, s: &Snapshot, owner: &Address) -> (i128, i128) {
    let l = storage::limits(e);
    let now = e.ledger().timestamp();
    let (g, u) = caps(e, s, &l, now);
    (
        left(g, storage::global_flow(e), now),
        left(u, storage::user_flow(e, owner), now),
    )
}

/// Records an instant exit of `gross` against both budgets (checked by the
/// caller through `max_*_at`).
fn spend_flow(e: &Env, s: &Snapshot, owner: &Address, gross: i128) {
    let l = storage::limits(e);
    let now = e.ledger().timestamp();
    let (g, u) = caps(e, s, &l, now);
    storage::set_global_flow(e, (used_now(g, storage::global_flow(e), now) + gross, now));
    storage::set_user_flow(
        e,
        owner,
        (used_now(u, storage::user_flow(e, owner), now) + gross, now),
    );
}

/// 0 while paused, impaired, or when the vault cannot be valued for a deposit
/// (the entry price is stale for `trade_max_age`); never reverts.
fn deposit_limit(e: &Env) -> i128 {
    if pausable::paused(e) || storage::deposits_closed(e) {
        return 0;
    }
    match Snapshot::try_take_side(e, Side::Entry, storage::limits(e).trade_max_age) {
        Some(s) if !s.impaired() => i128::MAX,
        _ => 0,
    }
}
