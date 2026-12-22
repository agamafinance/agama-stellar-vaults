//! Operations paid at once, at the stored valuation: synchronous deposits and
//! redemptions while the valuation is fresh, and the exit from a closed vault.

use soroban_sdk::{panic_with_error, token, Address, Env};
use stellar_contract_utils::{math::Rounding, pausable};
use stellar_tokens::{
    fungible::{
        burnable::emit_burn,
        total_supply::{decrease_total_supply, TotalSupply},
        Base,
    },
    vault::{emit_deposit, emit_withdraw, Vault, VaultTokenError},
};

use crate::{
    accounting::{self, Price},
    events::HaircutTaken,
    fees::{self, FeeKind},
    requests, settlement, storage, State, SyncMode, VaultError,
};

// ---------------------------------------------------------------- gates

fn mode_allows(e: &Env, deposit: bool) -> bool {
    match storage::sync_mode(e) {
        SyncMode::Both => true,
        SyncMode::SyncDeposit => deposit,
        SyncMode::SyncRedeem => !deposit,
        SyncMode::None => false,
    }
}

/// Refuses unless the mode allows this side and the valuation is fresh. A
/// pending proposal closes both sides too: the number about to be settled
/// does not know what would enter or leave now.
fn check(e: &Env, deposit: bool) {
    if storage::state(e) != State::Open {
        panic_with_error!(e, VaultError::VaultNotOpen);
    }
    if !mode_allows(e, deposit) {
        panic_with_error!(e, VaultError::SyncNotAllowed);
    }
    if !settlement::is_valid(e) {
        panic_with_error!(e, VaultError::ValuationExpired);
    }
    if storage::proposed(e).is_some() {
        panic_with_error!(e, VaultError::ProposalPending);
    }
}

/// Same test for the views, which do not revert.
fn allowed(e: &Env, deposit: bool) -> bool {
    !pausable::paused(e)
        && storage::state(e) == State::Open
        && mode_allows(e, deposit)
        && settlement::is_valid(e)
        && storage::proposed(e).is_none()
}

pub fn deposit_allowed(e: &Env) -> bool {
    allowed(e, true) && !Price::stored(e).impaired()
}

pub fn redeem_allowed(e: &Env) -> bool {
    allowed(e, false)
}

// ---------------------------------------------------------------- deposit

/// (shares minted to the receiver, fee shares)
fn quote_deposit(e: &Env, assets: i128) -> (i128, i128) {
    let shares = Price::stored(e).to_shares(e, assets, Rounding::Floor);
    let fee = fees::part_of(e, shares, storage::fee_rates(e).entry);
    (shares - fee, fee)
}

pub fn preview_deposit(e: &Env, assets: i128) -> i128 {
    if !deposit_allowed(e) {
        return 0;
    }
    quote_deposit(e, assets).0
}

pub fn deposit(e: &Env, assets: i128, receiver: &Address, from: &Address) -> i128 {
    check(e, true);
    if assets <= 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
    }
    if Price::stored(e).impaired() {
        panic_with_error!(e, VaultError::NoAssets);
    }
    if assets < storage::min_deposit(e) {
        panic_with_error!(e, VaultError::BelowMinDeposit);
    }
    requests::check_cap(e, assets);
    let (shares, fee) = quote_deposit(e, assets);
    if shares == 0 {
        panic_with_error!(e, VaultTokenError::VaultZeroShares);
    }
    token::Client::new(e, &Vault::query_asset(e)).transfer(
        from,
        e.current_contract_address(),
        &assets,
    );
    storage::set_total_assets(e, storage::total_assets(e) + assets);
    TotalSupply::mint(e, receiver, shares);
    fees::mint(e, FeeKind::Entry, fee, storage::fee_rates(e).entry);
    emit_deposit(e, from, from, receiver, assets, shares);
    shares
}

// ---------------------------------------------------------------- redeem

struct RedeemQuote {
    fee: i128,
    haircut: i128,
    /// Paid out.
    assets: i128,
    /// What the shares are worth without the haircut: leaves `total_assets`,
    /// so the share price does not move. The next valuation finds the haircut
    /// still on the vault, and the other holders get it.
    value: i128,
}

