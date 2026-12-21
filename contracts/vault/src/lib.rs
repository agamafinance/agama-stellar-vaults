#![no_std]
//! # agUSD: the Agama SEP-56 vault
//!
//! Users deposit USDC and receive agUSD, the vault share. agUSD is the only
//! token in the system: it is yield-bearing through its share price, there is
//! no separate 1:1 dollar token and no staking step.
//!
//! The SEP-56 surface (`deposit`, `mint`, `withdraw`, `redeem`, the `max_*`,
//! `preview_*` and `convert_*` views) and the SEP-41 token surface come from
//! the OpenZeppelin Stellar Contracts library (`stellar-tokens::vault`,
//! `stellar-tokens::fungible`). Ownership and pausing come from
//! `stellar-access::ownable` and `stellar-contract-utils::pausable`.
//!
//! Agama only adds what a private credit vault needs on top of the standard,
//! in [`accounting`] and [`queue`]:
//!
//! 1. `total_assets` counts capital deployed through the Allocation Engine,
//!    not only the USDC sitting on the vault.
//! 2. Exits are queue-only: holders queue their shares with `request_redeem`
//!    (ERC-7540 style), and the synchronous `withdraw` / `redeem` refuse
//!    (`max_*` report 0). Queued shares are paid the lower of their value when
//!    requested and when processed; the USDC is then claimable. A holder who
//!    wants out at once sells agUSD on the market (the Soroswap pool), which
//!    never draws on the vault.
//!
//! The SEP-41 surface is complete, `burn` and `burn_from` included: a holder
//! may destroy their own agUSD (or, with an allowance, someone else's). It is a
//! gift to the remaining holders, like sending USDC to the vault, and the
//! queue's escrow cannot be burned (the vault never grants an allowance).
//!
//! ## Invariants
//!
//! - `total_assets = liquid_assets + engine.total_value()`
//! - `liquid_assets = USDC balance - reserved_assets`
//! - `reserved_assets` = USDC owed to processed redemptions, never deployed
//! - no capital is released to the engine beyond what the queue is owed

mod accounting;
#[cfg(feature = "certora")]
#[path = "../../../certora/specs/vault.rs"]
pub mod certora_spec;
#[cfg(test)]
mod proptests;
mod queue;
#[cfg(test)]
mod spec_props;
mod storage;
#[cfg(test)]
mod test;

use agama_interfaces::VaultLiquidity;
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, token, Address, Env, MuxedAddress, String,
};
use stellar_access::ownable::{self, Ownable};
use stellar_contract_utils::pausable::{self, Pausable};
use stellar_macros::{only_owner, when_not_paused};
use stellar_tokens::{
    fungible::{
        total_supply::{FungibleTotalSupply, TotalSupply},
        Base, FungibleToken,
    },
    vault::{FungibleVault, Vault},
};

pub use accounting::AgamaVault;
pub use queue::RedeemRequest;
pub use storage::{Limits, DEFAULT_LIMITS, OPEN_LIMITS};

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum VaultError {
    InvalidAmount = 3000,
    EngineNotSet = 3001,
    InsufficientLiquidity = 3002,
    RedemptionsPending = 3003,
    RequestNotFound = 3004,
    NothingToClaim = 3005,
    NoAssets = 3006,
    /// Ownership cannot be renounced: pause, engine and recovery need an owner.
    RenounceDisabled = 3007,
    /// A queued request must be worth at least `MIN_REQUEST_ASSETS`.
    RequestTooSmall = 3008,
    /// Replacing a wired engine changes `total_assets` at once: pause first.
    VaultNotPaused = 3009,
    /// A request can be cancelled only `cancel_delay` ledgers after it was made.
    RequestLocked = 3010,
    /// Above `MAX_CANCEL_DELAY_LEDGERS`.
    InvalidCancelDelay = 3011,
    /// Deposits are closed by the owner; exits stay open.
    DepositsClosed = 3012,
    /// The caller is not the guardian.
    NotGuardian = 3013,
    /// A limit outside its bounds (`set_limits`).
    InvalidLimits = 3014,
    /// Exits go through the queue (`request_redeem`); `withdraw` and `redeem`
    /// always refuse.
    QueueOnly = 3015,
    /// `set_open_after` outside `MIN_OPEN_AFTER..=MAX_OPEN_AFTER`.
    InvalidOpenAfter = 3016,
}

/// Bound on `set_limits`: prices at most 15 days old (the adapters' own
/// ceiling).
pub const MAX_LIMIT_AGE: u64 = 15 * 86_400;

