//! Requests, cancellations and claims.
//!
//! A request waits in its controller's one [`Request`] record per side. When
//! its settlement happened, the request turns into a [`Claim`]: the assets and
//! shares it is worth at that settlement's price, fee taken off. The turn is
//! made the next time the record is touched ([`position`]); a picked
//! redemption is priced by the settlement itself. So a controller can hold a
//! claim and, beside it, the part of a redemption that still waits, and two
//! picks at two prices are each paid at their own.
//!
//! Nothing here moves the share price: requests and claims only move USDC and
//! shares the vault already counts as someone's.

use soroban_sdk::{panic_with_error, token, Address, Env};
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};
use stellar_tokens::{
    fungible::{emit_transfer, Base},
    vault::{emit_deposit, emit_withdraw, Vault, VaultTokenError},
};

use crate::{
    accounting::{self, Price},
    events::{DepositCancelled, DepositRequested, RedeemCancelled, RedeemRequested},
    fees, index,
    storage::{self, Claim, Request, SettleData, Side},
    State, VaultError,
};

// ---------------------------------------------------------------- records

impl SettleData {
    fn price(&self) -> Price {
        Price {
            assets: self.total_assets,
            supply: self.total_supply,
        }
    }

    /// Net shares for `assets` deposited in this settlement.
    pub fn shares_for(&self, e: &Env, assets: i128) -> i128 {
        let shares = self.price().to_shares(e, assets, Rounding::Floor);
        shares - fees::part_of(e, shares, self.fee_bps)
    }

    /// Net assets for `shares` redeemed in this settlement.
    pub fn assets_for(&self, e: &Env, shares: i128) -> i128 {
        let net = shares - fees::part_of(e, shares, self.fee_bps);
        self.price().to_assets(e, net, Rounding::Floor)
    }
}

/// The settlement that priced this request, if it was settled.
fn settlement_of(e: &Env, side: Side, r: &Request) -> Option<SettleData> {
    let id = if r.standby {
        // only `close` settles the standby pool in bulk
        if storage::state(e) != State::Closed {
            return None;
        }
        storage::closing_settle_id(e)
    } else {
        let settled = match side {
            Side::Deposit => storage::deposit_settled(e),
            Side::Redeem => storage::redeem_settled(e),
        };
        if r.epoch > settled {
            return None;
        }
        storage::epoch_settle(e, r.epoch).unwrap()
    };
    storage::settle_data(e, id)
}

/// What waits and what can be claimed, for one controller on one side.
pub fn position(e: &Env, side: Side, controller: &Address) -> (Option<Request>, Claim) {
    let mut claim = storage::claim(e, side, controller);
    let request = storage::request(e, side, controller);
    if let Some(r) = &request {
        if let Some(d) = settlement_of(e, side, r) {
            let (assets, shares) = match side {
                Side::Deposit => (r.amount, d.shares_for(e, r.amount)),
                Side::Redeem => (d.assets_for(e, r.amount), r.amount),
            };
            claim.assets += assets;
            claim.shares += shares;
            return (None, claim);
        }
    }
    (request, claim)
}

/// Forgets the stored request: settled, cancelled or picked whole.
pub fn drop_request(e: &Env, side: Side, controller: &Address) {
    if let Some(r) = storage::request(e, side, controller) {
        index::remove(e, side, r.seq);
        storage::set_request(e, side, controller, None);
    }
}

/// A request is frozen while the proposal that froze it is pending: it can
/// then be neither increased nor cancelled. A proposal settled without the
/// request lets it go.
fn frozen(e: &Env, side: Side, r: &Request) -> bool {
    let open = match side {
        Side::Deposit => storage::deposit_epoch(e),
        Side::Redeem => storage::redeem_epoch(e),
    };
    storage::proposed(e).is_some() && r.epoch != open
}

