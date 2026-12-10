//! The vault contract type: OpenZeppelin's `Vault` with Agama's accounting.
//!
//! [`AgamaVault`] implements `VaultOverrides`, the hook the OpenZeppelin
//! `FungibleVault` trait routes every SEP-56 call through. The conversion
//! formula is OpenZeppelin's, unchanged (virtual offset, explicit rounding);
//! it is restated here only because the library version reads
//! `total_assets` as the vault's own balance, and Agama's assets include the
//! capital deployed through the Allocation Engine.

use agama_interfaces::AllocationEngineViewClient;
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
}

impl Snapshot {
    pub fn take(e: &Env) -> Self {
        Self::with_deployed(e, deployed_assets(e))
    }

    /// With the engine's value supplied by the caller (the engine or an
    /// adapter, which the vault cannot call back while they are on the stack).
    pub fn with_deployed(e: &Env, deployed: i128) -> Self {
        Snapshot {
            liquid: liquid_assets(e),
            deployed,
            supply: total_supply(e),
        }
    }

    pub fn total(&self) -> i128 {
        self.liquid + self.deployed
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
    if s.impaired() {
        panic_with_error!(e, VaultError::NoAssets);
    }
}

/// Below this share price (assets per share, as a fraction) the vault counts as
/// written off: deposits and queue processing close. A bare `total <= 0` test
/// is reopened by donating one stroop; 1% of par is not cheap to fake, and a
/// real write-down is done with the vault paused anyway.
pub const IMPAIRED_PRICE_DEN: i128 = 100;

pub fn deposits_closed(e: &Env) -> bool {
    impaired(total_supply(e), AgamaVault::total_assets(e))
}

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
        liquid_assets(e) + deployed_assets(e)
    }

    fn convert_to_shares(e: &Env, assets: i128) -> i128 {
        to_shares(e, assets, Rounding::Floor)
    }

    fn convert_to_assets(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Floor)
    }

    fn max_deposit(e: &Env, _receiver: Address) -> i128 {
        if pausable::paused(e) || deposits_closed(e) {
            0
        } else {
            i128::MAX
        }
    }

    fn preview_deposit(e: &Env, assets: i128) -> i128 {
        to_shares(e, assets, Rounding::Floor)
    }

    fn deposit(e: &Env, assets: i128, receiver: Address, from: Address, operator: Address) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        if assets <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
        }
        storage::bump_instance(e);
        let snap = Snapshot::take(e);
        check_deposit(e, &snap);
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
        if pausable::paused(e) || deposits_closed(e) {
            0
        } else {
            i128::MAX
        }
    }

    fn preview_mint(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Ceil)
    }

    fn mint(e: &Env, shares: i128, receiver: Address, from: Address, operator: Address) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        if shares <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        storage::bump_instance(e);
        let snap = Snapshot::take(e);
        check_deposit(e, &snap);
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
        max_withdraw_at(e, &Snapshot::take(e), &owner)
    }

    fn preview_withdraw(e: &Env, assets: i128) -> i128 {
        to_shares(e, assets, Rounding::Ceil)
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
        let snap = Snapshot::take(e);
        if pausable::paused(e) || assets > max_withdraw_at(e, &snap, &owner) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxWithdraw);
        }
        let shares = snap.to_shares(e, assets, Rounding::Ceil);
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        shares
    }

    fn max_redeem(e: &Env, owner: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        max_redeem_at(e, &Snapshot::take(e), &owner)
    }

    fn preview_redeem(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Floor)
    }

    fn redeem(e: &Env, shares: i128, receiver: Address, owner: Address, operator: Address) -> i128 {
        operator.require_auth();
        if shares <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        storage::bump_instance(e);
        let snap = Snapshot::take(e);
        if pausable::paused(e) || shares > max_redeem_at(e, &snap, &owner) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxRedeem);
        }
        let assets = snap.to_assets(e, shares, Rounding::Floor);
        if assets == 0 {
            panic_with_error!(e, VaultTokenError::VaultZeroAssets);
        }
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        assets
    }
}

fn max_withdraw_at(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    let owned = s.to_assets(e, Vault::balance(e, owner), Rounding::Floor);
    owned.min(s.free(e))
}

fn max_redeem_at(e: &Env, s: &Snapshot, owner: &Address) -> i128 {
    let balance = Vault::balance(e, owner);
    let liquid_shares = s.to_shares(e, s.free(e), Rounding::Floor);
    let shares = balance.min(liquid_shares);
    if s.to_assets(e, shares, Rounding::Floor) == 0 {
        return 0;
    }
    shares
}
