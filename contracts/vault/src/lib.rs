#![no_std]
//! # agUSD: the Agama asynchronous vault
//!
//! Users deposit USDC and receive agUSD, the vault share. agUSD is the only
//! token in the system: it is yield-bearing through its share price.
//!
//! Private credit is valued by its partner and sold back on the partner's
//! schedule, so deposits and redemptions are requests (ERC-7540 style). They
//! are frozen when a valuation is proposed and settled together at that
//! valuation. The SEP-56 `deposit`, `mint`, `redeem` and `withdraw` claim what
//! was settled. Synchronous operations exist, off at deployment, and only run
//! while the settled valuation is fresh. The interface and its rules are in
//! docs/ASYNC_VAULT.md.
//!
//! - [`requests`]: requests, cancellations, claims
//! - [`settlement`]: proposals, settlements, closing
//! - [`sync`]: operations paid at once
//! - [`fees`], [`accounting`]: shares, prices, liquidity
//!
//! The SEP-41 token, ownership and pausing come from the OpenZeppelin Stellar
//! Contracts library.
//!
//! ## Invariants
//!
//! - `USDC balance = liquid_assets + pending_assets + reserved_assets`
//! - the vault holds at least `pending_shares` + the unclaimed deposit shares
//! - the claims of a settlement never exceed what it minted or reserved
//! - `total_assets` moves only in a settlement, a synchronous operation or an
//!   exit from the closed vault
//! - only `liquid_assets` can be released to the engine, and only the part the
//!   redemption requests do not need

mod accounting;
#[cfg(feature = "certora")]
#[path = "../../../certora/specs/vault.rs"]
pub mod certora_spec;
pub mod events;
mod fees;
mod index;
#[cfg(test)]
mod proptests;
mod requests;
mod settlement;
#[cfg(test)]
mod spec_props;
mod storage;
mod sync;
#[cfg(test)]
mod test;

use agama_interfaces::VaultLiquidity;
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, token, Address, Env,
    MuxedAddress, String, Vec,
};
use stellar_access::ownable::{self, Ownable};
use stellar_contract_utils::{
    math::Rounding,
    pausable::{self, Pausable},
};
use stellar_macros::{only_owner, when_not_paused};
use stellar_tokens::{
    fungible::{
        total_supply::{FungibleTotalSupply, TotalSupply, TotalSupplyOverrides},
        Base, ContractOverrides, FungibleToken,
    },
    vault::{FungibleVault, Vault, VaultOverrides},
};

pub use accounting::PPS_SCALE;
pub use fees::{FeeKind, FeeRates, MAX_FEE_RATES};
pub use index::RequestRef;
pub use settlement::{Guardrails, DEFAULT_GUARDRAILS, DEFAULT_NAV_GAP_BPS};
pub use storage::{Claim, Request, SettleData};

use accounting::Price;
use requests::Take;
use storage::Side;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum VaultError {
    InvalidAmount = 3000,
    EngineNotSet = 3001,
    InsufficientLiquidity = 3002,
    /// The USDC is needed by redemption requests.
    RedemptionsPending = 3003,
    RequestNotFound = 3004,
    /// The vault is written off (share price below 1% of par): no deposit is
    /// settled or taken.
    NoAssets = 3006,
    /// Ownership cannot be renounced: pause, engine and recovery need an owner.
    RenounceDisabled = 3007,
    /// Replacing a wired engine changes the live valuation at once: pause
    /// first.
    VaultNotPaused = 3009,
    /// The caller is not the guardian.
    NotGuardian = 3013,
    // 3005, 3008, 3010 to 3012 and 3014 to 3016 belonged to the redeem queue.
    /// The controller's request is frozen or of another kind: it can be
    /// neither increased nor replaced yet.
    OnlyOneRequest = 3020,
    /// The request is claimable, or frozen under a pending proposal.
    RequestNotCancelable = 3021,
    /// More than what is claimable.
    ExceedsClaimable = 3022,
    /// Neither the controller nor its operator.
    NotOperator = 3023,
    MaxCapReached = 3024,
    BelowMinDeposit = 3025,
    /// The settled valuation is still fresh: `expire_total_assets` first.
    ValuationFresh = 3026,
    NoProposal = 3027,
    /// Not the proposed number.
    WrongValuation = 3028,
    /// Too far from the live valuation (`max_nav_gap_bps`).
    NavGapExceeded = 3029,
    /// The price per share moves too fast; the owner can propose it.
    GuardrailsViolated = 3030,
    /// Picks must be in strictly ascending controller order.
    PicksNotSorted = 3031,
    /// A pick of nothing, of more than what is frozen, or in a settlement
    /// without redemptions.
    InvalidPick = 3032,
    /// The mode does not allow this synchronous operation.
    SyncNotAllowed = 3033,
    /// The settled valuation is no longer fresh.
    ValuationExpired = 3034,
    /// A proposal is pending: synchronous operations wait for its settlement.
    ProposalPending = 3035,
    BelowMinAssets = 3036,
    /// `set_async_only` was called: synchronous settings are gone for good.
    AsyncOnly = 3037,
    /// A setting outside its bounds.
    InvalidSetting = 3038,
    /// The exit rate can only decrease.
    ExitRateIncrease = 3039,
    VaultNotOpen = 3040,
    VaultNotClosing = 3041,
    VaultClosed = 3042,
    /// Neither the settler nor the owner.
    NotSettler = 3043,
    /// The price of a request is not known before its settlement.
    PreviewDisabled = 3044,
    BelowMinRedeem = 3045,
}

