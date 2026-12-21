#![no_std]
//! # Agama oracle: a SEP-40 push oracle
//!
//! Publishes the prices the adapters need to value their positions, behind
//! the standard SEP-40 read interface (the one Reflector implements), so an
//! adapter can read Reflector or this contract through the same client.
//!
//! Feeds are keyed by SEP-40 [`Asset`]. The one feed in use:
//!
//! - `Other("FSHARE")`: the fund share price in USDC, relayed from the
//!   partner's master vault on Ethereum (`convertToAssets(1e6)`).
//!
//! Writes:
//!
//! - Reporters (role `reporter`, granted by the owner) push prices.
//!   A push is bounded by the feed's `max_deviation_bps`, measured against the
//!   current and the previous window's anchor. A push past the bound is not
//!   recorded: it halts the feed (`FeedHalted`), every read returns `None`
//!   and consumers stop pricing until the owner sets a price with
//!   `force_price`, which emits a distinct event and resumes the feed.
//! - Timestamps must strictly increase and cannot be in the future.
//!
//! Freshness is the consumer's decision: every price carries its timestamp
//! and each adapter enforces its own maximum age.
//!
//! NAV protection (docs/NAV_PROTECTION.md, measures 2 and 4):
//!
//! - A reporter's timestamp is the source's (the Ethereum block it read):
//!   refused when older than the feed's `max_source_age`, and pushes closer
//!   than `min_interval` (ledger time) are refused.
//! - A reporter cannot raise a price alone: a rise is stored as pending until
//!   the confirmer (the guardian watchdog, which reads the source itself)
//!   confirms the same price. Falls and unchanged prices apply at once.
//! - A fall lowers the price at once for valuations of exits, but deposits
//!   read [`EntryPrice::entry_price`], held at the price before the fall until
//!   the confirmer accepts it, the owner forces a price, or `floor_secs` pass.
//!
//! Profit unlocking: the fund share's NAV steps up once a week and the step is public
//! on Ethereum before it is relayed here, so a valuation that took it at once
//! could be front-run (deposit before the push, exit after). Each feed has an
//! `unlock_secs`: [`UnlockedPrice::unlocked_price`] releases every rise
//! linearly over that time and applies falls at once. The SEP-40 reads stay
//! raw: fills, which compare against real trades, use them.

#[cfg(feature = "certora")]
#[path = "../../../certora/specs/oracle.rs"]
pub mod certora_spec;
#[cfg(test)]
mod nav_guard_test;
#[cfg(test)]
mod spec_props;
#[cfg(test)]
mod test;
#[cfg(any(test, feature = "testutils"))]
pub mod testutils;

use agama_interfaces::{Asset, EntryPrice, PriceData, Sep40Oracle, UnlockedPrice, BPS};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, panic_with_error, Address,
    Env, Vec,
};
use stellar_access::ownable::{self, Ownable};
use stellar_macros::only_owner;

const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
const TTL_EXTEND_TO: u32 = 60 * DAY_IN_LEDGERS;
/// Records kept per feed for `price` / `prices`.
pub const HISTORY: u32 = 32;

/// Most feeds the oracle carries (Agama uses one).
pub const MAX_FEEDS: u32 = 16;
/// Longest unlock the owner can set: 30 days.
pub const MAX_UNLOCK_SECS: u64 = 30 * 86_400;

/// Default guard of a feed (owner-settable with `set_guard`).
pub const DEFAULT_MAX_SOURCE_AGE: u64 = 3_600;
pub const DEFAULT_MIN_INTERVAL: u64 = 300;
pub const DEFAULT_FLOOR_SECS: u64 = 7 * 86_400;
/// Ceilings on the guard: a source a day old, a push a day apart, a floor of
/// 30 days at most.
pub const MAX_SOURCE_AGE: u64 = 86_400;
pub const MAX_MIN_INTERVAL: u64 = 86_400;
pub const MAX_FLOOR_SECS: u64 = 30 * 86_400;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum OracleError {
    UnknownFeed = 4000,
    NotReporter = 4001,
    InvalidPrice = 4002,
    StaleTimestamp = 4003,
    FutureTimestamp = 4004,
    /// Unused since a push past the bound halts the feed; kept so codes stay stable.
    DeviationTooLarge = 4005,
    FeedExists = 4006,
    RenounceDisabled = 4007,
    /// `resolution` must be positive: at 0 both anchors reset on every push
    /// and the deviation bound no longer limits a walk.
    InvalidResolution = 4010,
    /// A feed's first price is set by the owner (`force_price`).
    NoAnchor = 4008,
    /// The feed is halted; only the owner's `force_price` resumes it.
    FeedIsHalted = 4009,
    /// The caller is not the guardian.
    NotGuardian = 4013,
    /// `unlock_secs` above `MAX_UNLOCK_SECS`.
    InvalidUnlock = 4011,
    /// At most `MAX_FEEDS` feeds: the list sits in instance storage, read on
    /// every call.
    TooManyFeeds = 4012,
    /// `restore_price` needs the feed halted first.
    NotHalted = 4014,
    /// The source timestamp is older than the feed's `max_source_age`.
    StaleSource = 4015,
    /// A push less than the feed's `min_interval` after the last one.
    TooSoon = 4016,
    /// The caller is not the confirmer.
    NotConfirmer = 4017,
    /// `confirm_price` matches neither the pending rise nor an open fall.
    NothingToConfirm = 4018,
    /// A guard value above its ceiling (or a zero `max_source_age`).
    InvalidGuard = 4019,
}

