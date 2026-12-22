#![no_std]
//! Interfaces shared by the Agama contracts.
//!
//! Nothing in this crate holds state. It declares, once, the shape of every
//! cross-contract call in the system so that each contract depends on an
//! interface rather than on another contract's crate:
//!
//! - [`Sep40Oracle`]: the SEP-40 price feed interface (the one Reflector
//!   implements). The Agama oracle implements it and the adapters consume it.
//! - [`UnlockedPrice`]: the Agama oracle's smoothed read, used for valuation.
//! - [`EntryPrice`]: the Agama oracle's read for deposits (never below the
//!   last price, held up after a fall until it is confirmed).
//! - [`StrategyAdapter`]: the single interface every pool adapter exposes to
//!   the Allocation Engine.
//! - [`AllocationEngineView`]: what the vault reads from the engine.
//! - [`VaultLiquidity`]: what the engine calls on the vault.

use soroban_sdk::{contractclient, contracttype, Address, Env, Symbol, Vec};

// ---------------------------------------------------------------- SEP-40

/// SEP-40 asset identifier.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Asset {
    Stellar(Address),
    Other(Symbol),
}

/// SEP-40 price record.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceData {
    pub price: i128,
    pub timestamp: u64,
}

/// SEP-40 oracle interface (read side).
#[contractclient(name = "Sep40OracleClient")]
pub trait Sep40Oracle {
    fn base(e: Env) -> Asset;
    fn assets(e: Env) -> Vec<Asset>;
    fn decimals(e: Env) -> u32;
    fn resolution(e: Env) -> u32;
    fn price(e: Env, asset: Asset, timestamp: u64) -> Option<PriceData>;
    fn prices(e: Env, asset: Asset, records: u32) -> Option<Vec<PriceData>>;
    fn lastprice(e: Env, asset: Asset) -> Option<PriceData>;
}

/// Agama oracle extension: the last price with its rises released linearly
/// over the feed's `unlock_secs` (falls apply at once). For valuations that
/// must not jump on a known NAV step. `None` exactly when `lastprice` is.
#[contractclient(name = "UnlockedPriceClient")]
pub trait UnlockedPrice {
    fn unlocked_price(e: Env, asset: Asset) -> Option<PriceData>;
    /// Ledger time at which the running release ends (`unlocked_price`
    /// reaches `lastprice`); at or before now when none is running.
    fn unlock_end(e: Env, asset: Asset) -> u64;
    /// Ledger time the feed's target last dropped (0 if never).
    fn last_fall(e: Env, asset: Asset) -> u64;
    /// How many times the feed's target has dropped (or been restored by the
    /// owner). Unlike `last_fall`, it tells a fall in the same ledger as an
    /// earlier event apart from none.
    fn fall_count(e: Env, asset: Asset) -> u64;
}

/// Agama oracle extension for deposits: the price a deposit is valued at,
/// `max(lastprice, entry floor)`. After a fall the floor keeps the price
/// before it until the confirmer accepts the fall (or `floor_secs` pass), so
/// a forged fall cannot mint cheap shares. Never below `lastprice`; `None`
/// exactly when `lastprice` is.
#[contractclient(name = "EntryPriceClient")]
pub trait EntryPrice {
    fn entry_price(e: Env, asset: Asset) -> Option<PriceData>;
}

/// Which side of the vault a valuation is for: deposits are valued high
/// (`Entry`), exits low (`Exit`), so a wrong price cannot move value from the
/// holders who stay to those who come or go.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Exit,
    Entry,
}

// ---------------------------------------------------------------- Adapters

/// The interface every pool adapter exposes. Amounts are in units of the
/// vault asset (USDC).
///
/// `deposit` and `withdraw` are restricted to the Allocation Engine.
#[contractclient(name = "StrategyAdapterClient")]
pub trait StrategyAdapter {
    /// The asset the adapter receives and returns (the vault asset).
    fn asset(e: Env) -> Address;
    /// Current value of everything the adapter holds, in vault-asset units.
    /// Panics if the valuation is stale: an unpriceable position must stop
    /// the vault, not be valued at an arbitrary number.
    fn total_value(e: Env) -> i128;
    /// Value for a trade on `side`, refusing a price older than `max_age`
    /// seconds (the vault's freshness gate). `Exit` is `total_value` with the
    /// tighter age; `Entry` is never below it.
    fn value_for(e: Env, side: Side, max_age: u64) -> i128;
    /// Value that can be returned to the vault right now.
    fn available(e: Env) -> i128;
    /// Called by the engine after it transferred `amount` of the asset to the
    /// adapter.
    fn deposit(e: Env, amount: i128);
    /// Sends `amount` of the asset to `to` (always the vault). Returns the
    /// amount sent.
    fn withdraw(e: Env, amount: i128, to: Address) -> i128;
}

// ---------------------------------------------------------------- Engine / Vault

/// Read side of the Allocation Engine, used by the vault's `total_assets`.
#[contractclient(name = "AllocationEngineViewClient")]
pub trait AllocationEngineView {
    /// Sum of `total_value()` over every registered adapter.
    fn total_value(e: Env) -> i128;
    /// Sum of `value_for(side, max_age)` over every registered adapter.
    fn value_for(e: Env, side: Side, max_age: u64) -> i128;
}

/// What the Allocation Engine is allowed to call on the vault.
#[contractclient(name = "VaultLiquidityClient")]
pub trait VaultLiquidity {
    /// Vault asset that belongs to the holders: what the vault holds, minus
    /// the deposit requests not settled yet and the settled redemptions not
    /// claimed yet.
    fn liquid_assets(e: Env) -> i128;
    /// Liquid assets minus what the redemption requests are worth, given the
    /// engine's `deployed` value (same re-entry reason as `release`).
    fn free_liquidity_given(e: Env, deployed: i128) -> i128;
    /// Moves `amount` of liquid assets to `to`. Engine only. `deployed` is
    /// the engine's `total_value()` as it just computed it: the vault needs it
    /// to price the requested shares and cannot call back into the engine (Soroban
    /// forbids re-entry).
    fn release(e: Env, amount: i128, to: Address, deployed: i128);
}

/// Basis points denominator.
pub const BPS: i128 = 10_000;

// ---------------------------------------------------------------- valuation

/// Value, in vault-asset units, of `units` priced at `price`.
///
/// `price` is the SEP-40 price of one whole unit (10^`unit_decimals`) in the
/// base asset, scaled by 10^`price_decimals`; the result is scaled to
/// 10^`asset_decimals`. Rounds down. Returns `None` on overflow.
pub fn value_of(
    units: i128,
    price: i128,
    unit_decimals: u32,
    price_decimals: u32,
    asset_decimals: u32,
) -> Option<i128> {
    let num = units
        .checked_mul(price)?
        .checked_mul(10i128.checked_pow(asset_decimals)?)?;
    let den = 10i128
        .checked_pow(unit_decimals)?
        .checked_mul(10i128.checked_pow(price_decimals)?)?;
    Some(num / den)
}

#[cfg(test)]
mod spec_props;

#[cfg(test)]
mod tests {
    use super::value_of;

    #[test]
    fn value_of_scales_between_decimals() {
        // 2.5 fund share (6 dp) at 1.04 (7 dp) = 2.6 USDC (7 dp)
        assert_eq!(value_of(2_500_000, 10_400_000, 6, 7, 7), Some(26_000_000));
        assert_eq!(value_of(0, 10_400_000, 6, 7, 7), Some(0));
        assert_eq!(value_of(i128::MAX, 2, 0, 0, 0), None);
    }
}
