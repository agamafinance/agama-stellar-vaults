//! Agama-specific storage. Token balances, allowances, supply, the vault
//! asset, ownership and the pause flag live in the OpenZeppelin modules.

use soroban_sdk::{
    contracttype, symbol_short, Address, Env, IntoVal, Map, String, TryFromVal, Val,
};

use crate::{fees::FeeRates, settlement::Guardrails, State, SyncMode};

const DAY_IN_LEDGERS: u32 = 17_280;
pub const TTL_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
pub const TTL_EXTEND_TO: u32 = 60 * DAY_IN_LEDGERS;

/// A deposit (`amount` in assets) or a redemption (`amount` in shares) that
/// waits for a settlement.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub amount: i128,
    /// The epoch it joined. A proposal moves the open epoch on: the request
    /// is frozen while a proposal is pending and its epoch is no longer the
    /// open one.
    pub epoch: u64,
    /// Ledger time it was made, or last increased.
    pub requested_at: u64,
    /// Redemption in the standby pool: settled by picks, not with its epoch.
    pub standby: bool,
    /// Its place in the list of open requests (`index`).
    pub seq: u64,
}

/// What a controller can claim, already priced: `assets` against `shares`,
/// net of the entry or exit fee. Settlements at different prices add up here,
/// each at its own price.
#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Claim {
    pub assets: i128,
    pub shares: i128,
}

/// The terms of one settlement of one side.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettleData {
    /// The price: total assets and supply after the management and
    /// performance fees, before this side was settled.
    pub total_assets: i128,
    pub total_supply: i128,
    /// Deposits settled, or USDC reserved for the redemptions.
    pub assets: i128,
    /// Shares minted, or burned, entry or exit fee included.
    pub shares: i128,
    /// Entry or exit rate applied, basis points.
    pub fee_bps: u32,
    pub settled_at: u64,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    // --- instance: roles and settings
    Engine,
    /// May pause the vault, never unpause it.
    Guardian,
    ValuationManager,
    Settler,
    FeeReceiver,
    FeeRates,
    SyncMode,
    AsyncOnly,
    Lifespan,
    Guardrails,
    GuardrailsActive,
    MaxCap,
    MinDeposit,
    MinRedeem,
    MaxNavGapBps,
    RedeemCherryPick,
    // --- instance: state
    State,
    TotalAssets,
    Expiration,
    Proposed,
    /// Ledger time of the last settlement (0: none yet).
    LastSettlement,
    /// The management fee accrues from here.
    FeesSince,
    HighWaterMark,
    /// USDC of the deposit requests not settled yet.
    PendingAssets,
    /// The part of it frozen by the pending proposal.
    FrozenAssets,
    /// Shares of the redemption requests settled with their epoch.
    BatchShares,
    /// The part of it frozen by the pending proposal.
    FrozenShares,
    /// Shares of the redemption requests settled by picks.
    StandbyShares,
    /// USDC owed to settled redemptions.
    ReservedAssets,
    // Open epochs, next settlement ids, last settled epochs. Deposits use odd
    // numbers, redemptions even ones.
    DepositEpoch,
    RedeemEpoch,
    DepositSettleId,
    RedeemSettleId,
    DepositSettled,
    RedeemSettled,
    /// The settlement `close` priced the standby pool at.
    ClosingSettleId,
    /// Lists of open requests (`index`): next number, first page in use.
    DepositNext,
    DepositFirstPage,
    RedeemNext,
    RedeemFirstPage,
    // --- persistent
    /// Settlement id an epoch was frozen for.
    EpochSettle(u64),
    Settle(u64),
    DepositRequest(Address),
    RedeemRequest(Address),
    DepositClaim(Address),
    RedeemClaim(Address),
    /// Sequence number -> controller.
    DepositPage(u64),
    RedeemPage(u64),
    /// (controller, operator)
    Operator(Address, Address),
}

