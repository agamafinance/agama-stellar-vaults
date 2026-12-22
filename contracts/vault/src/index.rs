//! The open requests of each side, oldest first, so that whoever settles or
//! claims can find them on-chain however long they wait.
//!
//! A request takes the next sequence number when it is made. Increasing it
//! takes a new number, at the back of the line: added shares never wait less
//! than a new request would. A partial pick keeps the number.
//!
//! Numbers live in pages of [`PAGE`] entries, for two reasons. Requests made
//! in the same ledger touch the same storage key, so the footprint a wallet
//! simulated still holds when another request lands first (except at a page
//! border). And a page whose requests are all gone is deleted, so skipping
//! `PAGE` gaps costs one step.
//!
//! The first page moves up by at most [`MAX_STEPS`] pages per change. Filling
//! a page takes `PAGE` requests, so it catches up much faster than anyone can
//! leave gaps, and no call ever pays for more than `MAX_STEPS` of them.

use soroban_sdk::{contracttype, Address, Env, Map};

use crate::storage::{self, Side};

pub const PAGE: u64 = 32;
pub const MAX_STEPS: u32 = 4;

/// An open request, as listed.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestRef {
    pub controller: Address,
    pub epoch: u64,
    pub requested_at: u64,
}

fn load(e: &Env, side: Side, page: u64) -> Map<u64, Address> {
    storage::page(e, side, page).unwrap_or_else(|| Map::new(e))
}

/// Moves the first page past the empty ones, never past the page in use.
fn advance(e: &Env, side: Side) {
    let last = storage::next_seq(e, side) / PAGE;
    let start = storage::first_page(e, side);
    let mut first = start;
    for _ in 0..MAX_STEPS {
        if first >= last || storage::page(e, side, first).is_some() {
            break;
        }
        first += 1;
    }
    if first != start {
        storage::set_first_page(e, side, first);
    }
}

/// Lists a request at the back. Returns its number.
pub fn push(e: &Env, side: Side, controller: &Address) -> u64 {
    let seq = storage::next_seq(e, side);
    let mut page = load(e, side, seq / PAGE);
    page.set(seq, controller.clone());
    storage::set_page(e, side, seq / PAGE, Some(&page));
    storage::set_next_seq(e, side, seq + 1);
    advance(e, side);
    seq
}

pub fn remove(e: &Env, side: Side, seq: u64) {
    let mut page = load(e, side, seq / PAGE);
    page.remove(seq);
    storage::set_page(e, side, seq / PAGE, (!page.is_empty()).then_some(&page));
    advance(e, side);
}

/// `(first, end)`: every open request has its number in `first..end`. The
/// first is exact but for pages of gaps not skipped yet.
pub fn bounds(e: &Env, side: Side) -> (u64, u64) {
    let end = storage::next_seq(e, side);
    let page = storage::first_page(e, side);
    let first = match load(e, side, page).keys().first() {
        Some(seq) => seq,
        None => ((page + 1) * PAGE).min(end),
    };
    (first, end)
}

pub fn at(e: &Env, side: Side, seq: u64) -> Option<RequestRef> {
    let controller = load(e, side, seq / PAGE).get(seq)?;
    let r = storage::request(e, side, &controller)?;
    Some(RequestRef {
        controller,
        epoch: r.epoch,
        requested_at: r.requested_at,
    })
}
