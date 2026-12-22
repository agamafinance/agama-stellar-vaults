//! Valuations and settlements.
//!
//! 1. [`propose`]: the valuation manager proposes the total assets. The
//!    proposal is checked against the live valuation and the guardrails, and
//!    freezes every request made so far; later ones join the next epoch.
//! 2. [`settle`]: the settler confirms the same number. It becomes
//!    `total_assets`, fees are taken, and the chosen sides are settled at that
//!    price: deposits first, whose USDC then counts for the redemptions.
//!
//! Requests are settled in bulk. A deposit epoch costs the same for one
//! request as for a thousand; a request is priced when it is claimed. Only
//! the picks of the standby pool are walked one by one.
//!
//! No token leaves the vault here: redemptions are set aside in
//! `reserved_assets`, so an account that cannot receive USDC blocks nobody.

use soroban_sdk::{contracttype, panic_with_error, Address, Env, Vec};
use stellar_contract_utils::math::Rounding;
use stellar_tokens::fungible::{
    burnable::emit_burn,
    total_supply::{decrease_total_supply, total_supply, TotalSupply},
    Base,
};

use crate::{
    accounting::{self, Price},
    events::{DepositsSettled, RedeemPicked, RedeemsSettled, ValuationProposed, ValuationSettled},
    fees::{self, FeeKind, BPS, YEAR},
    requests,
    storage::{self, SettleData, Side},
    SettleMode, State, VaultError,
};

/// Bounds on the change of the price per share since the last settlement,
/// basis points a year. A `lower_rate` of 0 or more allows no decrease.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Guardrails {
    pub upper_rate: u32,
    pub lower_rate: i32,
}

pub const DEFAULT_GUARDRAILS: Guardrails = Guardrails {
    upper_rate: 10_000,
    lower_rate: -5_000,
};
pub const DEFAULT_NAV_GAP_BPS: u32 = 50;

/// Part of a controller's standby redemption to settle: (controller, shares).
pub type Pick = (Address, i128);

/// Largest valuation accepted (10^20 USDC): with the cross-check off, a
/// number near the integer limit would make every later conversion overflow.
pub const MAX_TOTAL_ASSETS: i128 = 1_000_000_000_000_000_000_000_000_000;

// ---------------------------------------------------------------- checks

/// The proposal must be within `max_nav_gap_bps` of the live valuation. A
/// vault without shares is worth nothing to anyone, whatever sits on it.
fn check_nav_gap(e: &Env, total_assets: i128) {
    let gap = storage::max_nav_gap_bps(e) as i128;
    if total_supply(e) == 0 {
        if total_assets != 0 {
            panic_with_error!(e, VaultError::NavGapExceeded);
        }
        return;
    }
    if gap >= BPS {
        return;
    }
    let live = accounting::live_valuation(e);
    if (total_assets - live).abs() * BPS > gap * live {
        panic_with_error!(e, VaultError::NavGapExceeded);
    }
}

/// Whether the price per share may go from `current` to `next` in `elapsed`
/// seconds. No time elapsed: no change.
pub fn compliant(g: &Guardrails, current: i128, next: i128, elapsed: u64) -> bool {
    if elapsed == 0 {
        return next == current;
    }
    let change = (next - current) * BPS * YEAR;
    let unit = current * elapsed as i128;
    change <= unit * g.upper_rate as i128 && change >= unit * g.lower_rate as i128
}

fn check_guardrails(e: &Env, total_assets: i128) {
    let current = Price::stored(e);
    // nobody holds a share: no price to protect (the first valuation too)
    if !storage::guardrails_active(e) || current.supply == 0 {
        return;
    }
    let next = Price {
        assets: total_assets,
        supply: current.supply,
    };
    let elapsed = e
        .ledger()
        .timestamp()
        .saturating_sub(storage::last_settlement(e));
    if !compliant(
        &storage::guardrails(e),
        current.per_share(e),
        next.per_share(e),
        elapsed,
    ) {
        panic_with_error!(e, VaultError::GuardrailsViolated);
    }
}

pub fn is_valid(e: &Env) -> bool {
    e.ledger().timestamp() < storage::expiration(e)
}

// ---------------------------------------------------------------- proposal

/// Freezes the requests made so far. Safe to repeat: a new proposal takes in
/// what came after the last one.
fn freeze(e: &Env) {
    let assets = storage::pending_assets(e);
    if assets > 0 {
        let epoch = storage::deposit_epoch(e);
        storage::set_epoch_settle(e, epoch, storage::deposit_settle_id(e));
        storage::set_deposit_epoch(e, epoch + 2);
    }
    storage::set_frozen_assets(e, assets);
    let batch = storage::batch_shares(e);
    if storage::pending_shares(e) > 0 {
        let epoch = storage::redeem_epoch(e);
        storage::set_epoch_settle(e, epoch, storage::redeem_settle_id(e));
        storage::set_redeem_epoch(e, epoch + 2);
    }
    storage::set_frozen_shares(e, batch);
}

