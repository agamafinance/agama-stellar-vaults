//! The vault contract type: OpenZeppelin's `Vault` with Agama's accounting.
//!
//! [`AgamaVault`] implements `VaultOverrides`, the hook the OpenZeppelin
//! `FungibleVault` trait routes every SEP-56 call through. The conversion
//! formula is OpenZeppelin's, unchanged (virtual offset, explicit rounding);
//! it is restated here only because the library version reads
//! `total_assets` as the vault's own balance, and Agama's assets include the
//! capital deployed through the Allocation Engine.

use agama_interfaces::{AllocationEngineViewClient, Side};
use soroban_sdk::{panic_with_error, token, Address, Env};
use stellar_contract_utils::{
    math::{i128_fixed_point::mul_div_with_rounding, Rounding},
    pausable,
};
use stellar_tokens::{
    fungible::{
        emit_mint,
        total_supply::{total_supply, TotalSupplyOverrides},
        ContractOverrides,
    },
    vault::{emit_deposit, Vault, VaultOverrides, VaultTokenError},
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
        // The entry snapshot is gross (`held` 0): the cap is measured here.
        let held = held_surplus_of(e, s.liquid + s.deployed);
        if raw_held_surplus(e) > held {
            storage::set_queue_surplus(e, (held, e.ledger().timestamp(), end));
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
    ///
    /// The entry side is valued gross of the held queue surplus: like the
    /// raw price adapters value an entry at, a depositor pays for the part
    /// still being released and does not collect it from the holders who
    /// carried the request (audit 2026-12-21: a deposit right after
    /// `process_redeems` took 1,497.75 USDC from them on a 2M vault).
    pub fn take_side(e: &Env, side: Side, max_age: u64) -> Self {
        let deployed = match storage::engine(e) {
            Some(engine) => AllocationEngineViewClient::new(e, &engine).value_for(&side, &max_age),
            None => 0,
        };
        Self::with_deployed(e, deployed).for_side(side)
    }

    fn for_side(mut self, side: Side) -> Self {
        if matches!(side, Side::Entry) {
            self.held = 0;
        }
        self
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
        Some(Self::with_deployed(e, deployed).for_side(side))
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
/// price and rounded up. Releases to the engine draw only on this, so the
/// queue is always served first, while a small request cannot close the door
/// on everyone else.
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

    // Exits are queue-only (`request_redeem`, ERC-7540 style): nothing leaves
    // the vault at once, so a wrong price can never be cashed out on the spot
    // at the expense of the holders who stay, and the capital stays deployed.
    // The SEP-56 synchronous exit surface stays, as the standard requires,
    // reporting 0 and refusing.

    fn max_withdraw(_e: &Env, _owner: Address) -> i128 {
        0
    }

    /// Shares a queued request for `assets` would need at today's exit price
    /// (the queue then pays the lower of this and the price at processing).
    fn preview_withdraw(e: &Env, assets: i128) -> i128 {
        exit(e).to_shares(e, assets, Rounding::Ceil)
    }

    fn withdraw(
        e: &Env,
        _assets: i128,
        _receiver: Address,
        _owner: Address,
        _operator: Address,
    ) -> i128 {
        panic_with_error!(e, VaultError::QueueOnly)
    }

    fn max_redeem(_e: &Env, _owner: Address) -> i128 {
        0
    }

    /// What `shares` are worth at today's exit price: the quote a queued
    /// request records (paid the lower of this and the price at processing).
    fn preview_redeem(e: &Env, shares: i128) -> i128 {
        exit(e).to_assets(e, shares, Rounding::Floor)
    }

    fn redeem(
        e: &Env,
        _shares: i128,
        _receiver: Address,
        _owner: Address,
        _operator: Address,
    ) -> i128 {
        panic_with_error!(e, VaultError::QueueOnly)
    }
}

// ------------------------------------------------ NAV protection (docs/NAV_PROTECTION.md)

/// Deposits: the entry valuation, prices at most `trade_max_age` old.
fn entry(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Entry, storage::limits(e).trade_max_age)
}

/// Exit previews: the exit valuation, prices at most `trade_max_age` old.
fn exit(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Exit, storage::limits(e).trade_max_age)
}

/// Queue processing: the exit valuation, prices at most `queue_max_age` old.
pub fn queue_snapshot(e: &Env) -> Snapshot {
    Snapshot::take_side(e, Side::Exit, storage::limits(e).queue_max_age)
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
