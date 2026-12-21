//! Asynchronous redemptions, first in first out.
//!
//! Private credit cannot be sold back in a block, so a holder whose exit
//! exceeds the USDC on hand queues their shares instead:
//!
//! 1. `request` moves the shares into the vault's custody. They stay in the
//!    supply, and record their value: they are paid the lower of that and
//!    their value when processed, so a loss still reaches them but a gain
//!    stays with the holders who carry the risk (released to them over
//!    `accounting::SURPLUS_RELEASE_SECS`, not in one step).
//! 2. `process` walks the queue from the head, at most `max` entries per
//!    call (cancelled ones included). A request is paid at that
//!    moment (capped at its quote), its shares are burned and its USDC is set aside
//!    (`reserved_assets`) and credited to the owner. Processing stops at the
//!    first request the liquidity cannot cover, so order is strict.
//! 3. `claim` pays the owner. Reserved USDC is outside `total_assets` and
//!    cannot be released to the engine.

use soroban_sdk::{contractevent, contracttype, panic_with_error, token, Address, Env};
use stellar_contract_utils::math::{i128_fixed_point::mul_div_with_rounding, Rounding};
use stellar_tokens::{
    fungible::{
        burnable::emit_burn,
        emit_transfer,
        total_supply::{decrease_total_supply, total_supply},
        Base,
    },
    vault::Vault,
};