/// `by_owner`: the owner may leave the guardrails, never the cross-check.
pub fn propose(e: &Env, total_assets: i128, by_owner: bool) {
    if storage::state(e) == State::Closed {
        panic_with_error!(e, VaultError::VaultClosed);
    }
    // While the valuation is fresh, synchronous operations change
    // `total_assets`; the settled number would erase them.
    if is_valid(e) {
        panic_with_error!(e, VaultError::ValuationFresh);
    }
    if !(0..=MAX_TOTAL_ASSETS).contains(&total_assets) {
        panic_with_error!(e, VaultError::InvalidAmount);
    }
    check_nav_gap(e, total_assets);
    if !by_owner {
        check_guardrails(e, total_assets);
    }
    freeze(e);
    storage::set_proposed(e, Some(total_assets));
    ValuationProposed {
        total_assets,
        deposit_epoch: storage::deposit_epoch(e),
        redeem_epoch: storage::redeem_epoch(e),
        by_owner,
    }
    .publish(e);
}

// ---------------------------------------------------------------- settlement

/// Makes the proposed number the valuation and takes the fees on it. The
/// cross-check runs again: a proposal left pending while the assets moved is
/// not settled at the old price.
fn apply(e: &Env, total_assets: i128) {
    match storage::proposed(e) {
        None => panic_with_error!(e, VaultError::NoProposal),
        Some(p) if p != total_assets => panic_with_error!(e, VaultError::WrongValuation),
        _ => {}
    }
    check_nav_gap(e, total_assets);
    let previous = storage::total_assets(e);
    let now = e.ledger().timestamp();
    storage::set_total_assets(e, total_assets);
    storage::set_proposed(e, None);
    storage::set_last_settlement(e, now);
    let expiration = if storage::async_only(e) {
        0
    } else {
        now + storage::lifespan(e)
    };
    storage::set_expiration(e, expiration);
    fees::take(e, previous);
    ValuationSettled {
        total_assets,
        expiration,
    }
    .publish(e);
}

fn settle_deposits(e: &Env) {
    let assets = storage::frozen_assets(e);
    if assets == 0 {
        return;
    }
    let price = Price::stored(e);
    // Shares at almost nothing would take any recovery from the holders. The
    // proposal can be settled without this side, and the depositors leave.
    if price.impaired() {
        panic_with_error!(e, VaultError::NoAssets);
    }
    let rate = storage::fee_rates(e).entry;
    let shares = price.to_shares(e, assets, Rounding::Floor);
    let fee = fees::part_of(e, shares, rate);
    let id = storage::deposit_settle_id(e);
    let epoch = storage::deposit_epoch(e) - 2;
    storage::set_settle_data(
        e,
        id,
        &SettleData {
            total_assets: price.assets,
            total_supply: price.supply,
            assets,
            shares,
            fee_bps: rate,
            settled_at: e.ledger().timestamp(),
        },
    );
    // in custody until each controller claims its part
    TotalSupply::mint(e, &e.current_contract_address(), shares - fee);
    fees::mint(e, FeeKind::Entry, fee, rate);
    storage::set_total_assets(e, price.assets + assets);
    storage::set_pending_assets(e, storage::pending_assets(e) - assets);
    storage::set_frozen_assets(e, 0);
    storage::set_deposit_settle_id(e, id + 2);
    storage::set_deposit_settled(e, epoch);
    DepositsSettled {
        settle_id: id,
        epoch,
        total_assets: price.assets + assets,
        total_supply: price.supply + shares,
        assets,
        shares,
    }
    .publish(e);
}

/// Settles `shares` of redemptions at the stored price: burned, their USDC
/// reserved, or everything reverts when the liquid USDC does not cover them.
/// Returns the settlement, already stored.
fn settle_redeems(e: &Env, shares: i128) -> (u64, SettleData) {
    let price = Price::stored(e);
    let rate = storage::fee_rates(e).exit;
    let fee = fees::part_of(e, shares, rate);
    let assets = price.to_assets(e, shares - fee, Rounding::Floor);
    if assets > accounting::liquid_assets(e) {
        panic_with_error!(e, VaultError::InsufficientLiquidity);
    }
    let id = storage::redeem_settle_id(e);
    let epoch = storage::redeem_epoch(e) - 2;
    let data = SettleData {
        total_assets: price.assets,
        total_supply: price.supply,
        assets,
        shares,
        fee_bps: rate,
        settled_at: e.ledger().timestamp(),
    };
    storage::set_settle_data(e, id, &data);
    let vault = e.current_contract_address();
    Base::update(e, Some(&vault), None, shares);
    decrease_total_supply(e, shares);
    emit_burn(e, &vault, shares);
    fees::mint(e, FeeKind::Exit, fee, rate);
    storage::set_total_assets(e, price.assets - assets);
    storage::set_reserved_assets(e, storage::reserved_assets(e) + assets);
    storage::set_redeem_settle_id(e, id + 2);
    storage::set_redeem_settled(e, epoch);
    RedeemsSettled {
        settle_id: id,
        epoch,
        total_assets: price.assets - assets,
        total_supply: price.supply - shares + fee,
        assets,
        shares,
    }
    .publish(e);
    (id, data)
}