fn quote_redeem(e: &Env, shares: i128) -> RedeemQuote {
    let rates = storage::fee_rates(e);
    let price = Price::stored(e);
    let fee = fees::part_of(e, shares, rates.exit);
    let haircut = fees::part_of(e, shares - fee, rates.haircut);
    RedeemQuote {
        fee,
        haircut,
        assets: price.to_assets(e, shares - fee - haircut, Rounding::Floor),
        value: price.to_assets(e, shares - fee, Rounding::Floor),
    }
}

pub fn preview_redeem(e: &Env, shares: i128) -> i128 {
    if !redeem_allowed(e) {
        return 0;
    }
    quote_redeem(e, shares).assets
}

/// Burns from a holder's own balance.
fn burn(e: &Env, owner: &Address, shares: i128) {
    Base::update(e, Some(owner), None, shares);
    decrease_total_supply(e, shares);
    emit_burn(e, owner, shares);
}

fn send_usdc(e: &Env, to: &Address, assets: i128) {
    if assets > accounting::liquid_assets(e) {
        panic_with_error!(e, VaultError::InsufficientLiquidity);
    }
    if assets > 0 {
        token::Client::new(e, &Vault::query_asset(e)).transfer(
            &e.current_contract_address(),
            to,
            &assets,
        );
    }
}

pub fn redeem(
    e: &Env,
    shares: i128,
    receiver: &Address,
    owner: &Address,
    min_assets: i128,
) -> i128 {
    check(e, false);
    if shares <= 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
    }
    let rates = storage::fee_rates(e);
    let q = quote_redeem(e, shares);
    if q.assets < min_assets {
        panic_with_error!(e, VaultError::BelowMinAssets);
    }
    burn(e, owner, shares);
    storage::set_total_assets(e, storage::total_assets(e) - q.value);
    fees::mint(e, FeeKind::Exit, q.fee, rates.exit);
    send_usdc(e, receiver, q.assets);
    if q.haircut > 0 {
        HaircutTaken {
            owner: owner.clone(),
            shares: q.haircut,
            bps: rates.haircut,
        }
        .publish(e);
    }
    emit_withdraw(e, owner, receiver, owner, q.assets, shares);
    q.assets
}

// ---------------------------------------------------------------- closed vault

/// USDC a holder's `shares` are worth once the vault is closed.
pub fn closed_assets(e: &Env, shares: i128) -> i128 {
    let fee = fees::part_of(e, shares, storage::fee_rates(e).exit);
    Price::stored(e).to_assets(e, shares - fee, Rounding::Floor)
}

/// (gross shares, fee part of them) that pay `assets` once closed.
fn closed_shares(e: &Env, assets: i128) -> (i128, i128) {
    let net = Price::stored(e).to_shares(e, assets, Rounding::Ceil);
    let gross = fees::gross_of(e, net, storage::fee_rates(e).exit);
    (gross, gross - net)
}

/// Pays a holder of a closed vault from its own balance, without a request.
/// Someone else needs to be its operator or to hold its allowance.
fn exit(
    e: &Env,
    (shares, fee): (i128, i128),
    assets: i128,
    receiver: &Address,
    owner: &Address,
    operator: &Address,
) {
    pausable::when_not_paused(e);
    if operator != owner && !storage::is_operator(e, owner, operator) {
        Base::spend_allowance(e, owner, operator, shares);
    }
    burn(e, owner, shares);
    fees::mint(e, FeeKind::Exit, fee, storage::fee_rates(e).exit);
    send_usdc(e, receiver, assets);
    emit_withdraw(e, operator, receiver, owner, assets, shares);
}

pub fn closed_redeem(
    e: &Env,
    shares: i128,
    receiver: &Address,
    owner: &Address,
    operator: &Address,
) -> i128 {
    if shares <= 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
    }
    let assets = closed_assets(e, shares);
    let fee = fees::part_of(e, shares, storage::fee_rates(e).exit);
    exit(e, (shares, fee), assets, receiver, owner, operator);
    assets
}

pub fn closed_withdraw(
    e: &Env,
    assets: i128,
    receiver: &Address,
    owner: &Address,
    operator: &Address,
) -> i128 {
    if assets <= 0 {
        panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
    }
    let gross = closed_shares(e, assets);
    exit(e, gross, assets, receiver, owner, operator);
    gross.0
}