use crate::{accounting, storage, AgamaVault, VaultError};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemRequest {
    pub owner: Address,
    pub shares: i128,
    /// Ledger from which the request can be cancelled: the cancel delay is
    /// fixed when it is made, so changing the delay never unlocks (or locks)
    /// requests already queued.
    pub unlock_ledger: u32,
    /// Value of the shares when requested (floor). Processing pays the lower
    /// of this and their value then: queued shares stop earning, so waiting
    /// at the head of the queue is not free yield, while a loss still
    /// reaches them.
    pub assets: i128,
    /// Ledger time of the request: once it is `open_after` old, anyone may
    /// pay it (`process_overdue`).
    pub requested_at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemRequested {
    #[topic]
    pub owner: Address,
    pub id: u64,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemCancelled {
    #[topic]
    pub owner: Address,
    pub id: u64,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemProcessed {
    #[topic]
    pub owner: Address,
    pub id: u64,
    pub shares: i128,
    pub assets: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claimed {
    #[topic]
    pub owner: Address,
    pub assets: i128,
}

/// Smallest request the queue takes (1 USDC, 7 decimals), so dust cannot
/// fill it. No exception for a whole small balance: a contract can refill a
/// 1-stroop balance and queue it again many times in one transaction. Smaller
/// positions leave through `redeem` / `withdraw` or the agUSD/USDC pool.
pub const MIN_REQUEST_ASSETS: i128 = 10_000_000;

/// Most requests one `process_redeems` call pays. Each paid request emits
/// two events (376 bytes); mainnet allows 16 KiB of events per transaction,
/// so 43 is the hard ceiling. Callers loop on the return value.
pub const MAX_PAID_PER_CALL: u32 = 40;

/// Default for how long a request stays in the queue (about an hour at 5 s
/// per ledger; the owner sets it within `MAX_CANCEL_DELAY_LEDGERS`): a request/cancel loop would otherwise leave any number of dead
/// slots ahead of honest requests, and a large holder could reserve
/// liquidity for free.
pub const CANCEL_DELAY_LEDGERS: u32 = 720;

/// Ceiling on the cancel delay: one day.
pub const MAX_CANCEL_DELAY_LEDGERS: u32 = 17_280;

pub fn request(e: &Env, owner: &Address, shares: i128) -> u64 {
    if shares <= 0 {
        panic_with_error!(e, VaultError::InvalidAmount);
    }
    let quoted = AgamaVault::convert_to_assets_floor(e, shares);
    if quoted < MIN_REQUEST_ASSETS {
        panic_with_error!(e, VaultError::RequestTooSmall);
    }
    let vault = e.current_contract_address();
    Base::update(e, Some(owner), Some(&vault), shares);
    emit_transfer(e, owner, &vault, None, shares);

    let id = storage::queue_tail(e);
    storage::set_request(
        e,
        id,
        &RedeemRequest {
            owner: owner.clone(),
            shares,
            unlock_ledger: e
                .ledger()
                .sequence()
                .saturating_add(storage::cancel_delay(e)),
            assets: quoted,
            requested_at: e.ledger().timestamp(),
        },
    );
    storage::set_queue_tail(e, id + 1);
    storage::set_pending_shares(e, storage::pending_shares(e) + shares);
    RedeemRequested {
        owner: owner.clone(),
        id,
        shares,
    }
    .publish(e);
    id
}

pub fn cancel(e: &Env, id: u64) {
    let r = storage::request(e, id)
        .unwrap_or_else(|| panic_with_error!(e, VaultError::RequestNotFound));
    r.owner.require_auth();
    if e.ledger().sequence() < r.unlock_ledger {
        panic_with_error!(e, VaultError::RequestLocked);
    }
    let vault = e.current_contract_address();
    Base::update(e, Some(&vault), Some(&r.owner), r.shares);
    emit_transfer(e, &vault, &r.owner, None, r.shares);
    storage::remove_request(e, id);
    storage::set_pending_shares(e, storage::pending_shares(e) - r.shares);
    RedeemCancelled {
        owner: r.owner,
        id,
        shares: r.shares,
    }
    .publish(e);
}

/// Walks the queue. `opened_before`: pay only requests made at or before
/// that time (`process_overdue`), stopping at the first younger one; `None`
/// for the settler, who pays any request.
pub fn process(e: &Env, max: u32, opened_before: Option<u64>) -> u32 {
    let vault = e.current_contract_address();
    let tail = storage::queue_tail(e);
    let mut head = storage::queue_head(e);
    let mut done = 0u32;
    let mut paid = 0u32;
    let mut surplus = 0i128;

    // Valued once per call and carried forward: each entry is priced exactly
    // as `convert_to_assets_floor` would, without re-reading every adapter.
    // Paid at the exit valuation, on a price at most `queue_max_age` old
    // (docs/NAV_PROTECTION.md): a stale price stops processing, the requests
    // keep their place.
    let snap = accounting::queue_snapshot(e);
    let mut supply = total_supply(e);
    let mut total = snap.total();
    let mut liquid = snap.liquid;
    // Nothing is paid while the vault is written off: queued shares would
    // burn for (almost) nothing and the remaining holders would take the
    // recovery. Deposits close on the same test.
    if accounting::impaired(supply, total) {
        return 0;
    }

    // Every entry, cancelled or not, is one step against `max`, and the head
    // is saved whatever stops the loop: a run of cancelled requests can never
    // make a call exceed its budget or pin the head.
    while head < tail && done < max && paid < MAX_PAID_PER_CALL {
        let Some(r) = storage::request(e, head) else {
            head += 1;
            done += 1;
            continue;
        };
        // Requests are made in id order, so the first one too young ends the
        // overdue walk: everything behind it is younger.
        if opened_before.is_some_and(|t| r.requested_at > t) {
            break;
        }
        let worth = mul_div_with_rounding(e, r.shares, total + 1, supply + 1, Rounding::Floor);
        let assets = worth.min(r.assets);
        if assets > liquid {
            break;
        }
        // Capped at the quote: the gap stays with the remaining holders, but
        // is released over `SURPLUS_RELEASE_SECS` rather than at once, so
        // processing never steps the share price (a jump anyone could
        // sandwich around a processing call they can see coming).
        surplus += worth - assets;
        supply -= r.shares;
        total -= worth;
        liquid -= assets;
        // Burn the escrowed shares and set their USDC aside for the owner.
        Base::update(e, Some(&vault), None, r.shares);
        decrease_total_supply(e, r.shares);
        emit_burn(e, &vault, r.shares);
        storage::set_pending_shares(e, storage::pending_shares(e) - r.shares);
        storage::set_reserved_assets(e, storage::reserved_assets(e) + assets);
        storage::set_claimable(e, &r.owner, storage::claimable(e, &r.owner) + assets);
        paid += 1;
        storage::remove_request(e, head);
        RedeemProcessed {
            owner: r.owner,
            id: head,
            shares: r.shares,
            assets,
        }
        .publish(e);
        head += 1;
        done += 1;
    }
    storage::set_queue_head(e, head);
    if surplus > 0 {
        accounting::hold_surplus(e, surplus);
    }
    done
}

pub fn claim(e: &Env, owner: &Address) -> i128 {
    let assets = storage::claimable(e, owner);
    if assets == 0 {
        panic_with_error!(e, VaultError::NothingToClaim);
    }
    storage::set_claimable(e, owner, 0);
    storage::set_reserved_assets(e, storage::reserved_assets(e) - assets);
    token::Client::new(e, &Vault::query_asset(e)).transfer(
        &e.current_contract_address(),
        owner,
        &assets,
    );
    Claimed {
        owner: owner.clone(),
        assets,
    }
    .publish(e);
    assets
}

pub fn get(e: &Env, id: u64) -> Option<RedeemRequest> {
    storage::request(e, id)
}

pub fn bounds(e: &Env) -> (u64, u64) {
    (storage::queue_head(e), storage::queue_tail(e))
}