/// A feed's protection against its reporter (docs/NAV_PROTECTION.md).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Guard {
    /// Oldest source timestamp a reporter can push, in seconds before now.
    pub max_source_age: u64,
    /// Least ledger time between two reporter pushes, in seconds.
    pub min_interval: u64,
    /// How long the entry floor outlives a fall nobody confirmed, in seconds.
    pub floor_secs: u64,
    /// Whether the reporter's moves wait for the confirmer (rises) and hold
    /// deposits at the old price (falls). `true` by default; `false` for a
    /// feed the owner trusts as it comes (an issuer's own price on Stellar,
    /// docs/NAV_PROTECTION.md): its moves apply at once to both sides, still
    /// bounded by the window and released over `unlock_secs`.
    pub confirm: bool,
}

/// The price before a fall, held for deposits until the fall is confirmed.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryFloor {
    pub price: i128,
    /// Ledger time of the fall that set it.
    pub since: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeedConfig {
    /// Largest move a reporter can push, in basis points of the last price.
    /// `0` disables the bound (deterministic feeds).
    pub max_deviation_bps: u32,
    /// Time over which a rise is released by `unlocked_price`, in seconds.
    /// `0` releases it at once (no smoothing).
    pub unlock_secs: u64,
}

/// Unlock state of a feed: `unlocked_price` moves linearly from `base` to
/// `target` between `start` and `start + secs` (ledger time). `target` is
/// always the last recorded price.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unlock {
    pub base: i128,
    pub target: i128,
    pub start: u64,
    /// The feed's `unlock_secs` when this unlock began.
    pub secs: u64,
}

