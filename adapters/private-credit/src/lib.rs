#![no_std]
//! # Private credit adapter (fund share)
//!
//! Holds the vault's position in a private credit fund that settles outside
//! Stellar. The first instance targets the partner: its fund share is an ERC-4626 fund
//! share on Ethereum, subscribed and redeemed through the partner's KYC'd Matching
//! Engine, with a weekly fund NAV published by the partner's oracle.
//!
//! The position moves through three on-chain buckets, each changed atomically
//! with the USDC movement it describes, so nothing is ever counted twice:
//!
//! ```text
//!  idle USDC ──dispatch──▶ in transit ──confirm_subscription──▶ units
//!      ▲                       │                                  │
//!      └──────cancel_transit───┘   settle_redemption /    ◀─────┘
//!      └─────────────────────────── receive_redemption ┘ (USDC back, units burned)
//! ```
//!
//! - `dispatch` (operator): with a bridge configured, burns idle USDC through
//!   Circle CCTP straight to the Agama account on Ethereum, which subscribes
//!   fund share there; the USDC never passes through a Stellar account. Without a
//!   bridge it sends the USDC to the operator, who bridges it.
//! - `confirm_subscription` (operator): books the units received.
//! - `receive_redemption` (operator): completes the CCTP mint of redemption
//!   proceeds burned on Ethereum with the adapter as both `mintRecipient` and
//!   `destinationCaller`, so only the adapter can mint them, and books the
//!   USDC that arrived against the units redeemed, in the same call.
//! - `settle_redemption` (operator, no bridge): pays the USDC back into the
//!   adapter from the operator and removes the units redeemed, in the same call.
//!
//! Valuation: `idle + in_transit + units × price`, where the price is the
//! Agama oracle's `unlocked_price` for fund share: each NAV rise released linearly
//! over the feed's `unlock_secs`, falls at once, so a deposit timed around a
//! known weekly step earns only the part of it released while it is held.
//! A price older than `max_age` makes `total_value` panic, which stops vault
//! entries and exits instead of letting them happen at a wrong price.
//!
//! Trust: the operator reports unit counts it controls off-chain. Every
//! subscription and redemption is checked against the raw oracle price (the
//! one real trades happen at) within `max_slippage_bps`, so a misreport is
//! bounded, and every report is an event that can be reconciled against
//! Ethereum. What fills lose against that price is also summed over a 7-day
//! window and capped at `loss_budget_bps` of the position's value, so fills
//! repeated at the edge of the band cannot compound into a large loss.

#[cfg(feature = "certora")]
#[path = "../../../certora/specs/adapter.rs"]
pub mod certora_spec;
#[cfg(test)]
mod test;

/// A fresh fund order id for each test booking (`confirm_subscription`
/// refuses an order twice).
#[cfg(test)]
pub(crate) fn oid(e: &soroban_sdk::Env) -> soroban_sdk::BytesN<32> {
    static N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    let mut b = [0u8; 32];
    b[24..].copy_from_slice(&n.to_be_bytes());
    soroban_sdk::BytesN::from_array(e, &b)
}

use agama_interfaces::{
    value_of, Asset, EntryPriceClient, PriceData, Sep40OracleClient, Side, StrategyAdapter,
    StrategyAdapterClient, UnlockedPriceClient, BPS,
};
use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype,
    panic_with_error, token, Address, Bytes, BytesN, Env, Vec,
};
use stellar_access::ownable::{self, Ownable};
use stellar_macros::only_owner;

const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
const TTL_EXTEND_TO: u32 = 60 * DAY_IN_LEDGERS;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum AdapterError {
    InvalidAmount = 6000,
    InsufficientIdle = 6001,
    ExceedsInTransit = 6002,
    ExceedsUnits = 6003,
    StalePrice = 6004,
    NoPrice = 6005,
    SlippageTooHigh = 6006,
    Overflow = 6007,
    InvalidConfig = 6008,
    /// CCTP moves 6-decimal USDC: a burn must be a whole number of 10 stroops.
    NotBridgeable = 6009,
    /// Redemptions are queued: idle USDC goes back to the vault first.
    QueueWaiting = 6010,
    RenounceDisabled = 6011,
    VaultNotPaused = 6012,
    /// `receive_redemption` needs Circle's MessageTransmitter configured.
    NoTransmitter = 6013,
    /// The CCTP message minted nothing to the adapter (wrong mint recipient).
    NothingReceived = 6014,
    /// More than the USDC held unbooked, or than the idle USDC to hold.
    ExceedsUnbooked = 6015,
    /// The fill would take the window's realised fill loss past
    /// `loss_budget_bps` of the position's value.
    LossBudgetExceeded = 6016,
    /// `dispatch` refused while the vault is paused.
    VaultPaused = 6017,
    /// `confirm_subscription` for an order already booked.
    OrderBooked = 6018,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub engine: Address,
    pub asset: Address,
    pub operator: Address,
    pub oracle: Address,
    /// SEP-40 feed of one unit's price, e.g. `Other("FSHARE")`.
    pub feed: Asset,
    /// Decimals of the units (fund share: 6).
    pub unit_decimals: u32,
    /// Oldest acceptable price, in seconds. The partner publishes weekly and
    /// treats a NAV as stale after one missed week, so 14 days.
    pub max_age: u64,
    /// Tolerance between operator-reported fills and the oracle price.
    pub max_slippage_bps: u32,
}

