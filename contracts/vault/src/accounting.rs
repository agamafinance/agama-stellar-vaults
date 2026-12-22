//! Valuation, conversions and liquidity.
//!
//! `total_assets` is a stored number: the last settled valuation, plus or
//! minus what entered or left at that valuation since. It never moves because
//! a price moved or because someone sent USDC to the vault; only a settlement
//! brings those in. What the assets are worth on-chain right now is
//! [`live_valuation`]: it bounds the proposals and nothing else.
//!
//! The vault holds USDC of three owners, counted apart:
//!
//! - `pending_assets`: deposit requests not settled yet, still the
//!   depositors';
//! - `reserved_assets`: settled redemptions not claimed yet, already the
//!   leavers';
//! - the rest, [`liquid_assets`]: the holders'. Only this can be allocated.

use agama_interfaces::AllocationEngineViewClient;
use soroban_sdk::{panic_with_error, token, Env};
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};
use stellar_tokens::{
    fungible::total_supply::total_supply,
    vault::{Vault, VaultTokenError},
};

use crate::{storage, State};

/// Fixed-point scale of a price per share.
pub const PPS_SCALE: i128 = 1_000_000_000_000;

/// Below this share price (as a fraction of par) the vault counts as written
/// off and synchronous deposits close: a deposit priced at almost nothing
/// would capture any recovery. A bare `total == 0` test is reopened by one
/// stroop.
pub const IMPAIRED_PRICE_DEN: i128 = 100;

/// A price: `assets` for `supply` shares, with the virtual offset of one unit
/// on both sides (OpenZeppelin's formula, decimals offset 0).
#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub assets: i128,
    pub supply: i128,
}

impl Price {
    /// The stored valuation and the current supply.
    pub fn stored(e: &Env) -> Self {
        Price {
            assets: total_assets(e),
            supply: total_supply(e),
        }
    }

    pub fn to_shares(self, e: &Env, assets: i128, rounding: Rounding) -> i128 {
        if assets < 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
        }
        mul_div_with_rounding(e, assets, self.supply + 1, self.assets + 1, rounding)
    }

    pub fn to_assets(self, e: &Env, shares: i128, rounding: Rounding) -> i128 {
        if shares < 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        mul_div_with_rounding(e, shares, self.assets + 1, self.supply + 1, rounding)
    }

    /// Price per share scaled by [`PPS_SCALE`], rounded down.
    pub fn per_share(self, e: &Env) -> i128 {
        self.to_assets(e, PPS_SCALE, Rounding::Floor)
    }

    pub fn impaired(self) -> bool {
        self.supply > 0 && self.assets.saturating_mul(IMPAIRED_PRICE_DEN) < self.supply
    }
}

/// The settled valuation. Once the vault is closed no valuation follows: the
/// assets are the USDC left for the holders, so what still comes home after
/// the closing reaches them.
pub fn total_assets(e: &Env) -> i128 {
    match storage::state(e) {
        State::Closed => liquid_assets(e).max(0),
        _ => storage::total_assets(e),
    }
}

/// USDC on the vault that belongs to the holders.
pub fn liquid_assets(e: &Env) -> i128 {
    let balance =
        token::Client::new(e, &Vault::query_asset(e)).balance(&e.current_contract_address());
    balance - storage::pending_assets(e) - storage::reserved_assets(e)
}

/// Value of the capital deployed through the Allocation Engine, at the oracle
/// price. Panics when an adapter cannot value itself (stale or halted feed).
fn deployed_assets(e: &Env) -> i128 {
    match storage::engine(e) {
        Some(engine) => AllocationEngineViewClient::new(e, &engine).total_value(),
        None => 0,
    }
}

/// What the holders' assets are worth on-chain now. With no share out there
/// is no holder: USDC sent to an empty vault counts only once someone holds
/// it, so it cannot set the price of the first deposit.
pub fn live_valuation(e: &Env) -> i128 {
    if total_supply(e) == 0 {
        return 0;
    }
    liquid_assets(e) + deployed_assets(e)
}

/// What the unsettled redemption requests are worth, rounded up, at the live
/// valuation. `deployed` comes from the caller: the engine or an adapter,
/// which the vault cannot call back while they are on the stack.
fn owed_given(e: &Env, liquid: i128, deployed: i128) -> i128 {
    Price {
        assets: (liquid + deployed).max(0),
        supply: total_supply(e),
    }
    .to_assets(e, storage::pending_shares(e), Rounding::Ceil)
}

/// Liquid USDC the redemption requests do not need: what may leave for the
/// engine. Exits are served before capital leaves.
pub fn free_liquidity_given(e: &Env, deployed: i128) -> i128 {
    let liquid = liquid_assets(e);
    (liquid - owed_given(e, liquid, deployed)).max(0)
}

/// What the redemption requests need beyond the liquid USDC.
pub fn queue_shortfall_given(e: &Env, deployed: i128) -> i128 {
    let liquid = liquid_assets(e);
    (owed_given(e, liquid, deployed) - liquid).max(0)
}