impl Unlock {
    /// The released price at `now`, rounded down.
    pub fn at(&self, now: u64) -> i128 {
        let elapsed = now.saturating_sub(self.start);
        if self.secs == 0 || elapsed >= self.secs || self.target <= self.base {
            return self.target;
        }
        // Checked: a rise too large to interpolate is released at once rather
        // than trapping every valuation (only an absurd forced price gets here).
        (self.target - self.base)
            .checked_mul(elapsed as i128)
            .map_or(self.target, |d| self.base + d / self.secs as i128)
    }
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Base,
    Decimals,
    Resolution,
    Assets,
    Reporter(Address),
    Feed(Asset),
    /// Ring buffer of the last `HISTORY` records: (asset, slot).
    Record(Asset, u32),
    /// Number of records ever written for the asset.
    Count(Asset),
    /// Reference for the deviation bound: the last price as of the start of
    /// the current window (`price`) and when that window opened (`timestamp`,
    /// ledger time).
    Anchor(Asset),
    /// The previous window's anchor price: a push is bounded against both, so
    /// a move straddling a window boundary is still bounded once.
    PrevAnchor(Asset),
    /// Set when a reporter pushed a move beyond the bound: the feed reads as
    /// missing until the owner sets a price, so nothing is priced at a value
    /// the market has already left.
    Halted(Asset),
    /// May halt a feed, never resume one.
    Guardian,
    /// The feed's [`Unlock`] state, read by `unlocked_price`.
    Unlock(Asset),
    /// Ledger time the feed's target last dropped.
    LastFall(Asset),
    /// Drops of the target (and owner restores) so far: `fall_count`.
    Falls(Asset),
    /// The feed's [`Guard`] (defaults when unset).
    Guard(Asset),
    /// A reporter's rise waiting for the confirmer: (price, source timestamp).
    Pending(Asset),
    /// [`EntryFloor`] after an unconfirmed fall.
    Floor(Asset),
    /// Ledger time of the last reporter push (applied or proposed).
    LastPush(Asset),
    /// Confirms reporters' rises and accepts falls; never sets a price.
    Confirmer,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeedHalted {
    #[topic]
    pub asset: Asset,
    pub last: i128,
    pub reported: i128,
    pub timestamp: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeedConfigSet {
    #[topic]
    pub asset: Asset,
    pub max_deviation_bps: u32,
    pub unlock_secs: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceUpdated {
    #[topic]
    pub asset: Asset,
    pub price: i128,
    pub timestamp: u64,
    pub forced: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianSet {
    pub guardian: Option<Address>,
}

/// A feed halted by the guardian (monitoring saw something wrong), not by a
/// push past the bound: reads return `None` until the owner's `force_price`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeedHaltedByGuardian {
    #[topic]
    pub asset: Asset,
    pub guardian: Address,
}

/// A reporter's rise, waiting for the confirmer.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceProposed {
    #[topic]
    pub asset: Asset,
    pub price: i128,
    pub timestamp: u64,
}

/// The confirmer accepted a fall: deposits now read the fallen price.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallAccepted {
    #[topic]
    pub asset: Asset,
    pub price: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardSet {
    #[topic]
    pub asset: Asset,
    pub max_source_age: u64,
    pub min_interval: u64,
    pub floor_secs: u64,
    pub confirm: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfirmerSet {
    pub confirmer: Option<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReporterSet {
    #[topic]
    pub reporter: Address,
    pub allowed: bool,
}

#[contract]
pub struct AgamaOracle;

fn bump(e: &Env) {
    e.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn feed(e: &Env, asset: &Asset) -> FeedConfig {
    e.storage()
        .persistent()
        .get(&DataKey::Feed(asset.clone()))
        .unwrap_or_else(|| panic_with_error!(e, OracleError::UnknownFeed))
}

fn count(e: &Env, asset: &Asset) -> u32 {
    e.storage()
        .persistent()
        .get(&DataKey::Count(asset.clone()))
        .unwrap_or(0)
}

fn record(e: &Env, asset: &Asset, index: u32) -> Option<PriceData> {
    e.storage()
        .persistent()
        .get(&DataKey::Record(asset.clone(), index % HISTORY))
}

fn halted(e: &Env, asset: &Asset) -> bool {
    e.storage()
        .persistent()
        .has(&DataKey::Halted(asset.clone()))
}

fn last(e: &Env, asset: &Asset) -> Option<PriceData> {
    let n = count(e, asset);
    if n == 0 {
        None
    } else {
        record(e, asset, n - 1)
    }
}

fn resolution(e: &Env) -> u64 {
    e.storage()
        .instance()
        .get::<_, u32>(&DataKey::Resolution)
        .unwrap_or(0) as u64
}

fn set_anchor(e: &Env, asset: &Asset, price: i128) {
    let key = DataKey::Anchor(asset.clone());
    let p = e.storage().persistent();
    p.set(
        &key,
        &PriceData {
            price,
            timestamp: e.ledger().timestamp(),
        },
    );
    p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn set_prev_anchor(e: &Env, asset: &Asset, price: i128) {
    let key = DataKey::PrevAnchor(asset.clone());
    let p = e.storage().persistent();
    p.set(&key, &price);
    p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// The current window's reference price and the previous window's, opening a
/// new window from `prev` when the current one is older than `resolution`.
/// Bounding a push against both keeps a move that straddles a boundary (end
/// of one window, start of the next) within one `max_deviation_bps`.
fn anchors(e: &Env, asset: &Asset, prev: &PriceData) -> (i128, i128) {
    let now = e.ledger().timestamp();
    let res = resolution(e);
    let p = e.storage().persistent();
    let current: Option<PriceData> = p.get(&DataKey::Anchor(asset.clone()));
    match current {
        Some(a) if now < a.timestamp.saturating_add(res) => {
            let before: i128 = p
                .get(&DataKey::PrevAnchor(asset.clone()))
                .unwrap_or(a.price);
            (a.price, before)
        }
        // The previous window is the one that just ended: keep its anchor.
        Some(a) if now < a.timestamp.saturating_add(res.saturating_mul(2)) => {
            set_prev_anchor(e, asset, a.price);
            set_anchor(e, asset, prev.price);
            (prev.price, a.price)
        }
        // Longer gap: the last price is the only reference.
        _ => {
            set_prev_anchor(e, asset, prev.price);
            set_anchor(e, asset, prev.price);
            (prev.price, prev.price)
        }
    }
}

fn store_feed(e: &Env, asset: &Asset, cfg: &FeedConfig) {
    let key = DataKey::Feed(asset.clone());
    let p = e.storage().persistent();
    p.set(&key, cfg);
    p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    FeedConfigSet {
        asset: asset.clone(),
        max_deviation_bps: cfg.max_deviation_bps,
        unlock_secs: cfg.unlock_secs,
    }
    .publish(e);
}

/// Checked: a move too large to compute is out of bound (the feed halts)
/// rather than an overflow trap that would leave the feed running.
fn within_bound(price: i128, anchor: i128, bps: u32) -> bool {
    let lhs = price
        .checked_sub(anchor)
        .and_then(|d| d.checked_abs())
        .and_then(|d| d.checked_mul(BPS));
    match (lhs, anchor.checked_mul(bps as i128)) {
        (Some(l), Some(r)) => l <= r,
        _ => false,
    }
}

/// Dates a drop of the target and counts it (`last_fall`, `fall_count`).
fn record_fall(e: &Env, asset: &Asset, now: u64) {
    let p = e.storage().persistent();
    let last = DataKey::LastFall(asset.clone());
    p.set(&last, &now);
    p.extend_ttl(&last, TTL_THRESHOLD, TTL_EXTEND_TO);
    let falls = DataKey::Falls(asset.clone());
    let n: u64 = p.get(&falls).unwrap_or(0);
    p.set(&falls, &(n + 1));
    p.extend_ttl(&falls, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn unlock_state(e: &Env, asset: &Asset) -> Option<Unlock> {
    e.storage()
        .persistent()
        .get(&DataKey::Unlock(asset.clone()))
}

fn set_unlock_state(e: &Env, asset: &Asset, u: &Unlock) {
    let key = DataKey::Unlock(asset.clone());
    let p = e.storage().persistent();
    p.set(&key, u);
    p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// Updates the unlock state for a recorded `price`. A rise from the price
/// released so far starts a new unlock from there (no jump, even mid-unlock);
/// a fall applies at once; a forced price follows the same rules. Re-pushing the current
/// target leaves the unlock running: a keeper refreshing an unchanged price
/// would otherwise restart it every round and never finish it.
fn record_unlock(e: &Env, asset: &Asset, price: i128, secs: u64) {
    let now = e.ledger().timestamp();
    let next = match unlock_state(e, asset) {
        // A forced price follows the same rules as a push (full-review F2):
        // re-forcing the current target keeps a running release, a forced
        // rise is released over `unlock_secs`, a forced fall applies at once.
        Some(u) => {
            let cur = u.at(now);
            if price == u.target {
                e.storage().persistent().extend_ttl(
                    &DataKey::Unlock(asset.clone()),
                    TTL_THRESHOLD,
                    TTL_EXTEND_TO,
                );
                return;
            }
            let end = u.start.saturating_add(u.secs);
            let remaining = end.saturating_sub(now);
            // Any drop of the target is dated, not only a fall below what is
            // released: a partial retracement also leaves less to release
            // than a subscription's deferral assumed (stateful fuzz F-E).
            if price < u.target {
                record_fall(e, asset, now);
            }
            if price < cur {
                // a fall below what is released applies at once
                Unlock {
                    base: price,
                    target: price,
                    start: now,
                    secs,
                }
            } else if remaining == 0 || u.target <= u.base {
                // nothing running: a rise starts a full release
                Unlock {
                    base: cur,
                    target: price,
                    start: now,
                    secs,
                }
            } else if price <= u.target {
                // Within what is still locked (rounding noise, a stale read
                // below the target): the running release keeps its end time.
                Unlock {
                    base: cur,
                    target: price,
                    start: now,
                    secs: remaining.min(secs).max(1),
                }
            } else {
                // Any rise above the target restarts a full release of all
                // that is locked: keeping the end time for part of it let a
                // chain of rises release far faster than `unlock_secs`
                // (ninth-pass review). Noise is filtered by the keeper (1 bp,
                // two-round confirmation of falls).
                Unlock {
                    base: cur,
                    target: price,
                    start: now,
                    secs,
                }
            }
        }
        _ => Unlock {
            base: price,
            target: price,
            start: now,
            secs,
        },
    };
    set_unlock_state(e, asset, &next);
}

fn guard(e: &Env, asset: &Asset) -> Guard {
    e.storage()
        .persistent()
        .get(&DataKey::Guard(asset.clone()))
        .unwrap_or(Guard {
            max_source_age: DEFAULT_MAX_SOURCE_AGE,
            min_interval: DEFAULT_MIN_INTERVAL,
            floor_secs: DEFAULT_FLOOR_SECS,
            confirm: true,
        })
}

fn put<V: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(e: &Env, key: &DataKey, v: &V) {
    let p = e.storage().persistent();
    p.set(key, v);
    p.extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn pending(e: &Env, asset: &Asset) -> Option<PriceData> {
    e.storage()
        .persistent()
        .get(&DataKey::Pending(asset.clone()))
}

/// The entry floor, if one is in force (set, not expired).
fn floor(e: &Env, asset: &Asset) -> Option<EntryFloor> {
    let f: EntryFloor = e
        .storage()
        .persistent()
        .get(&DataKey::Floor(asset.clone()))?;
    if e.ledger().timestamp() >= f.since.saturating_add(guard(e, asset).floor_secs) {
        return None;
    }
    Some(f)
}

/// A reporter's source timestamp: after the last recorded one and the
/// pending one, not in the future, not older than `max_source_age`.
fn check_source(e: &Env, asset: &Asset, timestamp: u64) {
    let now = e.ledger().timestamp();
    if timestamp > now {
        panic_with_error!(e, OracleError::FutureTimestamp);
    }
    if now - timestamp > guard(e, asset).max_source_age {
        panic_with_error!(e, OracleError::StaleSource);
    }
    let last_ts = last(e, asset).map_or(0, |p| p.timestamp);
    let pend_ts = pending(e, asset).map_or(0, |p| p.timestamp);
    if timestamp <= last_ts.max(pend_ts) {
        panic_with_error!(e, OracleError::StaleTimestamp);
    }
}

fn write(e: &Env, asset: &Asset, price: i128, timestamp: u64, forced: bool) {
    if price <= 0 {
        panic_with_error!(e, OracleError::InvalidPrice);
    }
    if timestamp > e.ledger().timestamp() {
        panic_with_error!(e, OracleError::FutureTimestamp);
    }
    let cfg = feed(e, asset);
    if !forced && halted(e, asset) {
        panic_with_error!(e, OracleError::FeedIsHalted);
    }
    let previous = last(e, asset);
    // A reporter cannot open a feed: its first price would be unbounded and
    // become the anchor every later push is measured against.
    if previous.is_none() && !forced {
        panic_with_error!(e, OracleError::NoAnchor);
    }
    if let Some(prev) = previous.clone() {
        if timestamp <= prev.timestamp {
            panic_with_error!(e, OracleError::StaleTimestamp);
        }
        if !forced && cfg.max_deviation_bps > 0 {
            // Measured against the price at the start of the window, not the
            // previous push: a reporter cannot walk the price by chaining
            // small steps, the whole move per `resolution` is bounded.
            let (anchor, before) = anchors(e, asset, &prev);
            if !within_bound(price, anchor, cfg.max_deviation_bps)
                || !within_bound(price, before, cfg.max_deviation_bps)
            {
                // Refusing the push would leave the old price in force while
                // the market has moved past the bound (holders could exit at it
                // and new money would pay for the loss). The feed halts
                // instead: consumers read no price and stop until the owner
                // confirms one. The reported price is not recorded.
                let key = DataKey::Halted(asset.clone());
                let p = e.storage().persistent();
                p.set(&key, &true);
                p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                FeedHalted {
                    asset: asset.clone(),
                    last: prev.price,
                    reported: price,
                    timestamp,
                }
                .publish(e);
                return;
            }
        }
    }
    if forced {
        set_anchor(e, asset, price);
        set_prev_anchor(e, asset, price);
        let p = e.storage().persistent();
        p.remove(&DataKey::Halted(asset.clone()));
        // the owner's price is the reference for both sides
        p.remove(&DataKey::Pending(asset.clone()));
        p.remove(&DataKey::Floor(asset.clone()));
    } else if let Some(prev) = &previous {
        if price < prev.price && guard(e, asset).confirm {
            // Exits read the fall at once; deposits keep the price before it
            // (the highest one still in force) until the fall is confirmed.
            let held = floor(e, asset).map_or(prev.price, |f| f.price.max(prev.price));
            put(
                e,
                &DataKey::Floor(asset.clone()),
                &EntryFloor {
                    price: held,
                    since: e.ledger().timestamp(),
                },
            );
        } else if floor(e, asset).is_some_and(|f| price >= f.price) {
            e.storage()
                .persistent()
                .remove(&DataKey::Floor(asset.clone()));
        }
    }
    let n = count(e, asset);
    let rec_key = DataKey::Record(asset.clone(), n % HISTORY);
    let count_key = DataKey::Count(asset.clone());
    let p = e.storage().persistent();
    p.set(&rec_key, &PriceData { price, timestamp });
    p.set(&count_key, &(n + 1));
    p.extend_ttl(&rec_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    p.extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    p.extend_ttl(&DataKey::Feed(asset.clone()), TTL_THRESHOLD, TTL_EXTEND_TO);
    record_unlock(e, asset, price, cfg.unlock_secs);
    bump(e);
    PriceUpdated {
        asset: asset.clone(),
        price,
        timestamp,
        forced,
    }
    .publish(e);
}

#[contractimpl]
impl AgamaOracle {
    /// `base` is the quote asset (USDC); `decimals` the price precision;
    /// `resolution` the window, in seconds, over which a feed's
    /// `max_deviation_bps` bounds the cumulative move (outside `force_price`).
    pub fn __constructor(e: &Env, owner: Address, base: Asset, decimals: u32, resolution: u32) {
        if resolution == 0 {
            panic_with_error!(e, OracleError::InvalidResolution);
        }
        ownable::set_owner(e, &owner);
        let i = e.storage().instance();
        i.set(&DataKey::Base, &base);
        i.set(&DataKey::Decimals, &decimals);
        i.set(&DataKey::Resolution, &resolution);
        i.set(&DataKey::Assets, &Vec::<Asset>::new(e));
    }

    /// Opens a feed. `unlock_secs` is the time over which `unlocked_price`
    /// releases a rise (`0`: at once), at most `MAX_UNLOCK_SECS`.
    #[only_owner]
    pub fn add_feed(e: &Env, asset: Asset, max_deviation_bps: u32, unlock_secs: u64) {
        let key = DataKey::Feed(asset.clone());
        if e.storage().persistent().has(&key) {
            panic_with_error!(e, OracleError::FeedExists);
        }
        if unlock_secs > MAX_UNLOCK_SECS {
            panic_with_error!(e, OracleError::InvalidUnlock);
        }
        e.storage().persistent().set(
            &key,
            &FeedConfig {
                max_deviation_bps,
                unlock_secs,
            },
        );
        e.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        let mut assets: Vec<Asset> = e.storage().instance().get(&DataKey::Assets).unwrap();
        if assets.len() >= MAX_FEEDS {
            panic_with_error!(e, OracleError::TooManyFeeds);
        }
        assets.push_back(asset.clone());
        e.storage().instance().set(&DataKey::Assets, &assets);
        bump(e);
        FeedConfigSet {
            asset,
            max_deviation_bps,
            unlock_secs,
        }
        .publish(e);
    }

    #[only_owner]
    pub fn set_max_deviation(e: &Env, asset: Asset, max_deviation_bps: u32) {
        let mut cfg = feed(e, &asset);
        cfg.max_deviation_bps = max_deviation_bps;
        store_feed(e, &asset, &cfg);
    }

    /// Sets the feed's unlock time. A rise being released continues from the
    /// price released so far, over the new time from now (`0`: at once).
    #[only_owner]
    pub fn set_unlock_secs(e: &Env, asset: Asset, unlock_secs: u64) {
        if unlock_secs > MAX_UNLOCK_SECS {
            panic_with_error!(e, OracleError::InvalidUnlock);
        }
        let mut cfg = feed(e, &asset);
        cfg.unlock_secs = unlock_secs;
        if let Some(u) = unlock_state(e, &asset) {
            let now = e.ledger().timestamp();
            // A running release never speeds up: lowering the setting (to 0
            // included) applies to later rises only, or the locked part would
            // reach valuations at once (stateful fuzz F-A). Raising it slows
            // the running release down.
            let remaining = u.start.saturating_add(u.secs).saturating_sub(now);
            set_unlock_state(
                e,
                &asset,
                &Unlock {
                    base: u.at(now),
                    target: u.target,
                    start: now,
                    secs: unlock_secs.max(remaining),
                },
            );
        }
        store_feed(e, &asset, &cfg);
    }

    /// The feed's current unlock state (`None` before its first price).
    pub fn unlock_state(e: &Env, asset: Asset) -> Option<Unlock> {
        unlock_state(e, &asset)
    }

    pub fn feed_config(e: &Env, asset: Asset) -> FeedConfig {
        feed(e, &asset)
    }

    #[only_owner]
    pub fn set_reporter(e: &Env, reporter: Address, allowed: bool) {
        let key = DataKey::Reporter(reporter.clone());
        if allowed {
            e.storage().instance().set(&key, &true);
        } else {
            e.storage().instance().remove(&key);
        }
        bump(e);
        ReporterSet { reporter, allowed }.publish(e);
    }

    /// Sets (or clears) the guardian: a hot key held by monitoring that can
    /// halt a feed, and nothing else. Only the owner resumes a feed
    /// (`force_price`), so a leaked guardian key can freeze pricing (the vault
    /// stops) but never set a price.
    #[only_owner]
    pub fn set_guardian(e: &Env, guardian: Option<Address>) {
        match &guardian {
            Some(g) => e.storage().instance().set(&DataKey::Guardian, g),
            None => e.storage().instance().remove(&DataKey::Guardian),
        }
        bump(e);
        GuardianSet { guardian }.publish(e);
    }

    pub fn guardian(e: &Env) -> Option<Address> {
        e.storage().instance().get(&DataKey::Guardian)
    }

    /// Halts `asset`'s feed, for the guardian. Idempotent. Consumers read no
    /// price until the owner confirms one with `force_price`.
    pub fn halt(e: &Env, guardian: Address, asset: Asset) {
        guardian.require_auth();
        let g: Option<Address> = e.storage().instance().get(&DataKey::Guardian);
        if g != Some(guardian.clone()) {
            panic_with_error!(e, OracleError::NotGuardian);
        }
        feed(e, &asset); // unknown feed: UnknownFeed
        let key = DataKey::Halted(asset.clone());
        let p = e.storage().persistent();
        p.set(&key, &true);
        p.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        FeedHaltedByGuardian { asset, guardian }.publish(e);
    }

    pub fn is_halted(e: &Env, asset: Asset) -> bool {
        halted(e, &asset)
    }

    pub fn is_reporter(e: &Env, reporter: Address) -> bool {
        e.storage().instance().has(&DataKey::Reporter(reporter))
    }

    /// Pushes a price, bounded by the feed's deviation limit. A push past the
    /// bound halts the feed instead of being recorded.
    ///
    /// A rise is not applied: it waits for the confirmer (`confirm_price`).
    /// A fall or an unchanged price applies at once (a fall reaches deposits
    /// only once confirmed, see `entry_price`). A new push replaces a pending
    /// rise; a fall or a refresh clears it.
    pub fn set_price(e: &Env, reporter: Address, asset: Asset, price: i128, timestamp: u64) {
        reporter.require_auth();
        if !e.storage().instance().has(&DataKey::Reporter(reporter)) {
            panic_with_error!(e, OracleError::NotReporter);
        }
        if price <= 0 {
            panic_with_error!(e, OracleError::InvalidPrice);
        }
        feed(e, &asset); // unknown feed: UnknownFeed
        if halted(e, &asset) {
            panic_with_error!(e, OracleError::FeedIsHalted);
        }
        let Some(prev) = last(e, &asset) else {
            panic_with_error!(e, OracleError::NoAnchor);
        };
        check_source(e, &asset, timestamp);
        let now = e.ledger().timestamp();
        let push_key = DataKey::LastPush(asset.clone());
        let last_push: u64 = e.storage().persistent().get(&push_key).unwrap_or(0);
        if last_push > 0 && now < last_push.saturating_add(guard(e, &asset).min_interval) {
            panic_with_error!(e, OracleError::TooSoon);
        }
        put(e, &push_key, &now);
        if price > prev.price && guard(e, &asset).confirm {
            put(
                e,
                &DataKey::Pending(asset.clone()),
                &PriceData { price, timestamp },
            );
            bump(e);
            PriceProposed {
                asset,
                price,
                timestamp,
            }
            .publish(e);
            return;
        }
        e.storage()
            .persistent()
            .remove(&DataKey::Pending(asset.clone()));
        write(e, &asset, price, timestamp, false);
    }

    /// For the confirmer, which reads the source itself: applies the pending
    /// rise when `price` is its price (through the usual bound), or accepts
    /// an open fall for deposits when `price` is the last price. The pending
    /// source time must still be within `max_source_age`.
    pub fn confirm_price(e: &Env, confirmer: Address, asset: Asset, price: i128) {
        confirmer.require_auth();
        let c: Option<Address> = e.storage().instance().get(&DataKey::Confirmer);
        if c != Some(confirmer) {
            panic_with_error!(e, OracleError::NotConfirmer);
        }
        if halted(e, &asset) {
            panic_with_error!(e, OracleError::FeedIsHalted);
        }
        if let Some(p) = pending(e, &asset) {
            if p.price == price {
                let now = e.ledger().timestamp();
                if now.saturating_sub(p.timestamp) > guard(e, &asset).max_source_age {
                    panic_with_error!(e, OracleError::StaleSource);
                }
                e.storage()
                    .persistent()
                    .remove(&DataKey::Pending(asset.clone()));
                write(e, &asset, price, p.timestamp, false);
                return;
            }
        }
        if floor(e, &asset).is_some() && last(e, &asset).is_some_and(|l| l.price == price) {
            e.storage()
                .persistent()
                .remove(&DataKey::Floor(asset.clone()));
            bump(e);
            FallAccepted { asset, price }.publish(e);
            return;
        }
        panic_with_error!(e, OracleError::NothingToConfirm);
    }

    #[only_owner]
    pub fn set_confirmer(e: &Env, confirmer: Option<Address>) {
        match &confirmer {
            Some(c) => e.storage().instance().set(&DataKey::Confirmer, c),
            None => e.storage().instance().remove(&DataKey::Confirmer),
        }
        bump(e);
        ConfirmerSet { confirmer }.publish(e);
    }

    pub fn confirmer(e: &Env) -> Option<Address> {
        e.storage().instance().get(&DataKey::Confirmer)
    }

    #[only_owner]
    pub fn set_guard(e: &Env, asset: Asset, guard: Guard) {
        feed(e, &asset);
        if guard.max_source_age == 0
            || guard.max_source_age > MAX_SOURCE_AGE
            || guard.min_interval > MAX_MIN_INTERVAL
            || guard.floor_secs > MAX_FLOOR_SECS
        {
            panic_with_error!(e, OracleError::InvalidGuard);
        }
        put(e, &DataKey::Guard(asset.clone()), &guard);
        if !guard.confirm {
            // a trusted feed has nothing to confirm: no rise waits, no floor holds
            let p = e.storage().persistent();
            p.remove(&DataKey::Pending(asset.clone()));
            p.remove(&DataKey::Floor(asset.clone()));
        }
        bump(e);
        GuardSet {
            asset,
            max_source_age: guard.max_source_age,
            min_interval: guard.min_interval,
            floor_secs: guard.floor_secs,
            confirm: guard.confirm,
        }
        .publish(e);
    }

    pub fn guard(e: &Env, asset: Asset) -> Guard {
        guard(e, &asset)
    }

    /// The reporter's rise waiting for the confirmer, if any.
    pub fn pending_price(e: &Env, asset: Asset) -> Option<PriceData> {
        pending(e, &asset)
    }

    /// The entry floor in force after an unconfirmed fall, if any.
    pub fn entry_floor(e: &Env, asset: Asset) -> Option<EntryFloor> {
        floor(e, &asset)
    }

    /// Owner override for a move beyond the deviation bound (write-down,
    /// recovery). Emits `PriceUpdated` with `forced = true`.
    #[only_owner]
    pub fn force_price(e: &Env, asset: Asset, price: i128, timestamp: u64) {
        write(e, &asset, price, timestamp, true);
    }

    /// Owner repair after an abused reporter key pushed the price down:
    /// sets `price` at once, without the `unlock_secs` release a forced rise
    /// gets (which would leave the price depressed, and cheap to buy into,
    /// for days). Only on a halted feed: the guardian or the bound halts it
    /// first, so nobody trades between the fake price and the restored one,
    /// and this is never a routine way around the release.
    #[only_owner]
    pub fn restore_price(e: &Env, asset: Asset, price: i128, timestamp: u64) {
        if !halted(e, &asset) {
            panic_with_error!(e, OracleError::NotHalted);
        }
        write(e, &asset, price, timestamp, true);
        // Counted as a fall whatever its direction: the restored price
        // replaces the release a subscription's deferral was measured
        // against, so that deferral must not survive into the next rise.
        record_fall(e, &asset, e.ledger().timestamp());
        let secs = feed(e, &asset).unlock_secs;
        set_unlock_state(
            e,
            &asset,
            &Unlock {
                base: price,
                target: price,
                start: e.ledger().timestamp(),
                secs,
            },
        );
    }
}

#[contractimpl]
impl Sep40Oracle for AgamaOracle {
    fn base(e: Env) -> Asset {
        e.storage().instance().get(&DataKey::Base).unwrap()
    }

    fn assets(e: Env) -> Vec<Asset> {
        e.storage().instance().get(&DataKey::Assets).unwrap()
    }

    fn decimals(e: Env) -> u32 {
        e.storage().instance().get(&DataKey::Decimals).unwrap()
    }

    fn resolution(e: Env) -> u32 {
        e.storage().instance().get(&DataKey::Resolution).unwrap()
    }

    /// The most recent record at or before `timestamp`, within history.
    fn price(e: Env, asset: Asset, timestamp: u64) -> Option<PriceData> {
        if halted(&e, &asset) {
            return None;
        }
        let n = count(&e, &asset);
        let oldest = n.saturating_sub(HISTORY);
        let mut i = n;
        while i > oldest {
            i -= 1;
            if let Some(r) = record(&e, &asset, i) {
                if r.timestamp <= timestamp {
                    return Some(r);
                }
            }
        }
        None
    }

    /// Up to `records` most recent records, newest first.
    fn prices(e: Env, asset: Asset, records: u32) -> Option<Vec<PriceData>> {
        if halted(&e, &asset) {
            return None;
        }
        let n = count(&e, &asset);
        if n == 0 {
            return None;
        }
        let take = records.min(n).min(HISTORY);
        let mut out = Vec::new(&e);
        for k in 0..take {
            if let Some(r) = record(&e, &asset, n - 1 - k) {
                out.push_back(r);
            }
        }
        Some(out)
    }

    /// `None` while the feed is halted: consumers stop pricing (the vault
    /// freezes) instead of using a price the market has left.
    fn lastprice(e: Env, asset: Asset) -> Option<PriceData> {
        if halted(&e, &asset) {
            return None;
        }
        last(&e, &asset)
    }
}

#[contractimpl]
impl UnlockedPrice for AgamaOracle {
    /// The last price with its latest rise released linearly over the feed's
    /// `unlock_secs`: `min(lastprice, unlocked(now))`, with `lastprice`'s
    /// timestamp so consumers' `max_age` still applies. `None` exactly when
    /// `lastprice` is (halted, unknown feed, no price yet).
    fn unlocked_price(e: Env, asset: Asset) -> Option<PriceData> {
        if halted(&e, &asset) {
            return None;
        }
        let raw = last(&e, &asset)?;
        let price = match unlock_state(&e, &asset) {
            Some(u) => raw.price.min(u.at(e.ledger().timestamp())),
            None => raw.price,
        };
        Some(PriceData {
            price,
            timestamp: raw.timestamp,
        })
    }

    fn last_fall(e: Env, asset: Asset) -> u64 {
        e.storage()
            .persistent()
            .get(&DataKey::LastFall(asset))
            .unwrap_or(0)
    }

    fn fall_count(e: Env, asset: Asset) -> u64 {
        e.storage()
            .persistent()
            .get(&DataKey::Falls(asset))
            .unwrap_or(0)
    }

    fn unlock_end(e: Env, asset: Asset) -> u64 {
        match unlock_state(&e, &asset) {
            Some(u) if u.target > u.base => u.start.saturating_add(u.secs),
            _ => 0,
        }
    }
}

#[contractimpl]
impl EntryPrice for AgamaOracle {
    /// `max(lastprice, entry floor)`, with `lastprice`'s timestamp.
    fn entry_price(e: Env, asset: Asset) -> Option<PriceData> {
        if halted(&e, &asset) {
            return None;
        }
        let raw = last(&e, &asset)?;
        let price = floor(&e, &asset).map_or(raw.price, |f| f.price.max(raw.price));
        Some(PriceData {
            price,
            timestamp: raw.timestamp,
        })
    }
}

#[contractimpl(contracttrait)]
impl Ownable for AgamaOracle {
    /// Disabled: every contract needs its owner (pause, configuration,
    /// write-offs); renouncing would freeze it.
    fn renounce_ownership(e: &Env) {
        panic_with_error!(e, OracleError::RenounceDisabled);
    }
}