/// Adds `amount` to the controller's open request, or opens one. Returns the
/// request as stored.
///
/// Only the controller, or an owner it approved as operator, makes requests
/// in its name. A controller has one request per side: with one stroop anyone
/// else could take that place, or send it to the back of the line.
fn open(e: &Env, side: Side, controller: &Address, owner: &Address, amount: i128) -> Request {
    if owner != controller && !storage::is_operator(e, controller, owner) {
        panic_with_error!(e, VaultError::NotOperator);
    }
    let (waiting, claim) = position(e, side, controller);
    // An older settled request is claimed first, to its controller.
    if claim.assets > 0 || claim.shares > 0 {
        pay(e, side, controller, controller, owner, claim.clone(), claim);
    }
    let standby = side == Side::Redeem && storage::redeem_cherry_pick(e);
    let mut total = amount;
    if let Some(r) = waiting {
        if frozen(e, side, &r) || r.standby != standby {
            panic_with_error!(e, VaultError::OnlyOneRequest);
        }
        total += r.amount;
    }
    // whatever was stored is settled and claimed, or replaced by the new one
    drop_request(e, side, controller);
    let r = Request {
        amount: total,
        epoch: match side {
            Side::Deposit => storage::deposit_epoch(e),
            Side::Redeem => storage::redeem_epoch(e),
        },
        requested_at: e.ledger().timestamp(),
        standby,
        // increased or new, it goes to the back of the line
        seq: index::push(e, side, controller),
    };
    storage::set_request(e, side, controller, Some(&r));
    r
}

// ---------------------------------------------------------------- requests

/// Refuses a deposit that would take the settled assets and the deposits
/// waiting above the cap.
pub fn check_cap(e: &Env, assets: i128) {
    let held = accounting::total_assets(e) + storage::pending_assets(e);
    if held.saturating_add(assets) > storage::max_cap(e) {
        panic_with_error!(e, VaultError::MaxCapReached);
    }
}

pub fn request_deposit(e: &Env, assets: i128, controller: &Address, owner: &Address) -> u64 {
    if assets <= 0 {
        panic_with_error!(e, VaultError::InvalidAmount);
    }
    check_cap(e, assets);
    let r = open(e, Side::Deposit, controller, owner, assets);
    if r.amount < storage::min_deposit(e) {
        panic_with_error!(e, VaultError::BelowMinDeposit);
    }
    token::Client::new(e, &Vault::query_asset(e)).transfer(
        owner,
        e.current_contract_address(),
        &assets,
    );
    storage::set_pending_assets(e, storage::pending_assets(e) + assets);
    DepositRequested {
        controller: controller.clone(),
        owner: owner.clone(),
        epoch: r.epoch,
        assets,
    }
    .publish(e);
    r.epoch
}

pub fn request_redeem(e: &Env, shares: i128, controller: &Address, owner: &Address) -> u64 {
    if shares <= 0 {
        panic_with_error!(e, VaultError::InvalidAmount);
    }
    let r = open(e, Side::Redeem, controller, owner, shares);
    if r.amount < storage::min_redeem(e) {
        panic_with_error!(e, VaultError::BelowMinRedeem);
    }
    let vault = e.current_contract_address();
    Base::update(e, Some(owner), Some(&vault), shares);
    emit_transfer(e, owner, &vault, None, shares);
    move_pending_shares(e, r.standby, shares);
    RedeemRequested {
        controller: controller.clone(),
        owner: owner.clone(),
        epoch: r.epoch,
        shares,
        standby: r.standby,
    }
    .publish(e);
    r.epoch
}

fn move_pending_shares(e: &Env, standby: bool, by: i128) {
    if standby {
        storage::set_standby_shares(e, storage::standby_shares(e) + by);
    } else {
        storage::set_batch_shares(e, storage::batch_shares(e) + by);
    }
}

/// Takes the controller's request back out, if it is neither settled nor
/// frozen.
fn withdraw_request(e: &Env, side: Side, controller: &Address) -> Request {
    let (waiting, claim) = position(e, side, controller);
    let Some(r) = waiting else {
        if claim.assets > 0 || claim.shares > 0 {
            panic_with_error!(e, VaultError::RequestNotCancelable);
        }
        panic_with_error!(e, VaultError::RequestNotFound);
    };
    if frozen(e, side, &r) {
        panic_with_error!(e, VaultError::RequestNotCancelable);
    }
    drop_request(e, side, controller);
    r
}

pub fn cancel_deposit(e: &Env, controller: &Address) {
    let r = withdraw_request(e, Side::Deposit, controller);
    storage::set_pending_assets(e, storage::pending_assets(e) - r.amount);
    token::Client::new(e, &Vault::query_asset(e)).transfer(
        &e.current_contract_address(),
        controller,
        &r.amount,
    );
    DepositCancelled {
        controller: controller.clone(),
        epoch: r.epoch,
        assets: r.amount,
    }
    .publish(e);
}