/// Where `dispatch` sends USDC: Circle CCTP V2 to an account on another chain.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bridge {
    /// Circle's TokenMessengerMinter on Stellar.
    pub token_messenger: Address,
    /// CCTP domain of the destination chain (Ethereum: 0).
    pub domain: u32,
    /// The account that receives the USDC there (the treasury Safe), left-padded to 32 bytes.
    pub mint_recipient: BytesN<32>,
    /// Most of each burn Circle may keep as a fast-transfer fee.
    pub max_fee_bps: u32,
    /// 1000 = fast transfer, 2000 = standard.
    pub min_finality: u32,
}

/// The part of Circle's TokenMessengerMinter the adapter calls. It pulls the
/// USDC with `transfer_from`, so `dispatch` approves it first.
#[contractclient(name = "TokenMessengerClient")]
pub trait TokenMessenger {
    #[allow(clippy::too_many_arguments)]
    fn deposit_for_burn(
        env: Env,
        caller: Address,
        amount: i128,
        destination_domain: u32,
        mint_recipient: BytesN<32>,
        burn_token: Address,
        destination_caller: BytesN<32>,
        max_fee: i128,
        min_finality_threshold: u32,
    );
}

/// The part of Circle's MessageTransmitter (CCTP V2 on Stellar) the adapter
/// calls. It checks the attestation, requires `caller`'s auth, refuses the
/// message unless its `destinationCaller` is zero or `caller`'s 32 bytes, and
/// has the TokenMessengerMinter mint `amount × 10` (6 to 7 decimals) minus the
/// executed fee to the message's `mintRecipient`, always read as a contract.
#[contractclient(name = "MessageTransmitterClient")]
pub trait MessageTransmitter {
    fn receive_message(env: Env, caller: Address, message: Bytes, attestation: Bytes) -> bool;
}

/// The two views `dispatch` reads to see whether the vault's redeem queue is
/// waiting: the engine names its vault, the vault reports its pending shares.
#[contractclient(name = "EngineViewClient")]
pub trait EngineView {
    fn vault(env: Env) -> Address;
    fn adapters(env: Env) -> Vec<Address>;
}

#[contractclient(name = "VaultQueueClient")]
pub trait VaultQueue {
    /// USDC the redeem queue is owed beyond the vault's liquid assets, given
    /// the engine's deployed value.
    fn queue_shortfall_given(env: Env, deployed: i128) -> i128;
    fn paused(env: Env) -> bool;
}

/// Write-offs move the share price down at once: done with the vault paused,
/// so nobody exits at the old price or enters at the new one before every
/// related correction is booked.
fn require_vault_paused(e: &Env, engine: &Address) {
    let vault = EngineViewClient::new(e, engine).vault();
    if !VaultQueueClient::new(e, &vault).paused() {
        panic_with_error!(e, AdapterError::VaultNotPaused);
    }
}

/// Ceiling on the CCTP fee the owner can allow, in bps of the amount burned.
/// Zero: Circle attests Stellar burns at standard finality, without a fee, and
/// any fee would make the share price dip at dispatch and jump back at
/// subscription, a window a depositor could time. The field stays in `Bridge`
/// for a future route that needs one.
pub const MAX_BRIDGE_FEE_BPS: u32 = 0;

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Bridge,
    Config,
    InTransit,
    Units,
    /// Circle's MessageTransmitter, for `receive_redemption`.
    Transmitter,
    /// (USDC decimals, oracle decimals), cached on first use.
    Decimals,
    /// USDC on the adapter that is not idle yet: redemption proceeds received
    /// while the price could not be read, or set aside by the owner, waiting
    /// to be booked against the units they paid for (`book_received`). Kept
    /// out of `total_value` so the same money is never counted twice.
    Unbooked,
    /// Most fills may lose against the oracle per window, in bps of value.
    LossBudget,
    /// The current loss window: (start, loss booked in it).
    LossWindow,
    /// (amount, start, end, falls): fill gains or losses against the
    /// unlocked valuation, released linearly until `end`; `falls` is the
    /// oracle's `fall_count` when it was stored.
    Deferred,
    /// An order booked by `confirm_subscription`: booked once only.
    Order(BytesN<32>),
}