/// The shares picked, after checking the order (strictly ascending, so no
/// controller twice) and each pick against a request frozen by the proposal.
fn check_picks(e: &Env, picks: &Vec<Pick>) -> i128 {
    let open = storage::redeem_epoch(e);
    let mut previous: Option<Address> = None;
    let mut total = 0i128;
    for (controller, shares) in picks.iter() {
        if previous.is_some_and(|p| controller <= p) {
            panic_with_error!(e, VaultError::PicksNotSorted);
        }
        let waiting = storage::request(e, Side::Redeem, &controller)
            .filter(|r| r.standby && r.epoch != open)
            .map_or(0, |r| r.amount);
        if shares <= 0 || shares > waiting {
            panic_with_error!(e, VaultError::InvalidPick);
        }
        total += shares;
        previous = Some(controller);
    }
    total
}

/// Prices each pick into its controller's claim; what was not picked keeps
/// waiting, with its place.
fn apply_picks(e: &Env, picks: &Vec<Pick>, settle_id: u64, data: &SettleData) {
    for (controller, shares) in picks.iter() {
        let mut r = storage::request(e, Side::Redeem, &controller).unwrap();
        r.amount -= shares;
        if r.amount > 0 {
            storage::set_request(e, Side::Redeem, &controller, Some(&r));
        } else {
            requests::drop_request(e, Side::Redeem, &controller);
        }
        let assets = data.assets_for(e, shares);
        let mut claim = storage::claim(e, Side::Redeem, &controller);
        claim.assets += assets;
        claim.shares += shares;
        storage::set_claim(e, Side::Redeem, &controller, Some(&claim));
        RedeemPicked {
            controller,
            settle_id,
            shares,
            assets,
            remaining: r.amount,
        }
        .publish(e);
    }
}

pub fn settle(e: &Env, total_assets: i128, mode: SettleMode, picks: Vec<Pick>) {
    if storage::state(e) != State::Open {
        panic_with_error!(e, VaultError::VaultNotOpen);
    }
    let redeems = matches!(mode, SettleMode::Redeem | SettleMode::Both);
    if !redeems && !picks.is_empty() {
        panic_with_error!(e, VaultError::InvalidPick);
    }
    apply(e, total_assets);
    if matches!(mode, SettleMode::Deposit | SettleMode::Both) {
        settle_deposits(e);
    }
    if redeems {
        let batch = storage::frozen_shares(e);
        let picked = check_picks(e, &picks);
        if batch + picked > 0 {
            let (id, data) = settle_redeems(e, batch + picked);
            storage::set_batch_shares(e, storage::batch_shares(e) - batch);
            storage::set_frozen_shares(e, 0);
            storage::set_standby_shares(e, storage::standby_shares(e) - picked);
            apply_picks(e, &picks, id, &data);
        }
    }
}

// ---------------------------------------------------------------- closing

/// Takes the last requests in under the pending proposal, if there is one;
/// without one, the next proposal freezes them.
pub fn initiate_closing(e: &Env) {
    if storage::state(e) != State::Open {
        panic_with_error!(e, VaultError::VaultNotOpen);
    }
    if storage::proposed(e).is_some() {
        freeze(e);
    }
    storage::set_state(e, State::Closing);
}

/// The final settlement: both sides and the whole standby pool, in bulk. The
/// USDC on the vault must cover every share left, so nothing still deployed
/// is paid by the last holders to leave.
pub fn close(e: &Env, total_assets: i128) {
    if storage::state(e) != State::Closing {
        panic_with_error!(e, VaultError::VaultNotClosing);
    }
    apply(e, total_assets);
    // A closing vault has no settlement without the deposits: in a written-off
    // one they are left out, and can be cancelled once it is closed.
    if !Price::stored(e).impaired() {
        settle_deposits(e);
    }
    // No request is accepted while closing: the pending proposal froze all.
    let shares = storage::pending_shares(e);
    if shares > 0 {
        let (id, _) = settle_redeems(e, shares);
        storage::set_closing_settle_id(e, id);
        storage::set_batch_shares(e, 0);
        storage::set_frozen_shares(e, 0);
        storage::set_standby_shares(e, 0);
    }
    if accounting::liquid_assets(e) < storage::total_assets(e) {
        panic_with_error!(e, VaultError::InsufficientLiquidity);
    }
    storage::set_expiration(e, 0);
    storage::set_state(e, State::Closed);
}