pub fn bump_instance(e: &Env) {
    e.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn get<V: TryFromVal<Env, Val>>(e: &Env, key: &DataKey) -> Option<V> {
    e.storage().instance().get(key)
}

fn set<V: IntoVal<Env, Val>>(e: &Env, key: &DataKey, v: &V) {
    e.storage().instance().set(key, v);
    bump_instance(e);
}

fn set_option<V: IntoVal<Env, Val>>(e: &Env, key: &DataKey, v: &Option<V>) {
    match v {
        Some(v) => set(e, key, v),
        None => e.storage().instance().remove(key),
    }
}

fn pget<V: TryFromVal<Env, Val>>(e: &Env, key: &DataKey) -> Option<V> {
    e.storage().persistent().get(key)
}

fn pset<V: IntoVal<Env, Val>>(e: &Env, key: &DataKey, v: Option<&V>) {
    let s = e.storage().persistent();
    match v {
        Some(v) => {
            s.set(key, v);
            s.extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }
        None => s.remove(key),
    }
}

/// Getter and setter of an instance entry with a default.
macro_rules! entry {
    ($get:ident, $set:ident, $key:ident, $t:ty, $default:expr) => {
        pub fn $get(e: &Env) -> $t {
            get(e, &DataKey::$key).unwrap_or($default)
        }
        pub fn $set(e: &Env, v: $t) {
            set(e, &DataKey::$key, &v);
        }
    };
}

/// Same for an entry the constructor always writes.
macro_rules! required {
    ($get:ident, $set:ident, $key:ident, $t:ty) => {
        pub fn $get(e: &Env) -> $t {
            get(e, &DataKey::$key).unwrap()
        }
        pub fn $set(e: &Env, v: &$t) {
            set(e, &DataKey::$key, v);
        }
    };
}

required!(
    valuation_manager,
    set_valuation_manager,
    ValuationManager,
    Address
);
required!(settler, set_settler, Settler, Address);
required!(fee_receiver, set_fee_receiver, FeeReceiver, Address);
required!(fee_rates, set_fee_rates, FeeRates, FeeRates);
required!(guardrails, set_guardrails, Guardrails, Guardrails);
required!(max_nav_gap_bps, set_max_nav_gap_bps, MaxNavGapBps, u32);

entry!(state, set_state, State, State, State::Open);
entry!(sync_mode, set_sync_mode, SyncMode, SyncMode, SyncMode::None);
entry!(async_only, set_async_only, AsyncOnly, bool, false);
entry!(lifespan, set_lifespan, Lifespan, u64, 0);
entry!(
    guardrails_active,
    set_guardrails_active,
    GuardrailsActive,
    bool,
    true
);
entry!(max_cap, set_max_cap, MaxCap, i128, i128::MAX);
entry!(
    min_deposit,
    set_min_deposit,
    MinDeposit,
    i128,
    crate::DEFAULT_MIN_DEPOSIT
);
entry!(
    min_redeem,
    set_min_redeem,
    MinRedeem,
    i128,
    crate::DEFAULT_MIN_REDEEM
);
entry!(
    redeem_cherry_pick,
    set_redeem_cherry_pick,
    RedeemCherryPick,
    bool,
    true
);

entry!(total_assets, set_total_assets, TotalAssets, i128, 0);
entry!(expiration, set_expiration, Expiration, u64, 0);
entry!(last_settlement, set_last_settlement, LastSettlement, u64, 0);
entry!(fees_since, set_fees_since, FeesSince, u64, 0);
entry!(
    high_water_mark,
    set_high_water_mark,
    HighWaterMark,
    i128,
    crate::accounting::PPS_SCALE
);
entry!(pending_assets, set_pending_assets, PendingAssets, i128, 0);
entry!(frozen_assets, set_frozen_assets, FrozenAssets, i128, 0);
entry!(batch_shares, set_batch_shares, BatchShares, i128, 0);
entry!(frozen_shares, set_frozen_shares, FrozenShares, i128, 0);
entry!(standby_shares, set_standby_shares, StandbyShares, i128, 0);
entry!(
    reserved_assets,
    set_reserved_assets,
    ReservedAssets,
    i128,
    0
);
entry!(deposit_epoch, set_deposit_epoch, DepositEpoch, u64, 1);
entry!(redeem_epoch, set_redeem_epoch, RedeemEpoch, u64, 2);
entry!(
    deposit_settle_id,
    set_deposit_settle_id,
    DepositSettleId,
    u64,
    1
);
entry!(
    redeem_settle_id,
    set_redeem_settle_id,
    RedeemSettleId,
    u64,
    2
);
entry!(deposit_settled, set_deposit_settled, DepositSettled, u64, 0);
entry!(redeem_settled, set_redeem_settled, RedeemSettled, u64, 0);
entry!(
    closing_settle_id,
    set_closing_settle_id,
    ClosingSettleId,
    u64,
    0
);

/// Shares of every redemption request not settled yet.
pub fn pending_shares(e: &Env) -> i128 {
    batch_shares(e) + standby_shares(e)
}

pub fn engine(e: &Env) -> Option<Address> {
    get(e, &DataKey::Engine)
}

pub fn set_engine(e: &Env, engine: &Address) {
    set(e, &DataKey::Engine, engine);
}

pub fn guardian(e: &Env) -> Option<Address> {
    get(e, &DataKey::Guardian)
}

pub fn set_guardian(e: &Env, guardian: &Option<Address>) {
    set_option(e, &DataKey::Guardian, guardian);
}

pub fn proposed(e: &Env) -> Option<i128> {
    get(e, &DataKey::Proposed)
}

pub fn set_proposed(e: &Env, total_assets: Option<i128>) {
    set_option(e, &DataKey::Proposed, &total_assets);
}

// ---------------------------------------------------------------- persistent

pub fn epoch_settle(e: &Env, epoch: u64) -> Option<u64> {
    pget(e, &DataKey::EpochSettle(epoch))
}

pub fn set_epoch_settle(e: &Env, epoch: u64, settle_id: u64) {
    pset(e, &DataKey::EpochSettle(epoch), Some(&settle_id));
}

pub fn settle_data(e: &Env, id: u64) -> Option<SettleData> {
    pget(e, &DataKey::Settle(id))
}

pub fn set_settle_data(e: &Env, id: u64, d: &SettleData) {
    pset(e, &DataKey::Settle(id), Some(d));
}

/// The two sides keep the same records under their own keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Deposit,
    Redeem,
}

