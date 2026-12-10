#![no_std]
//! # Agama oracle: a SEP-40 push oracle
//!
//! Publishes the prices the adapters need to value their positions, behind
//! the standard SEP-40 read interface (the one Reflector implements), so an
//! adapter can read Reflector or this contract through the same client.
//!
//! Feeds are keyed by SEP-40 [`Asset`]. The one feed in use:
//!
//! - `Other("TKUSD")`: the Tenka tkUSD share price in USDC, relayed from the
//!   Tenka Master Vault on Ethereum (`convertToAssets(1e6)`).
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

#[cfg(test)]
mod test;

use agama_interfaces::{Asset, PriceData, Sep40Oracle, BPS};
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
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeedConfig {
    /// Largest move a reporter can push, in basis points of the last price.
    /// `0` disables the bound (deterministic feeds).
    pub max_deviation_bps: u32,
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

fn within_bound(price: i128, anchor: i128, bps: u32) -> bool {
    (price - anchor).abs() * BPS <= anchor * bps as i128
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
    if let Some(prev) = previous {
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
        e.storage()
            .persistent()
            .remove(&DataKey::Halted(asset.clone()));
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

    #[only_owner]
    pub fn add_feed(e: &Env, asset: Asset, max_deviation_bps: u32) {
        let key = DataKey::Feed(asset.clone());
        if e.storage().persistent().has(&key) {
            panic_with_error!(e, OracleError::FeedExists);
        }
        e.storage()
            .persistent()
            .set(&key, &FeedConfig { max_deviation_bps });
        e.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        let mut assets: Vec<Asset> = e.storage().instance().get(&DataKey::Assets).unwrap();
        assets.push_back(asset.clone());
        e.storage().instance().set(&DataKey::Assets, &assets);
        bump(e);
        FeedConfigSet {
            asset,
            max_deviation_bps,
        }
        .publish(e);
    }

    #[only_owner]
    pub fn set_max_deviation(e: &Env, asset: Asset, max_deviation_bps: u32) {
        feed(e, &asset);
        let key = DataKey::Feed(asset.clone());
        e.storage()
            .persistent()
            .set(&key, &FeedConfig { max_deviation_bps });
        e.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        FeedConfigSet {
            asset,
            max_deviation_bps,
        }
        .publish(e);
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

    pub fn is_halted(e: &Env, asset: Asset) -> bool {
        halted(e, &asset)
    }

    pub fn is_reporter(e: &Env, reporter: Address) -> bool {
        e.storage().instance().has(&DataKey::Reporter(reporter))
    }

    /// Pushes a price, bounded by the feed's deviation limit. A push past the
    /// bound halts the feed instead of being recorded.
    pub fn set_price(e: &Env, reporter: Address, asset: Asset, price: i128, timestamp: u64) {
        reporter.require_auth();
        if !e.storage().instance().has(&DataKey::Reporter(reporter)) {
            panic_with_error!(e, OracleError::NotReporter);
        }
        write(e, &asset, price, timestamp, false);
    }

    /// Owner override for a move beyond the deviation bound (write-down,
    /// recovery). Emits `PriceUpdated` with `forced = true`.
    #[only_owner]
    pub fn force_price(e: &Env, asset: Asset, price: i128, timestamp: u64) {
        write(e, &asset, price, timestamp, true);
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

#[contractimpl(contracttrait)]
impl Ownable for AgamaOracle {
    /// Disabled: every contract needs its owner (pause, configuration,
    /// write-offs); renouncing would freeze it.
    fn renounce_ownership(e: &Env) {
        panic_with_error!(e, OracleError::RenounceDisabled);
    }
}