/// Length of the fill-loss window.
pub const LOSS_WINDOW_SECS: u64 = 7 * 86_400;
/// `loss_budget_bps` until the owner sets one: 0.1% of value a week.
pub const DEFAULT_LOSS_BUDGET_BPS: u32 = 10;
/// Ceiling on `loss_budget_bps`: 1% of value a week.
pub const MAX_LOSS_BUDGET_BPS: u32 = 100;

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WrittenOff {
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitsWrittenOff {
    pub units: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dispatched {
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bridged {
    pub amount: i128,
    pub domain: u32,
    pub mint_recipient: BytesN<32>,
    pub max_fee: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorSet {
    pub operator: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LimitsSet {
    pub max_age: u64,
    pub max_slippage_bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LossBudgetSet {
    pub loss_budget_bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BridgeSet {
    pub bridge: Option<Bridge>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransmitterSet {
    pub transmitter: Option<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransitCancelled {
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscriptionConfirmed {
    #[topic]
    pub order: BytesN<32>,
    pub usdc: i128,
    pub units: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedemptionSettled {
    pub units: i128,
    pub usdc: i128,
}

/// Proceeds minted to the adapter through CCTP (`receive_redemption`).
/// `booked` is false when the price could not be read: the USDC is held
/// unbooked until `book_received`. `message_hash` is the SHA-256 of the CCTP
/// message, to match each booking with its burn on Ethereum.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedemptionReceived {
    pub units: i128,
    pub usdc: i128,
    pub booked: bool,
    pub message_hash: BytesN<32>,
}

/// Unbooked USDC released to idle by the owner (`release_unbooked`).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnbookedReleased {
    pub usdc: i128,
}

/// Unbooked USDC booked against units (`book_received`).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedBooked {
    pub units: i128,
    pub usdc: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedHeld {
    pub usdc: i128,
}

#[contract]
pub struct PrivateCreditAdapter;

fn bump(e: &Env) {
    e.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn config(e: &Env) -> Config {
    e.storage().instance().get(&DataKey::Config).unwrap()
}

fn get(e: &Env, k: &DataKey) -> i128 {
    e.storage().instance().get(k).unwrap_or(0)
}

fn put(e: &Env, k: &DataKey, v: i128) {
    e.storage().instance().set(k, &v);
    bump(e);
}

fn idle(e: &Env, c: &Config) -> i128 {
    balance(e, c) - get(e, &DataKey::Unbooked)
}

fn balance(e: &Env, c: &Config) -> i128 {
    token::Client::new(e, &c.asset).balance(&e.current_contract_address())
}

/// The oracle value of `units`, or `None` while the feed is halted, missing
/// or stale.
fn try_units_value(e: &Env, c: &Config, units: i128) -> Option<i128> {
    let oracle = Sep40OracleClient::new(e, &c.oracle);
    let p = oracle.lastprice(&c.feed)?;
    if e.ledger().timestamp().saturating_sub(p.timestamp) > c.max_age {
        return None;
    }
    let (asset_decimals, oracle_decimals) = decimals(e, c, &oracle);
    value_of(
        units,
        p.price,
        c.unit_decimals,
        oracle_decimals,
        asset_decimals,
    )
}

/// Hard ceiling on the fill tolerance the owner can configure.
pub const MAX_SLIPPAGE_BPS: u32 = 500;

/// Longest price age the owner can allow: the partner's own staleness (14 days)
/// plus a day. Beyond it a stale NAV could keep the vault open.
pub const MAX_PRICE_AGE: u64 = 15 * 86_400;

fn validate(e: &Env, c: &Config) {
    if c.max_age == 0 || c.max_age > MAX_PRICE_AGE || c.max_slippage_bps > MAX_SLIPPAGE_BPS {
        panic_with_error!(e, AdapterError::InvalidConfig);
    }
}

/// USDC and oracle decimals, read once and kept: both are fixed at their
/// contracts' construction, and every valuation would otherwise pay two
/// cross-contract calls for them.
fn decimals(e: &Env, c: &Config, oracle: &Sep40OracleClient) -> (u32, u32) {
    if let Some(d) = e.storage().instance().get(&DataKey::Decimals) {
        return d;
    }
    let d = (
        token::Client::new(e, &c.asset).decimals(),
        oracle.decimals(),
    );
    e.storage().instance().set(&DataKey::Decimals, &d);
    d
}

/// Which oracle read prices `units`: the raw last price for fills (real trades
/// happen at it), the unlocked one for the valuation.
/// `Entry` (deposits) reads the oracle's entry price, held up after a fall
/// until it is confirmed (docs/NAV_PROTECTION.md).
#[derive(Clone, Copy, PartialEq)]
enum Read {
    Raw,
    Unlocked,
    Entry,
}

fn read_price(e: &Env, c: &Config, read: Read) -> Option<PriceData> {
    match read {
        Read::Raw => Sep40OracleClient::new(e, &c.oracle).lastprice(&c.feed),
        Read::Unlocked => UnlockedPriceClient::new(e, &c.oracle).unlocked_price(&c.feed),
        Read::Entry => EntryPriceClient::new(e, &c.oracle).entry_price(&c.feed),
    }
}

/// Value of `units` at the oracle price, refusing a missing or stale price.
fn units_value(e: &Env, c: &Config, units: i128, read: Read) -> i128 {
    units_value_aged(e, c, units, read, c.max_age)
}

/// Same, refusing a price older than `max_age` (the vault's freshness gate
/// when tighter than the adapter's own).
fn units_value_aged(e: &Env, c: &Config, units: i128, read: Read, max_age: u64) -> i128 {
    if units == 0 {
        return 0;
    }
    let oracle = Sep40OracleClient::new(e, &c.oracle);
    let p = read_price(e, c, read).unwrap_or_else(|| panic_with_error!(e, AdapterError::NoPrice));
    if e.ledger().timestamp().saturating_sub(p.timestamp) > max_age.min(c.max_age) {
        panic_with_error!(e, AdapterError::StalePrice);
    }
    let (asset_decimals, oracle_decimals) = decimals(e, c, &oracle);
    value_of(
        units,
        p.price,
        c.unit_decimals,
        oracle_decimals,
        asset_decimals,
    )
    .unwrap_or_else(|| panic_with_error!(e, AdapterError::Overflow))
}

/// The position's value: `idle + in_transit + units × unlocked price`, less
/// what is still deferred.
///
/// Capped at the raw price: a subscription's negative deferral is only valid
/// while the unlocked price still rises towards the raw one; after a fall (or
/// a restarted release) it must not hold the value above what the units are
/// worth now (tenth-pass review).
fn value(e: &Env, c: &Config) -> i128 {
    value_aged(e, c, c.max_age)
}

fn value_aged(e: &Env, c: &Config, max_age: u64) -> i128 {
    let units = get(e, &DataKey::Units);
    let cash = idle(e, c) + get(e, &DataKey::InTransit);
    let smoothed = cash + units_value_aged(e, c, units, Read::Unlocked, max_age) - deferred(e);
    smoothed.min(cash + units_value_aged(e, c, units, Read::Raw, max_age))
}

/// What a deposit is valued against: the units at the entry price (the raw
/// price, or the price before an unconfirmed fall), not smoothed: a
/// depositor right after a NAV step pays the new NAV and does not collect the
/// week's release. Never below `value`.
fn entry_value(e: &Env, c: &Config, max_age: u64) -> i128 {
    let units = get(e, &DataKey::Units);
    let cash = idle(e, c) + get(e, &DataKey::InTransit);
    cash + units_value_aged(e, c, units, Read::Entry, max_age)
}

/// Idle USDC the engine can take back: a positive deferral is a gain still
/// being released, held as cash on the adapter, so withdrawing it would leave
/// the adapter's value negative (tenth-pass review).
/// No price read: it must work while the feed is halted.
fn withdrawable(e: &Env, c: &Config) -> i128 {
    (idle(e, c) - deferred(e).max(0)).max(0)
}

/// The part of past fills' raw-versus-unlocked difference not released yet.
/// A fill trades units at the raw price while they are valued at the
/// unlocked one: booking the difference at once would release the locked
/// part of a NAV rise in one step (a redemption) or drop and re-release it
/// (a subscription), both front-runnable. It is released on the oracle's own
/// schedule instead (stateful fuzz, ninth pass).
fn deferred(e: &Env) -> i128 {
    deferred_for(e, &config(e))
}

/// A negative (subscription) deferral stands for the part of the bought
/// units' raw value the unlocked price has not reached yet. A fall after the
/// fill makes the unlocked price snap to the raw one, so it is void from then
/// on, for good (stateful fuzz F-C: kept, a later rise released it at once).
/// "After" is told by the oracle's fall count, not by time: a fall in the
/// fill's own ledger has the same timestamp and still voids it (audit
/// 2026-12-21).
fn deferred_for(e: &Env, c: &Config) -> i128 {
    let Some((amount, start, end, falls)) = e
        .storage()
        .instance()
        .get::<_, (i128, u64, u64, u64)>(&DataKey::Deferred)
    else {
        return 0;
    };
    let now = e.ledger().timestamp();
    if now >= end || end <= start {
        return 0;
    }
    if amount < 0 && UnlockedPriceClient::new(e, &c.oracle).fall_count(&c.feed) != falls {
        return 0;
    }
    // remaining fraction of the span
    let span = (end - start) as i128;
    let left = (end - now) as i128;
    amount.checked_mul(left).map_or(amount, |v| v / span)
}

/// Defers the raw-versus-unlocked difference of `units` just traded.
///
/// A negative (subscription) deferral stands for value the held units have
/// not unlocked yet, so it is kept within that room: it never exceeds
/// `units x (raw - unlocked)` of the units held after the fill, and it ends
/// with the feed's current release. Both then run off to 0 together, so the
/// raw cap never binds on a deferral and a later rise cannot lift it at once
/// (stateful fuzz: merging a redemption's and a subscription's deferrals over
/// different spans left a negative remainder past the release).
fn defer(e: &Env, c: &Config, units: i128, fill: Fill) {
    let gap =
        (units_value(e, c, units, Read::Raw) - units_value(e, c, units, Read::Unlocked)).max(0);
    let now = e.ledger().timestamp();
    let feed_end = UnlockedPriceClient::new(e, &c.oracle).unlock_end(&c.feed);
    let signed = if feed_end <= now {
        0
    } else {
        match fill {
            Fill::Redemption => gap,
            Fill::Subscription => -gap,
        }
    };
    let stored = e
        .storage()
        .instance()
        .get::<_, (i128, u64, u64, u64)>(&DataKey::Deferred);
    if stored.is_none() && signed == 0 {
        return;
    }
    let held: i128 = get(e, &DataKey::Units);
    let after = match fill {
        Fill::Subscription => held + units,
        Fill::Redemption => held - units,
    };
    let mut amount = deferred(e) + signed;
    let end = if amount < 0 {
        let room =
            (units_value(e, c, after, Read::Raw) - units_value(e, c, after, Read::Unlocked)).max(0);
        amount = amount.max(-room);
        feed_end
    } else {
        feed_end.max(stored.map_or(0, |d| d.2))
    };
    if amount == 0 || end <= now {
        e.storage().instance().remove(&DataKey::Deferred);
        return;
    }
    let falls = UnlockedPriceClient::new(e, &c.oracle).fall_count(&c.feed);
    e.storage()
        .instance()
        .set(&DataKey::Deferred, &(amount, now, end, falls));
}

#[derive(Clone, Copy, PartialEq)]
enum Fill {
    /// `usdc` paid for `units`.
    Subscription,
    /// `units` sold for `usdc`.
    Redemption,
}

/// `usdc` must be within `max_slippage_bps` of the raw oracle value of
/// `units`, and what the fill loses against that value must fit in the
/// window's loss budget. `uncounted` is USDC already on the adapter for this
/// fill whose units are still booked (`receive_redemption`), taken out of the
/// value the budget is measured on.
fn check_fill(e: &Env, c: &Config, usdc: i128, units: i128, fill: Fill, uncounted: i128) {
    if let Err(err) = try_fill(e, c, usdc, units, fill, uncounted) {
        panic_with_error!(e, err);
    }
}

/// `check_fill` without panicking: on an error nothing is written.
fn try_fill(
    e: &Env,
    c: &Config,
    usdc: i128,
    units: i128,
    fill: Fill,
    uncounted: i128,
) -> Result<(), AdapterError> {
    let fair = units_value(e, c, units, Read::Raw);
    if (usdc - fair).abs() * BPS > fair * c.max_slippage_bps as i128 {
        return Err(AdapterError::SlippageTooHigh);
    }
    // Every deviation from fair is charged, gains included: a fill booked
    // better than fair raises `total_value` for the holders who exit next,
    // so an operator key could otherwise mint value 1% per fill, unbudgeted
    // (fourteenth pass, 2026-12-18).
    let deviation = (usdc - fair).abs();
    if deviation > 0 {
        charge_loss(e, c, deviation, uncounted)?;
    }
    defer(e, c, units, fill);
    Ok(())
}

fn loss_budget_bps(e: &Env) -> u32 {
    e.storage()
        .instance()
        .get(&DataKey::LossBudget)
        .unwrap_or(DEFAULT_LOSS_BUDGET_BPS)
}

/// The current window, reset once `LOSS_WINDOW_SECS` have passed, and the
/// loss of the window before it when that one ended less than a window ago:
/// any `LOSS_WINDOW_SECS` span then overlaps at most these two, so charging
/// both against the budget bounds the loss over every such span, not only
/// within one window.
///
/// The fourth field is the value the budget is measured on, fixed when the
/// window's first loss is charged (0 until then): a large redemption shrinks
/// the position, and measuring later fills on what is left would block every
/// redemption after it for the rest of the window.
fn loss_windows(e: &Env) -> (u64, i128, i128, i128, i128) {
    // The fifth field is the previous window's own base: its carried loss is
    // judged against the value it was measured on (a large redemption must not
    // block the next window), but that base is never carried further, so a
    // stale high base cannot outlive the position (ninth and tenth passes).
    let now = e.ledger().timestamp();
    let stored = e
        .storage()
        .instance()
        .get::<_, (u64, i128, i128, i128, i128)>(&DataKey::LossWindow);
    match stored {
        Some(w) if now < w.0.saturating_add(LOSS_WINDOW_SECS) => w,
        Some((start, loss, _, base, _)) if now < start.saturating_add(2 * LOSS_WINDOW_SECS) => {
            (now, 0, loss, 0, base)
        }
        _ => (now, 0, 0, 0, 0),
    }
}

fn loss_window(e: &Env) -> (u64, i128) {
    let (start, loss, _, _, _) = loss_windows(e);
    (start, loss)
}

/// Adds a fill's deviation from fair to the window, refusing it past the
/// budget. A gain is charged like a loss, never netted against one: a fill
/// better than fair does not buy room for a worse one.
fn charge_loss(e: &Env, c: &Config, loss: i128, uncounted: i128) -> Result<(), AdapterError> {
    let (start, used, prev, stored_base, prev_base) = loss_windows(e);
    let now_value = value(e, c) - uncounted;
    // This window's base: today's value at its first loss, then the larger of
    // that and today's. The carried loss may use its own window's base.
    let base = if used == 0 {
        now_value
    } else {
        now_value.max(stored_base)
    };
    let limit = if prev > 0 { base.max(prev_base) } else { base };
    let budget = limit * loss_budget_bps(e) as i128 / BPS;
    if prev + used + loss > budget {
        return Err(AdapterError::LossBudgetExceeded);
    }
    e.storage().instance().set(
        &DataKey::LossWindow,
        &(start, used + loss, prev, base, prev_base),
    );
    Ok(())
}

fn positive(e: &Env, amount: i128) {
    if amount <= 0 {
        panic_with_error!(e, AdapterError::InvalidAmount);
    }
}

#[contractimpl]
impl PrivateCreditAdapter {
    pub fn __constructor(e: &Env, owner: Address, config: Config) {
        validate(e, &config);
        ownable::set_owner(e, &owner);
        e.storage().instance().set(&DataKey::Config, &config);
        bump(e);
    }

    // ------------------------------------------------------------ owner

    #[only_owner]
    pub fn set_operator(e: &Env, operator: Address) {
        let mut c = config(e);
        c.operator = operator.clone();
        e.storage().instance().set(&DataKey::Config, &c);
        bump(e);
        OperatorSet { operator }.publish(e);
    }

    /// Most the fills may lose against the oracle in a 7-day window, in bps
    /// of the position's value, at most `MAX_LOSS_BUDGET_BPS`.
    #[only_owner]
    pub fn set_loss_budget(e: &Env, loss_budget_bps: u32) {
        if loss_budget_bps > MAX_LOSS_BUDGET_BPS {
            panic_with_error!(e, AdapterError::InvalidConfig);
        }
        e.storage()
            .instance()
            .set(&DataKey::LossBudget, &loss_budget_bps);
        bump(e);
        LossBudgetSet { loss_budget_bps }.publish(e);
    }

    #[only_owner]
    pub fn set_limits(e: &Env, max_age: u64, max_slippage_bps: u32) {
        let mut c = config(e);
        c.max_age = max_age;
        c.max_slippage_bps = max_slippage_bps;
        validate(e, &c);
        e.storage().instance().set(&DataKey::Config, &c);
        bump(e);
        LimitsSet {
            max_age,
            max_slippage_bps,
        }
        .publish(e);
    }

    /// Sets or clears the CCTP route `dispatch` burns to. Owner only: the
    /// recipient decides where the vault's capital goes, so production puts
    /// this behind the owner multisig.
    #[only_owner]
    pub fn set_bridge(e: &Env, bridge: Option<Bridge>) {
        if let Some(b) = &bridge {
            if b.max_fee_bps > MAX_BRIDGE_FEE_BPS
                || (b.min_finality != 1000 && b.min_finality != 2000)
                || b.mint_recipient == BytesN::from_array(e, &[0; 32])
            {
                panic_with_error!(e, AdapterError::InvalidConfig);
            }
            e.storage().instance().set(&DataKey::Bridge, b);
        } else {
            e.storage().instance().remove(&DataKey::Bridge);
        }
        bump(e);
        BridgeSet { bridge }.publish(e);
    }

    /// Sets or clears Circle's MessageTransmitter, which `receive_redemption`
    /// calls to mint redemption proceeds straight to the adapter.
    #[only_owner]
    pub fn set_transmitter(e: &Env, transmitter: Option<Address>) {
        match &transmitter {
            Some(t) => e.storage().instance().set(&DataKey::Transmitter, t),
            None => e.storage().instance().remove(&DataKey::Transmitter),
        }
        bump(e);
        TransmitterSet { transmitter }.publish(e);
    }

    /// Recognises a loss on USDC sent to the operator that will not come
    /// back (failed bridge, lost order): removes it from `total_value` so the
    /// loss is shared by every holder now instead of the last ones out.
    #[only_owner]
    pub fn write_off_transit(e: &Env, amount: i128) {
        positive(e, amount);
        require_vault_paused(e, &config(e).engine);
        let in_transit = get(e, &DataKey::InTransit);
        if amount > in_transit {
            panic_with_error!(e, AdapterError::ExceedsInTransit);
        }
        put(e, &DataKey::InTransit, in_transit - amount);
        WrittenOff { amount }.publish(e);
    }

    /// Removes booked units the Safe does not hold (a fill booked by a
    /// stolen operator key, a reconciliation gap): `total_value` falls at
    /// once, shared by every holder, instead of the fills' 1% band and the
    /// loss budget taking weeks to undo it. Vault paused only, like every
    /// other write-off.
    #[only_owner]
    pub fn write_off_units(e: &Env, units: i128) {
        positive(e, units);
        require_vault_paused(e, &config(e).engine);
        let held = get(e, &DataKey::Units);
        if units > held {
            panic_with_error!(e, AdapterError::ExceedsUnits);
        }
        put(e, &DataKey::Units, held - units);
        UnitsWrittenOff { units }.publish(e);
    }

    // ------------------------------------------------------------ operator

    /// Sends idle USDC on its way to the fund: burned through CCTP to the
    /// configured account when a bridge is set, else to the operator. Either
    /// way it is in transit until `confirm_subscription` books the units.
    pub fn dispatch(e: &Env, amount: i128) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, amount);
        // Nothing leaves for the partner while the vault is paused (an incident);
        // fills and bookings still work, to bring value back.
        if VaultQueueClient::new(e, &EngineViewClient::new(e, &c.engine).vault()).paused() {
            panic_with_error!(e, AdapterError::VaultPaused);
        }
        if amount > idle(e, &c) {
            panic_with_error!(e, AdapterError::InsufficientIdle);
        }
        // With the whole vault allocated, idle USDC on the adapter is what pays
        // queued exits. The part the queue needs beyond the vault's own
        // liquidity stays here for the curator to deallocate; only the rest
        // can leave. The engine's value is summed here, this adapter included,
        // because the vault cannot call back into an adapter on the stack.
        let engine = EngineViewClient::new(e, &c.engine);
        let me = e.current_contract_address();
        let mut deployed = <Self as StrategyAdapter>::total_value(e.clone());
        for a in engine.adapters().iter() {
            if a != me {
                deployed += StrategyAdapterClient::new(e, &a).total_value();
            }
        }
        let shortfall = VaultQueueClient::new(e, &engine.vault()).queue_shortfall_given(&deployed);
        // Kept back from what the curator can actually take back: a positive
        // deferral is idle cash that cannot be deallocated yet, so leaving
        // only `shortfall` idle could still leave the queue waiting (audit
        // 2026-12-21).
        if shortfall > 0 && withdrawable(e, &c) - amount < shortfall {
            panic_with_error!(e, AdapterError::QueueWaiting);
        }
        let token = token::Client::new(e, &c.asset);
        // What is booked in transit: CCTP may keep up to `max_fee`, so only
        // what is sure to arrive counts towards the share price.
        let booked = match e.storage().instance().get::<_, Bridge>(&DataKey::Bridge) {
            Some(b) => {
                if amount % 10 != 0 {
                    panic_with_error!(e, AdapterError::NotBridgeable);
                }
                // In 7 dp units, a whole number of CCTP's 6 dp units.
                let max_fee = amount * b.max_fee_bps as i128 / BPS / 10 * 10;
                // The allowance lives for this call only in practice: it is
                // exactly `amount` and the messenger uses all of it.
                token.approve(
                    &me,
                    &b.token_messenger,
                    &amount,
                    &(e.ledger().sequence() + 100),
                );
                TokenMessengerClient::new(e, &b.token_messenger).deposit_for_burn(
                    &me,
                    &amount,
                    &b.domain,
                    &b.mint_recipient,
                    &c.asset,
                    &BytesN::from_array(e, &[0; 32]),
                    &max_fee,
                    &b.min_finality,
                );
                Bridged {
                    amount,
                    domain: b.domain,
                    mint_recipient: b.mint_recipient,
                    max_fee,
                }
                .publish(e);
                amount - max_fee
            }
            None => {
                token.transfer(&me, &c.operator, &amount);
                amount
            }
        };
        put(e, &DataKey::InTransit, get(e, &DataKey::InTransit) + booked);
        Dispatched { amount }.publish(e);
    }

    /// Returns USDC that could not be invested back to the adapter.
    pub fn cancel_transit(e: &Env, amount: i128) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, amount);
        let in_transit = get(e, &DataKey::InTransit);
        if amount > in_transit {
            panic_with_error!(e, AdapterError::ExceedsInTransit);
        }
        token::Client::new(e, &c.asset).transfer(
            &c.operator,
            e.current_contract_address(),
            &amount,
        );
        put(e, &DataKey::InTransit, in_transit - amount);
        TransitCancelled { amount }.publish(e);
    }

    /// Books `units` received for `usdc` of the in-transit amount, for the
    /// fund order `order` (its hash on Ethereum). An order is booked once:
    /// a retried booking after a crash cannot add units with nothing behind
    /// them (`OrderBooked`).
    pub fn confirm_subscription(e: &Env, usdc: i128, units: i128, order: BytesN<32>) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, usdc);
        positive(e, units);
        let key = DataKey::Order(order.clone());
        if e.storage().persistent().has(&key) {
            panic_with_error!(e, AdapterError::OrderBooked);
        }
        let in_transit = get(e, &DataKey::InTransit);
        if usdc > in_transit {
            panic_with_error!(e, AdapterError::ExceedsInTransit);
        }
        check_fill(e, &c, usdc, units, Fill::Subscription, 0);
        put(e, &DataKey::InTransit, in_transit - usdc);
        put(e, &DataKey::Units, get(e, &DataKey::Units) + units);
        // Kept (and extended) like the other persistent entries: an archived
        // entry is restored, never read as missing.
        e.storage().persistent().set(&key, &true);
        e.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        SubscriptionConfirmed { order, usdc, units }.publish(e);
    }

    /// Whether `order` was booked by `confirm_subscription`.
    pub fn order_booked(e: &Env, order: BytesN<32>) -> bool {
        e.storage().persistent().has(&DataKey::Order(order))
    }

    /// Pays `usdc` from the operator into the adapter and removes the `units`
    /// it redeemed, atomically.
    pub fn settle_redemption(e: &Env, units: i128, usdc: i128) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, units);
        positive(e, usdc);
        let held = get(e, &DataKey::Units);
        if units > held {
            panic_with_error!(e, AdapterError::ExceedsUnits);
        }
        check_fill(e, &c, usdc, units, Fill::Redemption, 0);
        token::Client::new(e, &c.asset).transfer(&c.operator, e.current_contract_address(), &usdc);
        put(e, &DataKey::Units, held - units);
        RedemptionSettled { units, usdc }.publish(e);
    }

    /// Completes the CCTP transfer of redemption proceeds and removes the
    /// `units` they paid for, atomically. The burn on Ethereum names the
    /// adapter (its 32-byte contract id) as both `mintRecipient` and
    /// `destinationCaller`: the USDC can only be minted by this call, never
    /// relayed by a third party, so it is never on the adapter while the units
    /// it replaces are still booked, and never on an operator account.
    ///
    /// What is booked is the adapter's balance change across the mint (net of
    /// any CCTP fee, already in 7 decimals), not a reported amount, and it must
    /// be within `max_slippage_bps` of the oracle value of `units`.
    pub fn receive_redemption(e: &Env, units: i128, message: Bytes, attestation: Bytes) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, units);
        let held = get(e, &DataKey::Units);
        if units > held {
            panic_with_error!(e, AdapterError::ExceedsUnits);
        }
        let transmitter: Address = e
            .storage()
            .instance()
            .get(&DataKey::Transmitter)
            .unwrap_or_else(|| panic_with_error!(e, AdapterError::NoTransmitter));
        let message_hash = e.crypto().sha256(&message).to_bytes();
        let before = balance(e, &c);
        MessageTransmitterClient::new(e, &transmitter).receive_message(
            &e.current_contract_address(),
            &message,
            &attestation,
        );
        let usdc = balance(e, &c) - before;
        if usdc <= 0 {
            panic_with_error!(e, AdapterError::NothingReceived);
        }
        // With a halted or stale price the mint must still complete (the
        // queue is waiting for this USDC and the message expires): hold it
        // unbooked, value-neutral, until `book_received` can check the fill.
        // Likewise when the fill is outside the slippage band or the loss
        // budget: reverting would strand the minted USDC's message.
        if try_units_value(e, &c, units).is_none()
            || try_fill(e, &c, usdc, units, Fill::Redemption, usdc).is_err()
        {
            put(e, &DataKey::Unbooked, get(e, &DataKey::Unbooked) + usdc);
            RedemptionReceived {
                units,
                usdc,
                booked: false,
                message_hash,
            }
            .publish(e);
            return;
        }
        // The minted USDC is already idle while its units are still booked;
        // `try_fill` above already charged the fill.
        put(e, &DataKey::Units, held - units);
        RedemptionReceived {
            units,
            usdc,
            booked: true,
            message_hash,
        }
        .publish(e);
    }

    /// Books unbooked USDC against the `units` it paid for, within the fill
    /// bound: units go down, the USDC becomes idle.
    pub fn book_received(e: &Env, units: i128, usdc: i128) {
        let c = config(e);
        c.operator.require_auth();
        positive(e, units);
        positive(e, usdc);
        let held = get(e, &DataKey::Units);
        if units > held {
            panic_with_error!(e, AdapterError::ExceedsUnits);
        }
        let unbooked = get(e, &DataKey::Unbooked);
        if usdc > unbooked {
            panic_with_error!(e, AdapterError::ExceedsUnbooked);
        }
        check_fill(e, &c, usdc, units, Fill::Redemption, 0);
        put(e, &DataKey::Unbooked, unbooked - usdc);
        put(e, &DataKey::Units, held - units);
        ReceivedBooked { units, usdc }.publish(e);
    }

    /// Owner, vault paused: sets idle USDC aside as unbooked. For proceeds
    /// that reached the adapter outside `receive_redemption` (a burn relayed
    /// by a third party) while their units are still booked: counted twice
    /// until then. The operator then books them with `book_received`.
    #[only_owner]
    pub fn hold_received(e: &Env, usdc: i128) {
        let c = config(e);
        positive(e, usdc);
        require_vault_paused(e, &c.engine);
        if usdc > idle(e, &c) {
            panic_with_error!(e, AdapterError::ExceedsUnbooked);
        }
        put(e, &DataKey::Unbooked, get(e, &DataKey::Unbooked) + usdc);
        ReceivedHeld { usdc }.publish(e);
    }

    /// Owner, vault paused: turns unbooked USDC back into idle USDC, for
    /// proceeds that cannot be booked (no units left, or a written-off
    /// recovery). Value moves up by `usdc` at once, hence the pause. Without
    /// it, unbooked USDC is outside the books and `remove_adapter` would
    /// strand it.
    #[only_owner]
    pub fn release_unbooked(e: &Env, usdc: i128) {
        let c = config(e);
        positive(e, usdc);
        require_vault_paused(e, &c.engine);
        let unbooked = get(e, &DataKey::Unbooked);
        if usdc > unbooked {
            panic_with_error!(e, AdapterError::ExceedsUnbooked);
        }
        put(e, &DataKey::Unbooked, unbooked - usdc);
        UnbookedReleased { usdc }.publish(e);
    }

    /// Fill differences still being released into `total_value`.
    pub fn deferred(e: &Env) -> i128 {
        deferred(e)
    }

    pub fn unbooked(e: &Env) -> i128 {
        get(e, &DataKey::Unbooked)
    }

    // ------------------------------------------------------------ views

    pub fn config(e: &Env) -> Config {
        config(e)
    }

    pub fn bridge(e: &Env) -> Option<Bridge> {
        e.storage().instance().get(&DataKey::Bridge)
    }

    pub fn transmitter(e: &Env) -> Option<Address> {
        e.storage().instance().get(&DataKey::Transmitter)
    }

    pub fn in_transit(e: &Env) -> i128 {
        get(e, &DataKey::InTransit)
    }

    pub fn units(e: &Env) -> i128 {
        get(e, &DataKey::Units)
    }

    pub fn loss_budget_bps(e: &Env) -> u32 {
        loss_budget_bps(e)
    }

    /// The current fill-loss window: (start, loss booked in it).
    pub fn loss_window(e: &Env) -> (u64, i128) {
        loss_window(e)
    }

    /// Loss of the previous window, still charged against the budget until
    /// it ended a full window ago.
    pub fn loss_carried(e: &Env) -> i128 {
        loss_windows(e).2
    }

    /// Value the counted losses are measured on (0 when none is counted).
    pub fn loss_base(e: &Env) -> i128 {
        loss_windows(e).3
    }

    /// Base the carried loss was measured on (0 when nothing is carried).
    pub fn loss_prev_base(e: &Env) -> i128 {
        loss_windows(e).4
    }
}