/// Which synchronous operations run while the valuation is fresh.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncMode {
    Both,
    SyncDeposit,
    SyncRedeem,
    None,
}

/// What a settlement settles. `None`: the valuation and the fees only.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettleMode {
    None,
    Deposit,
    Redeem,
    Both,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Open,
    /// No new request; waits for its final settlement.
    Closing,
    /// Any holder redeems at once, pro rata of the USDC left.
    Closed,
}

/// Launch minimums, 1 USDC and 1 agUSD (7 decimals). Each settled request
/// costs a claim, and each redemption a pick: without a minimum, dust from
/// throwaway accounts would hold back the honest exits behind it.
pub const DEFAULT_MIN_DEPOSIT: i128 = 10_000_000;
pub const DEFAULT_MIN_REDEEM: i128 = 10_000_000;

/// Longest `total_assets_lifespan`: 15 days, the adapters' own ceiling on the
/// age of a price.
pub const MAX_LIFESPAN: u64 = 15 * 86_400;

fn check_rates(e: &Env, rates: &FeeRates) {
    if !rates.within_caps() {
        panic_with_error!(e, VaultError::InvalidSetting);
    }
}

fn check_fee_receiver(e: &Env, receiver: &Address) {
    // shares minted to the vault itself could never leave
    if *receiver == e.current_contract_address() {
        panic_with_error!(e, VaultError::InvalidSetting);
    }
}

#[contract]
pub struct AgamaVaultContract;

#[contractimpl]
impl AgamaVaultContract {
    /// `asset` is the vault asset (USDC). agUSD has its decimals (offset 0).
    /// Every other setting starts at its launch value (docs/ASYNC_VAULT.md):
    /// asynchronous only, lifespan 0, redeem cherry-pick on, guardrails
    /// active, cross-check at 50 bps, no cap, requests of 1 USDC
    /// or 1 agUSD at least.
    ///
    /// `fee_rates` are the first rates. The exit rate can only decrease from
    /// here: deployed at 0, it stays 0.
    #[allow(clippy::too_many_arguments)]
    pub fn __constructor(
        e: &Env,
        owner: Address,
        asset: Address,
        name: String,
        symbol: String,
        valuation_manager: Address,
        settler: Address,
        fee_receiver: Address,
        fee_rates: FeeRates,
    ) {
        Vault::set_asset(e, asset);
        Vault::set_decimals_offset(e, 0);
        storage::set_explorer_metadata(e, Vault::decimals(e), &name, &symbol);
        Base::set_metadata(e, Vault::decimals(e), name, symbol);
        ownable::set_owner(e, &owner);
        check_rates(e, &fee_rates);
        check_fee_receiver(e, &fee_receiver);
        storage::set_valuation_manager(e, &valuation_manager);
        storage::set_settler(e, &settler);
        storage::set_fee_receiver(e, &fee_receiver);
        storage::set_fee_rates(e, &fee_rates);
        storage::set_guardrails(e, &DEFAULT_GUARDRAILS);
        storage::set_max_nav_gap_bps(e, &DEFAULT_NAV_GAP_BPS);
        storage::set_fees_since(e, e.ledger().timestamp());
    }