/// Bounds on `open_after`: at least an hour (a keeper hold lasts a round or
/// a few), at most the vault's widest price age.
pub const MIN_OPEN_AFTER: u64 = 3_600;
pub const MAX_OPEN_AFTER: u64 = MAX_LIMIT_AGE;

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettlerSet {
    pub settler: Option<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAfterSet {
    pub secs: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LimitsSet {
    pub limits: Limits,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineSet {
    pub engine: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepositsClosedSet {
    pub closed: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianSet {
    pub guardian: Option<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianPaused {
    pub guardian: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CancelDelaySet {
    pub ledgers: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Released {
    #[topic]
    pub to: Address,
    pub amount: i128,
}

#[contract]
pub struct AgamaVaultContract;

#[contractimpl]
impl AgamaVaultContract {
    /// `asset` is the vault asset (USDC). agUSD has the same decimals as the
    /// asset (decimals offset 0); the OpenZeppelin virtual share/asset offset
    /// still applies, and deployment seeds the vault with a first deposit.
    pub fn __constructor(e: &Env, owner: Address, asset: Address, name: String, symbol: String) {
        Vault::set_asset(e, asset);
        Vault::set_decimals_offset(e, 0);
        Base::set_metadata(e, Vault::decimals(e), name, symbol);
        ownable::set_owner(e, &owner);
    }

    // ------------------------------------------------------------ admin

    /// Sets the Allocation Engine. It is the only address allowed to call
    /// `release`, and its `total_value()` is part of `total_assets`, so
    /// replacing one moves the share price at once: allowed only while paused
    /// (the first wiring excepted).
    /// Ledgers a queued request waits before its owner can cancel it, at most
    /// one day.
    #[only_owner]
    pub fn set_cancel_delay(e: &Env, ledgers: u32) {
        if ledgers > queue::MAX_CANCEL_DELAY_LEDGERS {
            soroban_sdk::panic_with_error!(e, VaultError::InvalidCancelDelay);
        }
        storage::set_cancel_delay(e, ledgers);
        CancelDelaySet { ledgers }.publish(e);
    }

    /// Closes (or reopens) deposits without touching exits: for a wind-down
    /// or a migration, where pausing would also lock holders in.
    #[only_owner]
    pub fn set_deposits_closed(e: &Env, closed: bool) {
        storage::set_deposits_closed(e, closed);
        DepositsClosedSet { closed }.publish(e);
    }

    /// Sets (or clears) the guardian: a hot key held by monitoring that can
    /// pause the vault when something looks wrong, and nothing else. Only the
    /// owner unpauses, so a leaked guardian key can stop the vault (claims
    /// still pay out) but never move or misprice anything.
    #[only_owner]
    pub fn set_guardian(e: &Env, guardian: Option<Address>) {
        storage::set_guardian(e, &guardian);
        GuardianSet { guardian }.publish(e);
    }

    pub fn guardian(e: &Env) -> Option<Address> {
        storage::guardian(e)
    }

    /// Pauses the vault, for the guardian. Idempotent: pausing a paused vault
    /// is not an error, so an alarm repeated by monitoring never fails.
    pub fn guardian_pause(e: &Env, guardian: Address) {
        guardian.require_auth();
        if storage::guardian(e) != Some(guardian.clone()) {
            soroban_sdk::panic_with_error!(e, VaultError::NotGuardian);
        }
        if !pausable::paused(e) {
            pausable::pause(e);
        }
        GuardianPaused { guardian }.publish(e);
    }

    /// Sets (or clears) the settler: the key that pays the queue
    /// (`process_redeems`), the keeper's, which pays only in a round whose
    /// NAV and Safe checks passed (docs/NAV_PROTECTION.md §6). Without one,
    /// the owner settles.
    #[only_owner]
    pub fn set_settler(e: &Env, settler: Option<Address>) {
        storage::set_settler(e, &settler);
        SettlerSet { settler }.publish(e);
    }

    pub fn settler(e: &Env) -> Option<Address> {
        storage::settler(e)
    }

    /// How old a request must be before anyone may pay it
    /// (`process_overdue`), so a settler that is gone, or that holds exits
    /// back, never keeps them in the queue for longer.
    #[only_owner]
    pub fn set_open_after(e: &Env, secs: u64) {
        if !(MIN_OPEN_AFTER..=MAX_OPEN_AFTER).contains(&secs) {
            soroban_sdk::panic_with_error!(e, VaultError::InvalidOpenAfter);
        }
        storage::set_open_after(e, secs);
        OpenAfterSet { secs }.publish(e);
    }

    pub fn open_after(e: &Env) -> u64 {
        storage::open_after(e)
    }

    /// Queue surplus still being released to the holders.
    pub fn held_surplus(e: &Env) -> i128 {
        accounting::held_surplus(e)
    }

    pub fn deposits_closed(e: &Env) -> bool {
        storage::deposits_closed(e)
    }

    pub fn cancel_delay(e: &Env) -> u32 {
        storage::cancel_delay(e)
    }

    /// NAV protection (docs/NAV_PROTECTION.md): how old a price deposits and
    /// queue processing accept.
    #[only_owner]
    pub fn set_limits(e: &Env, limits: Limits) {
        if limits.trade_max_age == 0
            || limits.queue_max_age == 0
            || limits.trade_max_age > MAX_LIMIT_AGE
            || limits.queue_max_age > MAX_LIMIT_AGE
        {
            soroban_sdk::panic_with_error!(e, VaultError::InvalidLimits);
        }
        storage::set_limits(e, &limits);
        LimitsSet { limits }.publish(e);
    }

    pub fn limits(e: &Env) -> Limits {
        storage::limits(e)
    }

    #[only_owner]
    pub fn set_engine(e: &Env, engine: Address) {
        if storage::engine(e).is_some() && !pausable::paused(e) {
            soroban_sdk::panic_with_error!(e, VaultError::VaultNotPaused);
        }
        storage::set_engine(e, &engine);
        EngineSet { engine }.publish(e);
    }

    pub fn engine(e: &Env) -> Option<Address> {
        storage::engine(e)
    }

    // ------------------------------------------------------------ queue

    /// Queues `shares` of `owner` for redemption. The shares move into the
    /// vault's custody and keep accruing until processed. Returns the id.
    #[when_not_paused]
    pub fn request_redeem(e: &Env, shares: i128, owner: Address) -> u64 {
        owner.require_auth();
        queue::request(e, &owner, shares)
    }

    /// Cancels a request that has not been processed; the shares go back.
    pub fn cancel_redeem(e: &Env, id: u64) {
        queue::cancel(e, id)
    }

    /// Advances up to `max` entries from the head of the queue, in order,
    /// while liquidity allows; cancelled entries count as steps. Authorized
    /// by the settler (the owner when none is set): the keeper pays the queue
    /// only on a verified NAV, and nobody else can pay it in a round it
    /// holds. Returns how many entries were consumed (processed or skipped).
    #[when_not_paused]
    pub fn process_redeems(e: &Env, max: u32) -> u32 {
        match storage::settler(e) {
            Some(s) => s.require_auth(),
            None => {
                ownable::enforce_owner_auth(e);
            }
        }
        queue::process(e, max, None)
    }

    /// Same, for anyone, but only for requests at least `open_after` old:
    /// the liveness fallback when the settler does not pay. Stops at the
    /// first younger request, so the order stays strict.
    #[when_not_paused]
    pub fn process_overdue(e: &Env, max: u32) -> u32 {
        let before = e
            .ledger()
            .timestamp()
            .saturating_sub(storage::open_after(e));
        queue::process(e, max, Some(before))
    }

    /// Pays `owner` everything processed for them. Works while paused: these
    /// assets already belong to the holder.
    pub fn claim(e: &Env, owner: Address) -> i128 {
        owner.require_auth();
        queue::claim(e, &owner)
    }

    pub fn redeem_request(e: &Env, id: u64) -> Option<RedeemRequest> {
        queue::get(e, id)
    }

    /// `(head, tail)`: ids in `head..tail` may still be pending.
    pub fn queue_bounds(e: &Env) -> (u64, u64) {
        queue::bounds(e)
    }

    pub fn pending_shares(e: &Env) -> i128 {
        storage::pending_shares(e)
    }

    /// USDC the queue is owed beyond the vault's liquid assets, given the
    /// engine's deployed value (for adapters, which the vault cannot call
    /// back while one of them is on the stack).
    pub fn queue_shortfall_given(e: &Env, deployed: i128) -> i128 {
        accounting::queue_shortfall_given(e, deployed)
    }

    pub fn reserved_assets(e: &Env) -> i128 {
        storage::reserved_assets(e)
    }

    pub fn claimable(e: &Env, owner: Address) -> i128 {
        storage::claimable(e, &owner)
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

    fn release(e: Env, amount: i128, to: Address, deployed: i128) {
        pausable::when_not_paused(&e);
        let engine = storage::engine(&e)
            .unwrap_or_else(|| soroban_sdk::panic_with_error!(&e, VaultError::EngineNotSet));
        engine.require_auth();
        if amount <= 0 {
            soroban_sdk::panic_with_error!(&e, VaultError::InvalidAmount);
        }
        // Queued requests are served before capital leaves.
        if amount > accounting::free_liquidity_given(&e, deployed) {
            if storage::pending_shares(&e) > 0 {
                soroban_sdk::panic_with_error!(&e, VaultError::RedemptionsPending);
            }
            soroban_sdk::panic_with_error!(&e, VaultError::InsufficientLiquidity);
        }
        token::Client::new(&e, &Vault::query_asset(&e)).transfer(
            &e.current_contract_address(),
            &to,
            &amount,
        );
        Released { to, amount }.publish(&e);
    }
}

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
/// balance, supply and `burn` event as the library extension.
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
impl FungibleVault for AgamaVaultContract {}

#[contractimpl(contracttrait)]
impl Ownable for AgamaVaultContract {
    /// Disabled: every contract needs its owner (pause, configuration,
    /// write-offs); renouncing would freeze it.
    fn renounce_ownership(e: &Env) {
        soroban_sdk::panic_with_error!(e, VaultError::RenounceDisabled);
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
