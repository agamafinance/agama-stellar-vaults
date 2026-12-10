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

fn to_shares(e: &Env, assets: i128, rounding: Rounding) -> i128 {
    if assets < 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
    }
    if assets == 0 {
        return 0;
    }
    let supply = total_supply(e) + 1; // virtual offset 10^0
    let assets_total = AgamaVault::total_assets(e) + 1;
    mul_div_with_rounding(e, assets, supply, assets_total, rounding)
}

fn to_assets(e: &Env, shares: i128, rounding: Rounding) -> i128 {
    if shares < 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
    }
    if shares == 0 {
        return 0;
    }
    let supply = total_supply(e) + 1;
    let assets_total = AgamaVault::total_assets(e) + 1;
    mul_div_with_rounding(e, shares, assets_total, supply, rounding)
}

/// Liquid USDC not already spoken for by queued requests, valued at today's
/// price and rounded up. Synchronous exits and releases to the engine draw
/// only on this, so the queue is always served first, while a small request
/// cannot close the door on everyone else.
pub fn free_liquidity(e: &Env) -> i128 {
    free_liquidity_given(e, deployed_assets(e))
}

/// Same, with the engine's value supplied by the caller (the engine itself,
/// which the vault cannot call back while it is the one calling).
pub fn free_liquidity_given(e: &Env, deployed: i128) -> i128 {
    let liquid = liquid_assets(e);
    (liquid - owed_given(e, liquid, deployed)).max(0)
}

/// What the queue is owed beyond the vault's liquid assets.
pub fn queue_shortfall_given(e: &Env, deployed: i128) -> i128 {
    let liquid = liquid_assets(e);
    (owed_given(e, liquid, deployed) - liquid).max(0)
}

/// Current value of the shares waiting in the queue, rounded up.
fn owed_given(e: &Env, liquid: i128, deployed: i128) -> i128 {
    let pending = storage::pending_shares(e);
    if pending == 0 {
        return 0;
    }
    mul_div_with_rounding(
        e,
        pending,
        liquid + deployed + 1,
        total_supply(e) + 1,
        Rounding::Ceil,
    )
}

/// Deposits close if every asset has been written off while shares are still
/// out: a new deposit would be priced at nothing and capture any recovery.
fn check_deposit(e: &Env) {
    if deposits_closed(e) {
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
        check_deposit(e);
        let shares = to_shares(e, assets, Rounding::Floor);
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
        check_deposit(e);
        let assets = to_assets(e, shares, Rounding::Ceil);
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
        let owned = to_assets(e, Vault::balance(e, &owner), Rounding::Floor);
        owned.min(free_liquidity(e))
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
        if assets > Self::max_withdraw(e, owner.clone()) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxWithdraw);
        }
        let shares = to_shares(e, assets, Rounding::Ceil);
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        shares
    }

    fn max_redeem(e: &Env, owner: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        let balance = Vault::balance(e, &owner);
        let liquid_shares = to_shares(e, free_liquidity(e), Rounding::Floor);
        let shares = balance.min(liquid_shares);
        if to_assets(e, shares, Rounding::Floor) == 0 {
            return 0;
        }
        shares
    }

    fn preview_redeem(e: &Env, shares: i128) -> i128 {
        to_assets(e, shares, Rounding::Floor)
    }

    fn redeem(e: &Env, shares: i128, receiver: Address, owner: Address, operator: Address) -> i128 {
        operator.require_auth();
        if shares <= 0 {
            panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
        }
        if shares > Self::max_redeem(e, owner.clone()) {
            panic_with_error!(e, VaultTokenError::VaultExceededMaxRedeem);
        }
        let assets = to_assets(e, shares, Rounding::Floor);
        if assets == 0 {
            panic_with_error!(e, VaultTokenError::VaultZeroAssets);
        }
        Vault::withdraw_internal(e, &receiver, &owner, assets, shares, &operator);
        emit_withdraw(e, &operator, &receiver, &owner, assets, shares);
        emit_burn(e, &owner, shares);
        assets
    }
}