pub fn cancel_redeem(e: &Env, controller: &Address) {
    let r = withdraw_request(e, Side::Redeem, controller);
    move_pending_shares(e, r.standby, -r.amount);
    send_shares(e, controller, r.amount);
    RedeemCancelled {
        controller: controller.clone(),
        epoch: r.epoch,
        shares: r.amount,
    }
    .publish(e);
}

/// Shares out of the vault's custody.
fn send_shares(e: &Env, to: &Address, shares: i128) {
    let vault = e.current_contract_address();
    Base::update(e, Some(&vault), Some(to), shares);
    emit_transfer(e, &vault, to, None, shares);
}

// ---------------------------------------------------------------- claims

/// How much of a claim a call takes.
#[derive(Clone, Copy)]
pub enum Take {
    Assets(i128),
    Shares(i128),
}

/// The part of `claim` a call takes, rounded against the caller. The whole
/// claim is paid whole.
///
/// What the caller gives (assets of a deposit, shares of a redemption) and
/// gets is pro rata of the claim: the amount given rounds up, the amount got
/// rounds down, and the difference stays in the claim.
fn part(e: &Env, side: Side, claim: &Claim, take: Take) -> Claim {
    let pro_rata = |x, y, d, r| {
        if d == 0 {
            0
        } else {
            mul_div_with_rounding(e, x, y, d, r)
        }
    };
    match take {
        Take::Assets(a) => {
            if a <= 0 {
                panic_with_error!(e, VaultTokenError::VaultInvalidAssetsAmount);
            }
            if a > claim.assets {
                panic_with_error!(e, VaultError::ExceedsClaimable);
            }
            let rounding = match side {
                Side::Deposit => Rounding::Floor,
                Side::Redeem => Rounding::Ceil,
            };
            Claim {
                assets: a,
                shares: pro_rata(claim.shares, a, claim.assets, rounding),
            }
        }
        Take::Shares(s) => {
            if s <= 0 {
                panic_with_error!(e, VaultTokenError::VaultInvalidSharesAmount);
            }
            if s > claim.shares {
                panic_with_error!(e, VaultError::ExceedsClaimable);
            }
            let rounding = match side {
                Side::Deposit => Rounding::Ceil,
                Side::Redeem => Rounding::Floor,
            };
            Claim {
                assets: pro_rata(claim.assets, s, claim.shares, rounding),
                shares: s,
            }
        }
    }
}

/// Pays `taken` out of `claim` to `receiver` and stores what is left. Nothing
/// is left once the side the caller gives is used up.
fn pay(
    e: &Env,
    side: Side,
    controller: &Address,
    receiver: &Address,
    operator: &Address,
    claim: Claim,
    taken: Claim,
) {
    let left = Claim {
        assets: claim.assets - taken.assets,
        shares: claim.shares - taken.shares,
    };
    let spent = match side {
        Side::Deposit => left.assets == 0,
        Side::Redeem => left.shares == 0,
    };
    storage::set_claim(e, side, controller, (!spent).then_some(&left));
    match side {
        Side::Deposit => {
            if taken.shares > 0 {
                send_shares(e, receiver, taken.shares);
            }
            emit_deposit(
                e,
                operator,
                controller,
                receiver,
                taken.assets,
                taken.shares,
            );
        }
        Side::Redeem => {
            if taken.assets > 0 {
                storage::set_reserved_assets(e, storage::reserved_assets(e) - taken.assets);
                token::Client::new(e, &Vault::query_asset(e)).transfer(
                    &e.current_contract_address(),
                    receiver,
                    &taken.assets,
                );
            }
            emit_withdraw(
                e,
                operator,
                receiver,
                controller,
                taken.assets,
                taken.shares,
            );
        }
    }
}

/// Claims part or all of what `controller` can claim. `operator` signs. It
/// may be anyone when the claim goes to the controller itself; any other
/// receiver needs the controller or its operator.
pub fn claim(
    e: &Env,
    side: Side,
    take: Take,
    receiver: &Address,
    controller: &Address,
    operator: &Address,
) -> Claim {
    if receiver != controller
        && operator != controller
        && !storage::is_operator(e, controller, operator)
    {
        panic_with_error!(e, VaultError::NotOperator);
    }
    let (waiting, claim) = position(e, side, controller);
    let taken = part(e, side, &claim, take);
    if waiting.is_none() {
        drop_request(e, side, controller);
    }
    pay(
        e,
        side,
        controller,
        receiver,
        operator,
        claim,
        taken.clone(),
    );
    taken
}