    // ------------------------------------------------------------ requests

    /// Asks to deposit `assets` of `owner` for `controller`, who owns the
    /// request: the owner itself, or one that approved it as operator. The USDC moves to the vault and stays the depositor's until
    /// it is settled. Returns the epoch the request joined.
    #[when_not_paused]
    pub fn request_deposit(e: &Env, assets: i128, controller: Address, owner: Address) -> u64 {
        owner.require_auth();
        require_open(e);
        requests::request_deposit(e, assets, &controller, &owner)
    }

    /// Asks to redeem `shares` of `owner` for `controller`, under the same
    /// rule. The shares move
    /// into the vault's custody and keep their part of gains and losses until
    /// they are settled. Returns the epoch the request joined.
    #[when_not_paused]
    pub fn request_redeem(e: &Env, shares: i128, controller: Address, owner: Address) -> u64 {
        owner.require_auth();
        require_open(e);
        requests::request_redeem(e, shares, &controller, &owner)
    }

    /// Takes a deposit request back, unless it is claimable or frozen under a
    /// pending proposal. The USDC goes to the controller.
    #[when_not_paused]
    pub fn cancel_request_deposit(e: &Env, controller: Address) {
        controller.require_auth();
        requests::cancel_deposit(e, &controller);
    }

    /// Takes a redemption request back, under the same rule. The shares go to
    /// the controller.
    #[when_not_paused]
    pub fn cancel_request_redeem(e: &Env, controller: Address) {
        controller.require_auth();
        requests::cancel_redeem(e, &controller);
    }

    /// Lets `operator` claim for `controller` to any receiver, make requests
    /// in its name, and redeem its shares once the vault is closed.
    pub fn set_operator(e: &Env, controller: Address, operator: Address, approved: bool) {
        controller.require_auth();
        storage::set_operator(e, &controller, &operator, approved);
        events::OperatorSet {
            controller,
            operator,
            approved,
        }
        .publish(e);
    }

    pub fn is_operator(e: &Env, controller: Address, operator: Address) -> bool {
        storage::is_operator(e, &controller, &operator)
    }

    /// Assets waiting for a settlement.
    pub fn pending_deposit_request(e: &Env, controller: Address) -> i128 {
        let (waiting, _) = requests::position(e, Side::Deposit, &controller);
        waiting.map_or(0, |r| r.amount)
    }

    /// Settled assets whose shares can be claimed.
    pub fn claimable_deposit_request(e: &Env, controller: Address) -> i128 {
        requests::position(e, Side::Deposit, &controller).1.assets
    }

    /// Shares waiting for a settlement.
    pub fn pending_redeem_request(e: &Env, controller: Address) -> i128 {
        let (waiting, _) = requests::position(e, Side::Redeem, &controller);
        waiting.map_or(0, |r| r.amount)
    }

    /// Settled shares whose assets can be claimed.
    pub fn claimable_redeem_request(e: &Env, controller: Address) -> i128 {
        requests::position(e, Side::Redeem, &controller).1.shares
    }

    /// The controller's waiting requests, deposit then redemption: amount,
    /// epoch, date.
    pub fn open_requests(e: &Env, controller: Address) -> (Option<Request>, Option<Request>) {
        (
            requests::position(e, Side::Deposit, &controller).0,
            requests::position(e, Side::Redeem, &controller).0,
        )
    }

    /// `(first, end)`: the open deposit requests have their number in
    /// `first..end`, oldest first. A settled request stays listed until it is
    /// claimed.
    pub fn deposit_request_bounds(e: &Env) -> (u64, u64) {
        index::bounds(e, Side::Deposit)
    }

    /// Same for the redemption requests. A request picked whole is no longer
    /// listed; one picked in part keeps its number.
    pub fn redeem_request_bounds(e: &Env) -> (u64, u64) {
        index::bounds(e, Side::Redeem)
    }

    /// The deposit request with this number, `None` for one that is gone.
    pub fn deposit_request_at(e: &Env, seq: u64) -> Option<RequestRef> {
        index::at(e, Side::Deposit, seq)
    }

    pub fn redeem_request_at(e: &Env, seq: u64) -> Option<RequestRef> {
        index::at(e, Side::Redeem, seq)
    }

    // ------------------------------------------------------------ valuation

