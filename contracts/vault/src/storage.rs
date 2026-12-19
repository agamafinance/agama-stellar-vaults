//! Agama-specific storage. Token balances, allowances, supply, the vault
//! asset, ownership and the pause flag live in the OpenZeppelin modules.

use soroban_sdk::{contracttype, Address, Env};

use crate::queue::RedeemRequest;

const DAY_IN_LEDGERS: u32 = 17_280;
pub const TTL_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
pub const TTL_EXTEND_TO: u32 = 60 * DAY_IN_LEDGERS;

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Engine,
    /// Next id to process.
    QueueHead,
    /// Next id to assign.
    QueueTail,
    /// Shares in custody for pending requests.
    PendingShares,
    CancelDelay,
    DepositsClosed,
    QueueSurplus,
    /// USDC owed to processed requests.
    ReservedAssets,
    Request(u64),
    Claimable(Address),
    /// May pause the vault, never unpause it.
    Guardian,
    /// [`Limits`]: freshness gates and the instant-exit budget.
    Limits,
    /// Instant exits in the rolling day, vault-wide: (used, ledger time).
    GlobalFlow,
    /// Same, per owner (persistent).
    UserFlow(Address),
}

/// The vault's NAV protection settings (docs/NAV_PROTECTION.md, measures 3
/// and 5). Owner-set, bounded.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Oldest price a deposit or an instant exit may be valued at, seconds.
    pub trade_max_age: u64,
    /// Oldest price queue processing may pay at, seconds.
    pub queue_max_age: u64,
    /// Instant exits per rolling day, all owners, in bps of total assets.
    pub global_bps: u32,
    /// Instant exits per rolling day per owner, in bps of total assets.
    pub user_bps: u32,
    /// Fee on instant exits, kept by the vault (the holders who stay).
    pub fee_bps: u32,
}

pub const DEFAULT_LIMITS: Limits = Limits {
    trade_max_age: 6 * 3_600,
    queue_max_age: 24 * 3_600,
    global_bps: 100,
    user_bps: 25,
    fee_bps: 5,
};

/// No gate and no budget beyond the adapters' own: for tests written before
/// NAV protection, and the widest a deployment may set.
pub const OPEN_LIMITS: Limits = Limits {
    trade_max_age: 15 * 86_400,
    queue_max_age: 15 * 86_400,
    global_bps: 10_000,
    user_bps: 10_000,
    fee_bps: 0,
};

pub fn limits(e: &Env) -> Limits {
    e.storage()
        .instance()
        .get(&DataKey::Limits)
        .unwrap_or(DEFAULT_LIMITS)
}

pub fn set_limits(e: &Env, l: &Limits) {
    e.storage().instance().set(&DataKey::Limits, l);
    bump_instance(e);
}

pub fn global_flow(e: &Env) -> (i128, u64) {
    e.storage()
        .instance()
        .get(&DataKey::GlobalFlow)
        .unwrap_or((0, 0))
}

pub fn set_global_flow(e: &Env, v: (i128, u64)) {
    e.storage().instance().set(&DataKey::GlobalFlow, &v);
}

pub fn user_flow(e: &Env, owner: &Address) -> (i128, u64) {
    e.storage()
        .persistent()
        .get(&DataKey::UserFlow(owner.clone()))
        .unwrap_or((0, 0))
}