#[contractimpl]
impl StrategyAdapter for PrivateCreditAdapter {
    fn asset(e: Env) -> Address {
        config(&e).asset
    }

    fn total_value(e: Env) -> i128 {
        value(&e, &config(&e))
    }

    fn value_for(e: Env, side: Side, max_age: u64) -> i128 {
        let c = config(&e);
        match side {
            Side::Exit => value_aged(&e, &c, max_age),
            Side::Entry => entry_value(&e, &c, max_age).max(value_aged(&e, &c, max_age)),
        }
    }

    fn available(e: Env) -> i128 {
        withdrawable(&e, &config(&e))
    }

    /// USDC is already on the adapter (sent by the vault); it stays idle
    /// until the operator dispatches it.
    fn deposit(e: Env, amount: i128) {
        config(&e).engine.require_auth();
        positive(&e, amount);
    }

    fn withdraw(e: Env, amount: i128, to: Address) -> i128 {
        let c = config(&e);
        c.engine.require_auth();
        positive(&e, amount);
        if amount > withdrawable(&e, &c) {
            panic_with_error!(&e, AdapterError::InsufficientIdle);
        }
        token::Client::new(&e, &c.asset).transfer(&e.current_contract_address(), &to, &amount);
        amount
    }
}

#[contractimpl(contracttrait)]
impl Ownable for PrivateCreditAdapter {
    /// Disabled: every contract needs its owner (pause, configuration,
    /// write-offs); renouncing would freeze it.
    fn renounce_ownership(e: &Env) {
        panic_with_error!(e, AdapterError::RenounceDisabled);
    }
}