    /// Proposes the total assets, and freezes the requests made so far.
    #[when_not_paused]
    pub fn propose_valuation(e: &Env, total_assets: i128) {
        storage::valuation_manager(e).require_auth();
        settlement::propose(e, total_assets, false);
    }

    /// Same, for the owner, outside the guardrails: a real loss beyond them
    /// must stay settleable. The cross-check still applies.
    #[when_not_paused]
    #[only_owner]
    pub fn owner_propose_valuation(e: &Env, total_assets: i128) {
        settlement::propose(e, total_assets, true);
    }

    /// Ends the freshness of the settled valuation: synchronous operations
    /// stop and a proposal can be made. `caller`: the settler or the owner.
    pub fn expire_total_assets(e: &Env, caller: Address) {
        caller.require_auth();
        if caller != storage::settler(e) && ownable::get_owner(e) != Some(caller.clone()) {
            panic_with_error!(e, VaultError::NotSettler);
        }
        storage::set_expiration(e, 0);
        events::ValuationExpired { caller }.publish(e);
    }

    /// Settles the proposed valuation: `total_assets` must equal it.
    /// `redeem_picks`: the standby redemptions to pay, whole or in part, as
    /// (controller, shares) in strictly ascending controller order.
    #[when_not_paused]
    pub fn settle(
        e: &Env,
        total_assets: i128,
        mode: SettleMode,
        redeem_picks: Vec<(Address, i128)>,
    ) {
        storage::settler(e).require_auth();
        settlement::settle(e, total_assets, mode, redeem_picks);
    }

    /// The final settlement of a closing vault.
    #[when_not_paused]
    pub fn close(e: &Env, total_assets: i128) {
        storage::settler(e).require_auth();
        settlement::close(e, total_assets);
        events::StateSet {
            state: State::Closed,
        }
        .publish(e);
    }

    /// What the holders' assets are worth on-chain now. Panics when a
    /// position cannot be priced.
    pub fn live_valuation(e: &Env) -> i128 {
        accounting::live_valuation(e)
    }

    pub fn proposed_valuation(e: &Env) -> Option<i128> {
        storage::proposed(e)
    }

    /// The open deposit and redeem epochs: what a request made now joins.
    pub fn epoch_ids(e: &Env) -> (u64, u64) {
        (storage::deposit_epoch(e), storage::redeem_epoch(e))
    }

    /// The settlement an epoch was frozen for (`None` while it is open).
    pub fn epoch_settle_id(e: &Env, epoch: u64) -> Option<u64> {
        storage::epoch_settle(e, epoch)
    }

    /// The next deposit and redeem settlement ids; the last ones done are two
    /// lower.
    pub fn settle_ids(e: &Env) -> (u64, u64) {
        (storage::deposit_settle_id(e), storage::redeem_settle_id(e))
    }

    pub fn settle_data(e: &Env, settle_id: u64) -> Option<SettleData> {
        storage::settle_data(e, settle_id)
    }

    /// Ledger time of the last settlement, 0 if none.
    pub fn last_settlement(e: &Env) -> u64 {
        storage::last_settlement(e)
    }

    pub fn is_total_assets_valid(e: &Env) -> bool {
        settlement::is_valid(e)
    }

    pub fn total_assets_expiration(e: &Env) -> u64 {
        storage::expiration(e)
    }

    pub fn state(e: &Env) -> State {
        storage::state(e)
    }

    /// USDC of the deposit requests not settled yet.
    pub fn pending_assets(e: &Env) -> i128 {
        storage::pending_assets(e)
    }

    /// Shares of the redemption requests not settled yet.
    pub fn pending_shares(e: &Env) -> i128 {
        storage::pending_shares(e)
    }

    /// USDC owed to settled redemptions.
    pub fn reserved_assets(e: &Env) -> i128 {
        storage::reserved_assets(e)
    }

    /// USDC the redemption requests need beyond the vault's liquid assets,
    /// given the engine's deployed value (for adapters, which the vault
    /// cannot call back while one of them is on the stack).
    pub fn queue_shortfall_given(e: &Env, deployed: i128) -> i128 {
        accounting::queue_shortfall_given(e, deployed)
    }

    // ------------------------------------------------------------ synchronous