pub fn set_user_flow(e: &Env, owner: &Address, v: (i128, u64)) {
    let key = DataKey::UserFlow(owner.clone());
    e.storage().persistent().set(&key, &v);
    e.storage()
        .persistent()
        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

pub fn bump_instance(e: &Env) {
    e.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn get_i128(e: &Env, key: &DataKey) -> i128 {
    e.storage().instance().get(key).unwrap_or(0)
}

fn set_i128(e: &Env, key: &DataKey, v: i128) {
    e.storage().instance().set(key, &v);
    bump_instance(e);
}

pub fn engine(e: &Env) -> Option<Address> {
    e.storage().instance().get(&DataKey::Engine)
}

pub fn set_engine(e: &Env, engine: &Address) {
    e.storage().instance().set(&DataKey::Engine, engine);
    bump_instance(e);
}

/// (amount, start, end) of the queue surplus being released.
pub fn queue_surplus(e: &Env) -> Option<(i128, u64, u64)> {
    e.storage().instance().get(&DataKey::QueueSurplus)
}

pub fn set_queue_surplus(e: &Env, s: (i128, u64, u64)) {
    e.storage().instance().set(&DataKey::QueueSurplus, &s);
}

/// Deposits closed by the owner while exits stay open (wind-down, migration).
pub fn deposits_closed(e: &Env) -> bool {
    e.storage()
        .instance()
        .get(&DataKey::DepositsClosed)
        .unwrap_or(false)
}

pub fn set_deposits_closed(e: &Env, closed: bool) {
    e.storage()
        .instance()
        .set(&DataKey::DepositsClosed, &closed);
}

/// Ledgers a queued request waits before it can be cancelled.
pub fn cancel_delay(e: &Env) -> u32 {
    e.storage()
        .instance()
        .get(&DataKey::CancelDelay)
        .unwrap_or(crate::queue::CANCEL_DELAY_LEDGERS)
}

pub fn set_cancel_delay(e: &Env, ledgers: u32) {
    e.storage().instance().set(&DataKey::CancelDelay, &ledgers);
}

pub fn pending_shares(e: &Env) -> i128 {
    get_i128(e, &DataKey::PendingShares)
}

pub fn set_pending_shares(e: &Env, v: i128) {
    set_i128(e, &DataKey::PendingShares, v)
}

pub fn reserved_assets(e: &Env) -> i128 {
    get_i128(e, &DataKey::ReservedAssets)
}

pub fn set_reserved_assets(e: &Env, v: i128) {
    set_i128(e, &DataKey::ReservedAssets, v)
}

pub fn queue_head(e: &Env) -> u64 {
    e.storage().instance().get(&DataKey::QueueHead).unwrap_or(0)
}

pub fn queue_tail(e: &Env) -> u64 {
    e.storage().instance().get(&DataKey::QueueTail).unwrap_or(0)
}

pub fn set_queue_head(e: &Env, v: u64) {
    e.storage().instance().set(&DataKey::QueueHead, &v);
    bump_instance(e);
}

pub fn set_queue_tail(e: &Env, v: u64) {
    e.storage().instance().set(&DataKey::QueueTail, &v);
    bump_instance(e);
}

pub fn request(e: &Env, id: u64) -> Option<RedeemRequest> {
    e.storage().persistent().get(&DataKey::Request(id))
}

pub fn set_request(e: &Env, id: u64, r: &RedeemRequest) {
    let key = DataKey::Request(id);
    e.storage().persistent().set(&key, r);
    e.storage()
        .persistent()
        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

pub fn remove_request(e: &Env, id: u64) {
    e.storage().persistent().remove(&DataKey::Request(id));
}

pub fn claimable(e: &Env, owner: &Address) -> i128 {
    e.storage()
        .persistent()
        .get(&DataKey::Claimable(owner.clone()))
        .unwrap_or(0)
}

pub fn set_claimable(e: &Env, owner: &Address, v: i128) {
    let key = DataKey::Claimable(owner.clone());
    if v == 0 {
        e.storage().persistent().remove(&key);
    } else {
        e.storage().persistent().set(&key, &v);
        e.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }
}

pub fn guardian(e: &Env) -> Option<Address> {
    e.storage().instance().get(&DataKey::Guardian)
}

pub fn set_guardian(e: &Env, guardian: &Option<Address>) {
    match guardian {
        Some(g) => e.storage().instance().set(&DataKey::Guardian, g),
        None => e.storage().instance().remove(&DataKey::Guardian),
    }
    bump_instance(e);
}