impl Side {
    fn request_key(self, controller: &Address) -> DataKey {
        match self {
            Side::Deposit => DataKey::DepositRequest(controller.clone()),
            Side::Redeem => DataKey::RedeemRequest(controller.clone()),
        }
    }

    fn next_key(self) -> DataKey {
        match self {
            Side::Deposit => DataKey::DepositNext,
            Side::Redeem => DataKey::RedeemNext,
        }
    }

    fn first_page_key(self) -> DataKey {
        match self {
            Side::Deposit => DataKey::DepositFirstPage,
            Side::Redeem => DataKey::RedeemFirstPage,
        }
    }

    fn page_key(self, page: u64) -> DataKey {
        match self {
            Side::Deposit => DataKey::DepositPage(page),
            Side::Redeem => DataKey::RedeemPage(page),
        }
    }

    fn claim_key(self, controller: &Address) -> DataKey {
        match self {
            Side::Deposit => DataKey::DepositClaim(controller.clone()),
            Side::Redeem => DataKey::RedeemClaim(controller.clone()),
        }
    }
}

/// Next sequence number of a side's list.
pub fn next_seq(e: &Env, side: Side) -> u64 {
    get(e, &side.next_key()).unwrap_or(0)
}

pub fn set_next_seq(e: &Env, side: Side, v: u64) {
    set(e, &side.next_key(), &v);
}

pub fn first_page(e: &Env, side: Side) -> u64 {
    get(e, &side.first_page_key()).unwrap_or(0)
}

pub fn set_first_page(e: &Env, side: Side, v: u64) {
    set(e, &side.first_page_key(), &v);
}

pub fn page(e: &Env, side: Side, page: u64) -> Option<Map<u64, Address>> {
    pget(e, &side.page_key(page))
}

pub fn set_page(e: &Env, side: Side, page: u64, v: Option<&Map<u64, Address>>) {
    pset(e, &side.page_key(page), v);
}

pub fn request(e: &Env, side: Side, controller: &Address) -> Option<Request> {
    pget(e, &side.request_key(controller))
}

pub fn set_request(e: &Env, side: Side, controller: &Address, r: Option<&Request>) {
    pset(e, &side.request_key(controller), r);
}

pub fn claim(e: &Env, side: Side, controller: &Address) -> Claim {
    pget(e, &side.claim_key(controller)).unwrap_or_default()
}

pub fn set_claim(e: &Env, side: Side, controller: &Address, c: Option<&Claim>) {
    pset(e, &side.claim_key(controller), c);
}

pub fn is_operator(e: &Env, controller: &Address, operator: &Address) -> bool {
    pget(e, &DataKey::Operator(controller.clone(), operator.clone())).unwrap_or(false)
}

pub fn set_operator(e: &Env, controller: &Address, operator: &Address, approved: bool) {
    pset(
        e,
        &DataKey::Operator(controller.clone(), operator.clone()),
        approved.then_some(&true),
    );
}

/// The token metadata as the Stellar token SDK stores it.
#[contracttype]
#[derive(Clone)]
pub struct TokenMetadata {
    pub decimal: u32,
    pub name: String,
    pub symbol: String,
}

/// Copies the metadata under `METADATA`, the key of the Stellar token SDK:
/// explorers read it there and do not know the OpenZeppelin key. Written once
/// by the constructor; the views read the OpenZeppelin entry.
pub fn set_explorer_metadata(e: &Env, decimal: u32, name: &String, symbol: &String) {
    e.storage().instance().set(
        &symbol_short!("METADATA"),
        &TokenMetadata {
            decimal,
            name: name.clone(),
            symbol: symbol.clone(),
        },
    );
}