    /// Deposits at once at the stored valuation.
    #[when_not_paused]
    pub fn sync_deposit(e: &Env, assets: i128, receiver: Address, from: Address) -> i128 {
        from.require_auth();
        sync::deposit(e, assets, &receiver, &from)
    }

    /// Redeems at once at the stored valuation, from the liquid USDC.
    #[when_not_paused]
    pub fn sync_redeem(
        e: &Env,
        shares: i128,
        receiver: Address,
        owner: Address,
        min_assets: i128,
    ) -> i128 {
        owner.require_auth();
        sync::redeem(e, shares, &receiver, &owner, min_assets)
    }

    pub fn is_sync_deposit_allowed(e: &Env) -> bool {
        sync::deposit_allowed(e)
    }

    pub fn is_sync_redeem_allowed(e: &Env) -> bool {
        sync::redeem_allowed(e)
    }

    /// 0 when a synchronous deposit is not allowed.
    pub fn preview_sync_deposit(e: &Env, assets: i128) -> i128 {
        sync::preview_deposit(e, assets)
    }

    /// 0 when a synchronous redemption is not allowed.
    pub fn preview_sync_redeem(e: &Env, shares: i128) -> i128 {
        sync::preview_redeem(e, shares)
    }

    // ------------------------------------------------------------ settings

    #[only_owner]
    pub fn set_valuation_manager(e: &Env, valuation_manager: Address) {
        storage::set_valuation_manager(e, &valuation_manager);
        events::ValuationManagerSet { valuation_manager }.publish(e);
    }

    pub fn valuation_manager(e: &Env) -> Address {
        storage::valuation_manager(e)
    }

    #[only_owner]
    pub fn set_settler(e: &Env, settler: Address) {
        storage::set_settler(e, &settler);
        events::SettlerSet { settler }.publish(e);
    }

    pub fn settler(e: &Env) -> Address {
        storage::settler(e)
    }

    #[only_owner]
    pub fn set_sync_mode(e: &Env, mode: SyncMode) {
        require_not_async_only(e);
        storage::set_sync_mode(e, mode);
        events::SyncModeSet { mode }.publish(e);
    }

    pub fn sync_mode(e: &Env) -> SyncMode {
        storage::sync_mode(e)
    }

    /// How long a settled valuation stays fresh, from the next settlement on.
    #[only_owner]
    pub fn set_total_assets_lifespan(e: &Env, secs: u64) {
        require_not_async_only(e);
        if secs > MAX_LIFESPAN {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        storage::set_lifespan(e, secs);
        events::LifespanSet { secs }.publish(e);
    }

    pub fn total_assets_lifespan(e: &Env) -> u64 {
        storage::lifespan(e)
    }

    /// Gives synchronous operations up for good.
    #[only_owner]
    pub fn set_async_only(e: &Env) {
        storage::set_async_only(e, true);
        storage::set_sync_mode(e, SyncMode::None);
        storage::set_lifespan(e, 0);
        storage::set_expiration(e, 0);
        events::AsyncOnlySet {}.publish(e);
    }

    pub fn is_async_only(e: &Env) -> bool {
        storage::async_only(e)
    }

    /// Bounds on the change of the price per share between settlements, basis
    /// points a year. A `lower_rate` of 0 or more allows no decrease.
    #[only_owner]
    pub fn set_guardrails(e: &Env, upper_rate: u32, lower_rate: i32) {
        if lower_rate as i64 > upper_rate as i64 {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        let guardrails = Guardrails {
            upper_rate,
            lower_rate,
        };
        storage::set_guardrails(e, &guardrails);
        events::GuardrailsSet { guardrails }.publish(e);
    }

    pub fn guardrails(e: &Env) -> Guardrails {
        storage::guardrails(e)
    }

    #[only_owner]
    pub fn set_guardrails_active(e: &Env, active: bool) {
        storage::set_guardrails_active(e, active);
        events::GuardrailsActiveSet { active }.publish(e);
    }

    pub fn guardrails_active(e: &Env) -> bool {
        storage::guardrails_active(e)
    }

    /// New rates within the caps; the exit rate can only decrease. The
    /// management fee starts over from now, so the new rate never reaches
    /// back: settle first to keep what the old one earned.
    #[only_owner]
    pub fn set_fee_rates(e: &Env, rates: FeeRates) {
        check_rates(e, &rates);
        if rates.exit > storage::fee_rates(e).exit {
            panic_with_error!(e, VaultError::ExitRateIncrease);
        }
        storage::set_fee_rates(e, &rates);
        storage::set_fees_since(e, e.ledger().timestamp());
        events::FeeRatesSet { rates }.publish(e);
    }

    pub fn fee_rates(e: &Env) -> FeeRates {
        storage::fee_rates(e)
    }

    #[only_owner]
    pub fn set_fee_receiver(e: &Env, fee_receiver: Address) {
        check_fee_receiver(e, &fee_receiver);
        storage::set_fee_receiver(e, &fee_receiver);
        events::FeeReceiverSet { fee_receiver }.publish(e);
    }

    pub fn fee_receiver(e: &Env) -> Address {
        storage::fee_receiver(e)
    }

    /// Highest price per share a settlement left, scaled by 10^12.
    pub fn high_water_mark(e: &Env) -> i128 {
        storage::high_water_mark(e)
    }

    /// Most settled assets and waiting deposits together. 0 closes deposits
    /// and leaves exits open.
    #[only_owner]
    pub fn set_max_cap(e: &Env, assets: i128) {
        if assets < 0 {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        storage::set_max_cap(e, assets);
        events::MaxCapSet { assets }.publish(e);
    }

    pub fn max_cap(e: &Env) -> i128 {
        storage::max_cap(e)
    }

    /// Smallest synchronous deposit, and smallest waiting deposit request.
    #[only_owner]
    pub fn set_min_deposit(e: &Env, assets: i128) {
        if assets < 0 {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        storage::set_min_deposit(e, assets);
        events::MinDepositSet { assets }.publish(e);
    }

    pub fn min_deposit(e: &Env) -> i128 {
        storage::min_deposit(e)
    }

    /// Smallest waiting redemption request, in shares. A smaller position
    /// leaves through the pool or a transfer.
    #[only_owner]
    pub fn set_min_redeem(e: &Env, shares: i128) {
        if shares < 0 {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        storage::set_min_redeem(e, shares);
        events::MinRedeemSet { shares }.publish(e);
    }

    pub fn min_redeem(e: &Env) -> i128 {
        storage::min_redeem(e)
    }

    /// How far a proposal may be from the live valuation. 10000: no check.
    #[only_owner]
    pub fn set_max_nav_gap_bps(e: &Env, bps: u32) {
        if bps as i128 > fees::BPS {
            panic_with_error!(e, VaultError::InvalidSetting);
        }
        storage::set_max_nav_gap_bps(e, &bps);
        events::MaxNavGapSet { bps }.publish(e);
    }

    pub fn max_nav_gap_bps(e: &Env) -> u32 {
        storage::max_nav_gap_bps(e)
    }

    /// On: new redemption requests wait in the standby pool and are paid by
    /// picks. Off: they are settled with their epoch, all or nothing. The
    /// requests already made keep their kind.
    #[only_owner]
    pub fn set_redeem_cherry_pick(e: &Env, enabled: bool) {
        storage::set_redeem_cherry_pick(e, enabled);
        events::RedeemCherryPickSet { enabled }.publish(e);
    }

    pub fn redeem_cherry_pick(e: &Env) -> bool {
        storage::redeem_cherry_pick(e)
    }

    /// Stops requests for good, on the way to the final settlement (`close`).
    #[only_owner]
    pub fn initiate_closing(e: &Env) {
        settlement::initiate_closing(e);
        events::StateSet {
            state: State::Closing,
        }
        .publish(e);
    }

    /// Sets the Allocation Engine, the only address allowed to call
    /// `release`. Its `total_value()` is part of the live valuation, so a
    /// wired one is replaced only while paused.
    #[only_owner]
    pub fn set_engine(e: &Env, engine: Address) {
        if storage::engine(e).is_some() && !pausable::paused(e) {
            panic_with_error!(e, VaultError::VaultNotPaused);
        }
        storage::set_engine(e, &engine);
        events::EngineSet { engine }.publish(e);
    }

    pub fn engine(e: &Env) -> Option<Address> {
        storage::engine(e)
    }

    /// Sets (or clears) the guardian: a hot key held by monitoring that can
    /// pause the vault, and nothing else. Only the owner unpauses.
    #[only_owner]
    pub fn set_guardian(e: &Env, guardian: Option<Address>) {
        storage::set_guardian(e, &guardian);
        events::GuardianSet { guardian }.publish(e);
    }

    pub fn guardian(e: &Env) -> Option<Address> {
        storage::guardian(e)
    }

    /// Pauses the vault, for the guardian. Idempotent: pausing a paused vault
    /// is not an error, so an alarm repeated by monitoring never fails.
    pub fn guardian_pause(e: &Env, guardian: Address) {
        guardian.require_auth();
        if storage::guardian(e) != Some(guardian.clone()) {
            panic_with_error!(e, VaultError::NotGuardian);
        }
        if !pausable::paused(e) {
            pausable::pause(e);
        }
        events::GuardianPaused { guardian }.publish(e);
    }
}

fn require_open(e: &Env) {
    if storage::state(e) != State::Open {
        panic_with_error!(e, VaultError::VaultNotOpen);
    }
}

fn require_not_async_only(e: &Env) {
    if storage::async_only(e) {
        panic_with_error!(e, VaultError::AsyncOnly);
    }
}

// ---------------------------------------------------------------- engine side

#[contractimpl]
impl VaultLiquidity for AgamaVaultContract {
    fn liquid_assets(e: Env) -> i128 {
        accounting::liquid_assets(&e)
    }

    fn free_liquidity_given(e: Env, deployed: i128) -> i128 {
        accounting::free_liquidity_given(&e, deployed)
    }

    /// Not once the vault is closing: capital then only comes home.
    fn release(e: Env, amount: i128, to: Address, deployed: i128) {
        pausable::when_not_paused(&e);
        let engine =
            storage::engine(&e).unwrap_or_else(|| panic_with_error!(&e, VaultError::EngineNotSet));
        engine.require_auth();
        require_open(&e);
        if amount <= 0 {
            panic_with_error!(&e, VaultError::InvalidAmount);
        }
        // Redemption requests are served before capital leaves.
        if amount > accounting::free_liquidity_given(&e, deployed) {
            if storage::pending_shares(&e) > 0 {
                panic_with_error!(&e, VaultError::RedemptionsPending);
            }
            panic_with_error!(&e, VaultError::InsufficientLiquidity);
        }
        token::Client::new(&e, &Vault::query_asset(&e)).transfer(
            &e.current_contract_address(),
            &to,
            &amount,
        );
        events::Released { to, amount }.publish(&e);
    }
}

// ---------------------------------------------------------------- SEP-56

/// The contract type: what the OpenZeppelin SEP-56 and SEP-41 traits call.
pub struct AgamaVault;

impl ContractOverrides for AgamaVault {
    fn decimals(e: &Env) -> u32 {
        Vault::decimals(e)
    }
}

impl TotalSupplyOverrides for AgamaVault {}

impl AgamaVault {
    /// A closed vault pays a holder from its balance once it has nothing left
    /// to claim.
    fn exits_directly(e: &Env, claim: &Claim) -> bool {
        claim.shares == 0 && storage::state(e) == State::Closed
    }
}

impl VaultOverrides for AgamaVault {
    fn total_assets(e: &Env) -> i128 {
        accounting::total_assets(e)
    }

    fn convert_to_shares(e: &Env, assets: i128) -> i128 {
        Price::stored(e).to_shares(e, assets, Rounding::Floor)
    }

    fn convert_to_assets(e: &Env, shares: i128) -> i128 {
        Price::stored(e).to_assets(e, shares, Rounding::Floor)
    }

    fn max_deposit(e: &Env, controller: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        requests::position(e, Side::Deposit, &controller).1.assets
    }

    fn max_mint(e: &Env, controller: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        requests::position(e, Side::Deposit, &controller).1.shares
    }

    fn max_redeem(e: &Env, controller: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        let claim = requests::position(e, Side::Redeem, &controller).1;
        if Self::exits_directly(e, &claim) {
            return Base::balance(e, &controller);
        }
        claim.shares
    }

    fn max_withdraw(e: &Env, controller: Address) -> i128 {
        if pausable::paused(e) {
            return 0;
        }
        let claim = requests::position(e, Side::Redeem, &controller).1;
        if Self::exits_directly(e, &claim) {
            return sync::closed_assets(e, Base::balance(e, &controller));
        }
        claim.assets
    }

    fn preview_deposit(e: &Env, _assets: i128) -> i128 {
        panic_with_error!(e, VaultError::PreviewDisabled)
    }

    fn preview_mint(e: &Env, _shares: i128) -> i128 {
        panic_with_error!(e, VaultError::PreviewDisabled)
    }

    fn preview_withdraw(e: &Env, _assets: i128) -> i128 {
        panic_with_error!(e, VaultError::PreviewDisabled)
    }

    fn preview_redeem(e: &Env, _shares: i128) -> i128 {
        panic_with_error!(e, VaultError::PreviewDisabled)
    }

    /// Claims the shares of `assets` settled for `controller`.
    fn deposit(
        e: &Env,
        assets: i128,
        receiver: Address,
        controller: Address,
        operator: Address,
    ) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        let take = Take::Assets(assets);
        requests::claim(e, Side::Deposit, take, &receiver, &controller, &operator).shares
    }

    /// Claims `shares` settled for `controller`.
    fn mint(
        e: &Env,
        shares: i128,
        receiver: Address,
        controller: Address,
        operator: Address,
    ) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        let take = Take::Shares(shares);
        requests::claim(e, Side::Deposit, take, &receiver, &controller, &operator).assets
    }

    /// Claims `assets` settled for `controller`.
    fn withdraw(
        e: &Env,
        assets: i128,
        receiver: Address,
        controller: Address,
        operator: Address,
    ) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        let claim = requests::position(e, Side::Redeem, &controller).1;
        if Self::exits_directly(e, &claim) {
            return sync::closed_withdraw(e, assets, &receiver, &controller, &operator);
        }
        let take = Take::Assets(assets);
        requests::claim(e, Side::Redeem, take, &receiver, &controller, &operator).shares
    }

    /// Claims the assets of `shares` settled for `controller`.
    fn redeem(
        e: &Env,
        shares: i128,
        receiver: Address,
        controller: Address,
        operator: Address,
    ) -> i128 {
        operator.require_auth();
        pausable::when_not_paused(e);
        let claim = requests::position(e, Side::Redeem, &controller).1;
        if Self::exits_directly(e, &claim) {
            return sync::closed_redeem(e, shares, &receiver, &controller, &operator);
        }
        let take = Take::Shares(shares);
        requests::claim(e, Side::Redeem, take, &receiver, &controller, &operator).assets
    }
}

#[contractimpl(contracttrait)]
impl FungibleVault for AgamaVaultContract {}

// ---------------------------------------------------------------- standards

#[contractimpl(contracttrait)]
impl FungibleToken for AgamaVaultContract {
    type ContractType = AgamaVault;
}

#[contractimpl(contracttrait)]
impl FungibleTotalSupply for AgamaVaultContract {}

/// SEP-41 `burn` / `burn_from`. OpenZeppelin's `FungibleBurnable` needs a
/// `BurnableOverrides` contract type, which 0.8.0 keeps private, so the two
/// entry points call `TotalSupply`'s burns directly: the same auth, allowance,
/// balance, supply and `burn` event as the library extension. A burn is a gift
/// to the other holders; the shares in custody cannot be burned (the vault
/// never grants an allowance).
#[contractimpl]
impl AgamaVaultContract {
    /// Destroys `amount` of `from`'s agUSD. Authorized by `from`.
    pub fn burn(e: Env, from: Address, amount: i128) {
        TotalSupply::burn(&e, &from, amount);
    }

    /// Destroys `amount` of `from`'s agUSD, consuming `spender`'s allowance.
    /// Authorized by `spender`.
    pub fn burn_from(e: Env, spender: Address, from: Address, amount: i128) {
        TotalSupply::burn_from(&e, &spender, &from, amount);
    }
}

#[contractimpl(contracttrait)]
impl Ownable for AgamaVaultContract {
    /// Disabled: every contract needs its owner (pause, configuration,
    /// write-offs); renouncing would freeze it.
    fn renounce_ownership(e: &Env) {
        panic_with_error!(e, VaultError::RenounceDisabled);
    }
}

#[contractimpl(contracttrait)]
impl Pausable for AgamaVaultContract {
    fn paused(e: &Env) -> bool {
        pausable::paused(e)
    }

    #[only_owner]
    fn pause(e: &Env, _caller: Address) {
        pausable::pause(e);
    }

    #[only_owner]
    fn unpause(e: &Env, _caller: Address) {
        pausable::unpause(e);
    }
}
