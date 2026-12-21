//! Stateful sequence fuzzer: vault + engine + oracle + private-credit adapter, real
//! contracts, SAC USDC, a mock CCTP MessageTransmitter. Random interleavings
//! of user / curator / operator / owner / reporter actions, time and
//! donations; system invariants checked after every step.
//!
//! Cheap by default (a few dozen fixed-seed sequences, so CI stays fast).
//! Scale it with environment variables:
//!
//! - `PROPTEST_CASES`: sequences (default 24)
//! - `FUZZ_STEPS`: most actions per sequence (default 60)
//! - `FUZZ_SEED`: a seed (any integer); `FUZZ_RANDOM=1` for a fresh one
//! - `FUZZ_STATS=1`: print how often each call succeeded or failed
//!
//! ```text
//! PROPTEST_CASES=500 FUZZ_STEPS=200 FUZZ_RANDOM=1 \
//!     cargo test --release -p agama-integration-tests fuzz_sequences -- --nocapture
//! ```
//!
//! Invariants (see `check`):
//!
//! - I1-I4: vault books (USDC >= reserved, claimables, queue custody, supply)
//! - I5-I7: adapter books (`available` keeps a positive deferral as cash),
//!   engine = adapter, `total_assets = gross - min(held surplus, gross/2)`
//!   with the surplus release modelled (weighted-end merges), adapter value
//!   `min(cash + units x unlocked - deferred, cash + units x raw)`, deferral
//!   changes per fill
//! - I8: loss budget, exact model of the two-window accounting (carried loss
//!   judged on its own window's base), plus a sliding 7-day bound on what
//!   fills lose
//! - I10: no share-price step beyond rounding, up or down, on any single
//!   action, except value that comes from outside (a donation, a fill above
//!   the raw price) or goes outside (a fill below it, a price fall), time
//!   releases, and owner repricing (write-off, hold/release of unbooked
//!   USDC, forced fall); see `Exempt`. Findings F-A to F-E are fixed and
//!   checked strictly (regressions at the end)
//! - I9: pro-rata ledger: no user gains more than their holdings' share
//! - I11: unlocked price <= raw, released no faster than the schedule;
//!   `set_unlock_secs` never speeds up a running release; every drop of the
//!   target is dated (`last_fall`)
//! - I12: `max_*` never revert, are zero when paused / closed / unvaluable
//! - I13: `process_redeems` matches an exact model (FIFO, capped at the
//!   quote, surplus held)
//! - per call: refusals and successes match the contracts' documented rules
//!   (cancel delay per request, deposits closed, dispatch while paused,
//!   `max_age` cap, owner-only and paused-only calls, fill bounds)
extern crate std;

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient, Unlock};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient, RedeemRequest};
use proptest::prelude::*;
use proptest::test_runner::{
    Config as PtConfig, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner,
};
use soroban_sdk::{
    contract, contractimpl, symbol_short,
    testutils::{Address as _, EnvTestConfig, Ledger},
    token::{StellarAssetClient, TokenClient},
    Address, Bytes, Env, String as SStr,
};
use std::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    vec,
    vec::Vec,
};

const USDC: i128 = 10_000_000;
const ONE: i128 = 10_000_000; // oracle 7 dp
const DAY: u64 = 86_400;
const BPS: i128 = 10_000;
const MAX_AGE: u64 = 14 * DAY;
const DEV_BPS: i128 = 500;
const LOSS_WINDOW: u64 = 7 * DAY;
const MAX_PAID_PER_CALL: u32 = 40;
const MIN_REQUEST_ASSETS: i128 = 10_000_000;
const SURPLUS_RELEASE: u64 = 7 * DAY;

// ---------------------------------------------------------------- mock CCTP

#[contract]
pub struct FuzzTransmitter;

#[contractimpl]
impl FuzzTransmitter {
    pub fn __constructor(e: Env, usdc: Address) {
        e.storage().instance().set(&0u32, &usdc);
    }
    /// message = 16-byte BE amount (7 dp) ++ 8-byte nonce. Pays (from a
    /// pre-funded float) to `caller`, which must authorize, once per message.
    pub fn receive_message(e: Env, caller: Address, message: Bytes, attestation: Bytes) -> bool {
        caller.require_auth();
        assert!(
            attestation == Bytes::from_slice(&e, b"ok"),
            "bad attestation"
        );
        assert!(message.len() == 24, "bad format");
        assert!(!e.storage().persistent().has(&message), "nonce used");
        e.storage().persistent().set(&message, &true);
        let mut amount: i128 = 0;
        for i in 0..16 {
            amount = (amount << 8) | message.get(i).unwrap() as i128;
        }
        let usdc: Address = e.storage().instance().get(&0u32).unwrap();
        TokenClient::new(&e, &usdc).transfer(&e.current_contract_address(), &caller, &amount);
        true
    }
}

// ---------------------------------------------------------------- stats

static SEQS: AtomicU64 = AtomicU64::new(0);
static STEPS: AtomicU64 = AtomicU64::new(0);
static STATS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static OBS: Mutex<BTreeMap<String, i128>> = Mutex::new(BTreeMap::new());

fn stat(k: String) {
    *STATS.lock().unwrap().entry(k).or_insert(0) += 1;
}
fn obs_max(k: &str, v: i128) {
    let mut m = OBS.lock().unwrap();
    let e = m.entry(k.to_string()).or_insert(i128::MIN);
    if v > *e {
        *e = v;
    }
}

type R<T, A> = Result<Result<T, A>, Result<soroban_sdk::Error, soroban_sdk::InvokeError>>;

fn rec<T, A>(name: &str, r: R<T, A>) -> Option<T> {
    match r {
        Ok(Ok(v)) => {
            stat(format!("{name}: ok"));
            Some(v)
        }
        Ok(Err(_)) => {
            stat(format!("{name}: conversion-err"));
            None
        }
        Err(Ok(e)) => {
            stat(format!("{name}: {e:?}"));
            None
        }
        Err(Err(e)) => {
            stat(format!("{name}: invoke {e:?}"));
            None
        }
    }
}
fn ok<T, A>(r: R<T, A>) -> Option<T> {
    match r {
        Ok(Ok(v)) => Some(v),
        _ => None,
    }
}

// ---------------------------------------------------------------- actions

#[derive(Clone, Copy, Debug)]
pub struct Amt {
    mode: u8,
    x: u32,
}

impl Amt {
    /// Resolves against the state: a fraction of `max`, `max`, `max+1`,
    /// an absolute amount, dust.
    fn of(self, max: i128) -> i128 {
        let max = max.max(0);
        match self.mode % 8 {
            0..=2 => max * (self.x as i128) / (u32::MAX as i128),
            3 => max,
            4 => max + 1,
            5 => (self.x % 5_000) as i128 * USDC / 10,
            6 => (self.x % 100) as i128,
            _ => max / 2,
        }
    }
}

fn amt() -> impl Strategy<Value = Amt> {
    (any::<u8>(), any::<u32>()).prop_map(|(mode, x)| Amt { mode, x })
}

#[derive(Clone, Debug)]
pub enum A {
    Deposit(u8, Amt),
    Mint(u8, Amt),
    Withdraw(u8, Amt),
    Redeem(u8, Amt),
    Request(u8, Amt),
    Cancel(u8, bool),
    Process(u8),
    Claim(u8),
    Allocate(Amt),
    Deallocate(Amt),
    Dispatch(Amt),
    Confirm(Amt, i16),
    Settle(Amt, i16),
    CancelTransit(Amt),
    Receive(Amt, i16),
    Book(Amt, i16),
    HoldReceived(Amt),
    ReleaseUnbooked(Amt),
    WriteOff(Amt),
    Pause,
    Unpause,
    SetDepositsClosed(bool),
    SetCancelDelay(u8),
    SetUnlockSecs(u8),
    ForcePrice(i16),
    SetLossBudget(u8),
    SetLimits(u8, u8),
    SetReserveFloor(u8),
    SetPrice(i16, u8),
    Advance(u8, u16),
    DonateVault(Amt),
    DonateAdapter(Amt),
    Burn(u8, Amt),
    Unauth(u8, u8),
}

fn off() -> impl Strategy<Value = i16> {
    prop_oneof![
        4 => Just(0i16),
        2 => -100i16..=100,
        1 => prop_oneof![Just(-101i16), Just(101), Just(-100), Just(100), Just(-1), Just(1)],
        1 => -300i16..=300,
    ]
}

fn action() -> impl Strategy<Value = A> {
    let u = any::<u8>();
    prop_oneof![
        6 => (u, amt()).prop_map(|(u, a)| A::Deposit(u, a)),
        2 => (u, amt()).prop_map(|(u, a)| A::Mint(u, a)),
        3 => (u, amt()).prop_map(|(u, a)| A::Withdraw(u, a)),
        3 => (u, amt()).prop_map(|(u, a)| A::Redeem(u, a)),
        4 => (u, amt()).prop_map(|(u, a)| A::Request(u, a)),
        2 => (any::<u8>(), any::<bool>()).prop_map(|(p, b)| A::Cancel(p, b)),
        3 => (0u8..12).prop_map(A::Process),
        2 => u.prop_map(A::Claim),
        4 => amt().prop_map(A::Allocate),
        3 => amt().prop_map(A::Deallocate),
        5 => amt().prop_map(A::Dispatch),
        6 => (amt(), off()).prop_map(|(a, o)| A::Confirm(a, o)),
        4 => (amt(), off()).prop_map(|(a, o)| A::Settle(a, o)),
        1 => amt().prop_map(A::CancelTransit),
        4 => (amt(), off()).prop_map(|(a, o)| A::Receive(a, o)),
        2 => (amt(), off()).prop_map(|(a, o)| A::Book(a, o)),
        1 => amt().prop_map(A::HoldReceived),
        1 => amt().prop_map(A::ReleaseUnbooked),
        1 => amt().prop_map(A::WriteOff),
        1 => Just(A::Pause),
        3 => Just(A::Unpause),
        1 => prop_oneof![1 => Just(true), 3 => Just(false)].prop_map(A::SetDepositsClosed),
        1 => any::<u8>().prop_map(A::SetCancelDelay),
        1 => any::<u8>().prop_map(A::SetUnlockSecs),
        2 => (-3000i16..3000).prop_map(A::ForcePrice),
        1 => any::<u8>().prop_map(A::SetLossBudget),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(a, s)| A::SetLimits(a, s)),
        1 => any::<u8>().prop_map(A::SetReserveFloor),
        5 => (prop_oneof![6 => -500i16..=500, 1 => -3000i16..=3000, 1 => prop_oneof![Just(500i16), Just(-500), Just(501), Just(-501)]], any::<u8>())
            .prop_map(|(b, t)| A::SetPrice(b, t)),
        6 => (any::<u8>(), any::<u16>()).prop_map(|(s, l)| A::Advance(s, l)),
        1 => amt().prop_map(A::DonateVault),
        1 => amt().prop_map(A::DonateAdapter),
        1 => (u, amt()).prop_map(|(u, a)| A::Burn(u, a)),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(k, u)| A::Unauth(k, u)),
    ]
}

#[derive(Clone, Debug)]
pub struct Setup {
    honest: bool,
    users: Vec<u32>, // initial USDC, whole units
    unlock_secs: u8, // selector
    floor_bps: u8,   // selector
    seed_deposit: bool,
    pre_yield: u32,
    price0: u16,
    /// selector: how much of a larger deployment seed is already invested
    seed_invest: u8,
}

fn setup_strategy() -> impl Strategy<Value = Setup> {
    (
        any::<bool>(),
        proptest::collection::vec(10u32..2_000_000, 3..=6),
        any::<u8>(),
        any::<u8>(),
        any::<bool>(),
        0u32..100_000_000,
        0u16..2_000,
        any::<u8>(),
    )
        .prop_map(
            |(
                honest,
                users,
                unlock_secs,
                floor_bps,
                seed_deposit,
                pre_yield,
                price0,
                seed_invest,
            )| Setup {
                seed_invest,
                pre_yield,
                price0,
                honest,
                users,
                unlock_secs,
                floor_bps,
                seed_deposit,
            },
        )
}

// ---------------------------------------------------------------- world

/// (start, used, carried, base, carried window's base)
type Windows = (u64, i128, i128, i128, i128);

/// The adapter's loss windows, modelled.
#[derive(Clone, Copy, Default)]
struct LossModel {
    stored: Option<Windows>,
}

impl LossModel {
    fn windows(&self, now: u64) -> Windows {
        match self.stored {
            Some(w) if now < w.0.saturating_add(LOSS_WINDOW) => w,
            // the carried loss keeps its own window's base, one window only
            Some((start, loss, _, base, _)) if now < start.saturating_add(2 * LOSS_WINDOW) => {
                (now, 0, loss, 0, base)
            }
            _ => (now, 0, 0, 0, 0),
        }
    }
}

struct W<'a> {
    e: Env,
    owner: Address,
    operator: Address,
    reporter: Address,
    donor: Address,
    users: Vec<Address>,
    init_usdc: Vec<i128>,
    usdc: TokenClient<'a>,
    sac: StellarAssetClient<'a>,
    vault: AgamaVaultContractClient<'a>,
    engine: AllocationEngineClient<'a>,
    oracle: AgamaOracleClient<'a>,
    partner: PrivateCreditAdapterClient<'a>,
    nonce: u64,
    // model
    honest: bool,
    tainted: bool,
    entitled: Vec<i128>, // stroops
    tol: Vec<i128>,
    base: Option<Base>,
    up_acc: i128,
    down_acc: i128,
    jump_skip: Option<&'static str>,
    loss: LossModel,
    /// queue surplus (amount, start, end), modelled
    surplus: Option<(i128, u64, u64)>,
    /// (time, loss, budget it was charged against)
    losses: Vec<(u64, i128, i128)>,
    log: Vec<String>,
}

#[derive(Clone)]
struct Base {
    ta: i128,
    supply: i128,
    holdings: Vec<i128>,
}

#[derive(Clone, Debug)]
struct Snap {
    t: u64,
    seq: u32,
    ta: Option<i128>,
    supply: i128,
    liquid: i128,
    reserved: i128,
    /// `held_surplus` (0 when the vault cannot be valued)
    held: i128,
    vault_usdc: i128,
    pending: i128,
    vault_self: i128,
    seed_bal: i128,
    engine_tv: Option<i128>,
    partner_tv: Option<i128>,
    units: i128,
    in_transit: i128,
    unbooked: i128,
    available: i128,
    deferred: i128,
    adapter_usdc: i128,
    raw: Option<i128>,
    raw_ts: Option<u64>,
    unlocked: Option<i128>,
    unlock: Option<Unlock>,
    unlock_end: u64,
    last_fall: u64,
    halted: bool,
    paused: bool,
    closed: bool,
    cancel_delay: u32,
    max_age: u64,
    slippage: u32,
    bal: Vec<i128>,
    claimable: Vec<i128>,
    uusdc: Vec<i128>,
    head: u64,
    tail: u64,
    requests: Vec<(u64, RedeemRequest)>,
    loss_window: (u64, i128),
    loss_carried: i128,
    loss_base: i128,
    loss_prev_base: i128,
    loss_bps: u32,
}

impl Snap {
    /// The valuation price from the unlock state, readable while halted.
    fn ul(&self) -> Option<i128> {
        self.unlock.as_ref().map(|u| u.at(self.t))
    }
    /// The raw price is readable and young enough for the adapter.
    fn fresh(&self) -> bool {
        matches!(self.raw_ts, Some(ts) if self.t.saturating_sub(ts) <= self.max_age)
    }
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

/// What an entry paid above the exit value of the shares it got: a deposit
/// during an unconfirmed fall pays the price before it (the entry floor,
/// docs/NAV_PROTECTION.md), and the difference raises the share price of the
/// holders already in.
fn entry_premium(paid: i128, shares: i128, ta: i128, supply: i128) -> i128 {
    (paid - shares * (ta + 1) / (supply + 1)).max(0)
}

fn val(units: i128, price: i128) -> i128 {
    units * price / 1_000_000
}

fn impaired(supply: i128, total: i128) -> bool {
    supply > 0 && total.saturating_mul(100) < supply
}

impl<'a> W<'a> {
    fn new(s: &Setup) -> Self {
        let e = Env::new_with_config(EnvTestConfig {
            capture_snapshot_at_drop: false,
        });
        e.cost_estimate().budget().reset_unlimited();
        e.mock_all_auths();
        e.ledger().set_timestamp(100 * DAY);
        e.ledger().set_sequence_number(1_000);
        let owner = Address::generate(&e);
        let curator = Address::generate(&e);
        let operator = Address::generate(&e);
        let reporter = Address::generate(&e);
        let donor = Address::generate(&e);
        let usdc_id = e
            .register_stellar_asset_contract_v2(owner.clone())
            .address();
        let vault_id = e.register(
            AgamaVaultContract,
            (
                owner.clone(),
                usdc_id.clone(),
                SStr::from_str(&e, "Agama USD"),
                SStr::from_str(&e, "agUSD"),
            ),
        );
        let engine_id = e.register(
            AllocationEngine,
            (owner.clone(), curator, vault_id.clone(), usdc_id.clone()),
        );
        let oracle_id = e.register(
            AgamaOracle,
            (
                owner.clone(),
                Asset::Stellar(usdc_id.clone()),
                7u32,
                DAY as u32,
            ),
        );
        let oracle = AgamaOracleClient::new(&e, &oracle_id);
        oracle.set_reporter(&reporter, &true);
        let unlock = [0u64, 3_600, DAY, 7 * DAY][(s.unlock_secs % 4) as usize];
        oracle.add_feed(&fshare(), &(DEV_BPS as u32), &unlock);
        open_guard(&e, &oracle, &fshare());
        oracle.force_price(
            &fshare(),
            &(ONE * (9_000 + s.price0 as i128) / 10_000),
            &(100 * DAY),
        );
        let partner_id = e.register(
            PrivateCreditAdapter,
            (
                owner.clone(),
                PcConfig {
                    engine: engine_id.clone(),
                    asset: usdc_id.clone(),
                    operator: operator.clone(),
                    oracle: oracle_id.clone(),
                    feed: fshare(),
                    unit_decimals: 6,
                    max_age: MAX_AGE,
                    max_slippage_bps: 100,
                },
            ),
        );
        let vault = AgamaVaultContractClient::new(&e, &vault_id);
        vault.set_limits(&agama_vault::OPEN_LIMITS);
        vault.set_engine(&engine_id);
        let engine = AllocationEngineClient::new(&e, &engine_id);
        engine.register_adapter(
            &partner_id,
            &symbol_short!("PARTNER"),
            &symbol_short!("LU"),
            &10_000,
        );
        engine.set_reserve_floor(&[0u32, 0, 1_000, 2_500][(s.floor_bps % 4) as usize]);
        let partner = PrivateCreditAdapterClient::new(&e, &partner_id);
        let transmitter = e.register(FuzzTransmitter, (usdc_id.clone(),));
        partner.set_transmitter(&Some(transmitter.clone()));
        let sac = StellarAssetClient::new(&e, &usdc_id);
        let usdc_c = TokenClient::new(&e, &usdc_id);
        sac.mint(&transmitter, &(i64::MAX as i128));
        let mut users = Vec::new();
        let mut init = Vec::new();
        for &amt in &s.users {
            let u = Address::generate(&e);
            sac.mint(&u, &(amt as i128 * USDC));
            users.push(u);
            init.push(amt as i128 * USDC);
        }
        if s.seed_deposit || s.honest {
            // deployment seed (not a tracked user), then pre-existing yield so
            // the share price is not exactly 1 and rounding is exercised
            sac.mint(&donor, &(10 * USDC + s.pre_yield as i128 * 7));
            vault.deposit(&(10 * USDC), &donor, &donor, &donor);
            usdc_c.transfer(&donor, &vault.address, &(s.pre_yield as i128 * 7));
        }
        let seed_units = [0i128, 0, 10_000, 500_000][(s.seed_invest % 4) as usize] * USDC;
        if seed_units > 0 && !s.honest {
            // a deployment seed already invested: units from the first step
            sac.mint(&donor, &seed_units);
            vault.deposit(&seed_units, &donor, &donor, &donor);
            engine.set_reserve_floor(&0);
            engine.allocate(&partner_id, &seed_units);
            partner.dispatch(&seed_units);
            let p = oracle.lastprice(&fshare()).unwrap().price;
            let units = seed_units * 1_000_000 / p;
            partner.confirm_subscription(&val(units, p), &units, &crate::oid(&partner.env));
            let back = seed_units - val(units, p);
            if back > 0 {
                sac.mint(&operator, &back);
                partner.cancel_transit(&back);
            }
            engine.set_reserve_floor(&[0u32, 0, 1_000, 2_500][(s.floor_bps % 4) as usize]);
        }
        let n = users.len();
        W {
            usdc: TokenClient::new(&e, &usdc_id),
            sac,
            vault,
            engine,
            oracle,
            partner,
            nonce: 0,
            owner,
            operator,
            reporter,
            donor,
            users,
            init_usdc: init,
            honest: s.honest,
            tainted: false,
            entitled: vec![0; n],
            tol: vec![4; n],
            base: None,
            up_acc: 0,
            down_acc: 0,
            jump_skip: None,
            loss: LossModel::default(),
            surplus: None,
            losses: Vec::new(),
            log: Vec::new(),
            e,
        }
    }

    fn now(&self) -> u64 {
        self.e.ledger().timestamp()
    }

    /// The queue surplus left at `now`, before the vault's cap.
    fn raw_held(&self, now: u64) -> i128 {
        match self.surplus {
            Some((amount, start, end)) if now < end && end > start => {
                amount * (end - now) as i128 / (end - start) as i128
            }
            _ => 0,
        }
    }

    /// `hold_surplus`: the merged release ends at the amount-weighted
    /// average of the remainder's end and a full week for the new part.
    fn hold_surplus(&mut self, now: u64, amount: i128) {
        let rem = self.raw_held(now);
        let rem_left = self.surplus.map_or(0, |s| s.2.saturating_sub(now)) as i128;
        let total = rem + amount;
        let left = if total > 0 {
            (rem * rem_left + amount * SURPLUS_RELEASE as i128) / total
        } else {
            0
        };
        self.surplus = Some((total, now, now + left.max(1) as u64));
    }

    fn snap(&self) -> Snap {
        let v = &self.vault;
        let (head, tail) = v.queue_bounds();
        let mut requests = Vec::new();
        for id in head..tail {
            if let Some(r) = v.redeem_request(&id) {
                requests.push((id, r));
            }
        }
        let adapter = self.partner.address.clone();
        let cfg = self.partner.config();
        let last = self.oracle.lastprice(&fshare());
        Snap {
            t: self.now(),
            seq: self.e.ledger().sequence(),
            ta: ok(v.try_total_assets()),
            supply: v.total_supply(),
            liquid: v.liquid_assets(),
            reserved: v.reserved_assets(),
            held: ok(v.try_held_surplus()).unwrap_or(0),
            vault_usdc: self.usdc.balance(&v.address),
            pending: v.pending_shares(),
            vault_self: v.balance(&v.address),
            seed_bal: v.balance(&self.donor),
            engine_tv: ok(self.engine.try_total_value()),
            partner_tv: ok(self.partner.try_total_value()),
            units: self.partner.units(),
            in_transit: self.partner.in_transit(),
            unbooked: self.partner.unbooked(),
            available: self.partner.available(),
            deferred: self.partner.deferred(),
            adapter_usdc: self.usdc.balance(&adapter),
            raw: last.clone().map(|p| p.price),
            raw_ts: last.map(|p| p.timestamp),
            unlocked: self.oracle.unlocked_price(&fshare()).map(|p| p.price),
            unlock: self.oracle.unlock_state(&fshare()),
            unlock_end: self.oracle.unlock_end(&fshare()),
            last_fall: self.oracle.last_fall(&fshare()),
            halted: self.oracle.is_halted(&fshare()),
            paused: v.paused(),
            closed: v.deposits_closed(),
            cancel_delay: v.cancel_delay(),
            max_age: cfg.max_age,
            slippage: cfg.max_slippage_bps,
            bal: self.users.iter().map(|u| v.balance(u)).collect(),
            claimable: self.users.iter().map(|u| v.claimable(u)).collect(),
            uusdc: self.users.iter().map(|u| self.usdc.balance(u)).collect(),
            head,
            tail,
            requests,
            loss_window: self.partner.loss_window(),
            loss_carried: self.partner.loss_carried(),
            loss_base: self.partner.loss_base(),
            loss_prev_base: self.partner.loss_prev_base(),
            loss_bps: self.partner.loss_budget_bps(),
        }
    }

    fn user(&self, i: u8) -> (usize, Address) {
        let k = i as usize % self.users.len();
        (k, self.users[k].clone())
    }

    fn last_price(&self) -> i128 {
        // the raw last record, readable even while halted
        self.oracle
            .unlock_state(&fshare())
            .map(|u| u.target)
            .unwrap_or(ONE)
    }

    fn fund_operator(&self, amount: i128) {
        let have = self.usdc.balance(&self.operator);
        if have < amount {
            self.sac.mint(&self.operator, &(amount - have));
        }
    }

    fn taint(&mut self, why: &str) {
        if !self.tainted {
            self.log.push(format!("  (honest ledger off: {why})"));
        }
        self.tainted = true;
    }
}

// ---------------------------------------------------------------- fill model

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fill {
    Subscription,
    Redemption,
}

/// What the adapter's `try_fill` should decide for a fill, from the state
/// before the call: `Ok((loss, fair))` or the refusal.
#[derive(Debug, PartialEq)]
enum FillErr {
    NoPrice,
    Slippage,
    Budget,
}

struct FillOk {
    loss: i128,
    gain: i128,
    /// new loss-window state, when a loss is charged
    charged: Option<(Windows, i128)>,
    /// change of `deferred`
    defer: i128,
}

fn model_fill(w: &W, pre: &Snap, usdc: i128, units: i128, fill: Fill) -> Result<FillOk, FillErr> {
    if !pre.fresh() {
        return Err(FillErr::NoPrice);
    }
    let raw = pre.raw.unwrap();
    let fair = val(units, raw);
    if (usdc - fair).abs() * BPS > fair * pre.slippage as i128 {
        return Err(FillErr::Slippage);
    }
    let loss = match fill {
        Fill::Subscription => usdc - fair,
        Fill::Redemption => fair - usdc,
    };
    let mut charged = None;
    // every deviation from fair is charged, gains included (fourteenth pass)
    let deviation = (usdc - fair).abs();
    if deviation > 0 {
        let (start, used, prev, stored_base, prev_base) = w.loss.windows(pre.t);
        // the adapter's value at the time of the charge: unchanged by the
        // call so far (`receive_redemption` takes the minted USDC back out)
        let now_value = pre.partner_tv.ok_or(FillErr::NoPrice)?;
        let base = if used == 0 {
            now_value
        } else {
            now_value.max(stored_base)
        };
        // the carried loss is judged on the larger of this window's base and
        // its own window's
        let limit = if prev > 0 { base.max(prev_base) } else { base };
        let budget = limit * pre.loss_bps as i128 / BPS;
        if prev + used + deviation > budget {
            return Err(FillErr::Budget);
        }
        charged = Some(((start, used + deviation, prev, base, prev_base), budget));
    }
    let unlocked = pre.unlocked.unwrap();
    let gap = val(units, raw) - val(units, unlocked);
    let signed = if gap > 0 && pre.unlock_end > pre.t {
        match fill {
            Fill::Redemption => gap,
            Fill::Subscription => -gap,
        }
    } else {
        0
    };
    // a negative merged deferral stays within the room the held units have
    // left to unlock, and ends with the feed's release
    let after = match fill {
        Fill::Subscription => pre.units + units,
        Fill::Redemption => pre.units - units,
    };
    let mut merged = pre.deferred + signed;
    if merged < 0 {
        let room = (val(after, raw) - val(after, unlocked)).max(0);
        merged = merged.max(-room);
        if pre.unlock_end <= pre.t {
            merged = 0;
        }
    }
    let defer = merged - pre.deferred;
    Ok(FillOk {
        loss: loss.max(0),
        gain: (-loss).max(0),
        charged,
        defer,
    })
}

// ---------------------------------------------------------------- one step

/// Owner actions that are meant to move the share price at once: the step
/// they cause is not a violation. Each one requires the vault paused or is
/// a correction the owner makes deliberately, so nobody can time it.
#[derive(Clone, Copy, Debug)]
enum Exempt {
    /// `write_off_transit` (vault paused): a loss recognised at once.
    WriteOff,
    /// `hold_received` (vault paused): idle USDC set aside, value down.
    HoldReceived,
    /// `release_unbooked` (vault paused): unbooked USDC back to idle,
    /// value up by the amount.
    ReleaseUnbooked,
    /// `force_price` below the released price: a write-down applies at once
    /// (a forced rise is released like a push and stays strict).
    ForcedFall,
}

/// Facts about the step that the checks need.
#[derive(Default)]
struct Fx {
    /// Value allowed to appear / disappear in this step beyond rounding,
    /// in stroops (see `check`, I10).
    up: i128,
    down: i128,
    exempt: Option<Exempt>,
    fill: Option<FillOk>,
    processed: Option<(u32, Option<u32>)>,
    user_op: Option<usize>,
    /// the held-surplus cap (half of gross) bound before the step
    pre_capped: bool,
    /// a price the oracle recorded in this step
    wrote: Option<i128>,
}

fn fail(w: &W, inv: &str, msg: String) -> TestCaseError {
    let mut s = format!("INVARIANT [{inv}] {msg}\n");
    for l in &w.log {
        s.push_str(l);
        s.push('\n');
    }
    TestCaseError::fail(s)
}

/// Checks a fill call against the model and records what it moved.
#[allow(clippy::too_many_arguments)]
fn fill_outcome(
    w: &mut W,
    fx: &mut Fx,
    pre: &Snap,
    name: &str,
    ran: bool,
    preconditions: bool,
    model: Result<FillOk, FillErr>,
    what: &str,
) -> Result<(), TestCaseError> {
    match (&model, ran) {
        (Ok(_), false) if preconditions => {
            return Err(fail(
                w,
                "fill-liveness",
                format!("{name} refused but the model accepts it ({what})"),
            ))
        }
        (Err(e), true) => {
            return Err(fail(
                w,
                "fill-bound",
                format!("{name} accepted but the model refuses it: {e:?} ({what})"),
            ))
        }
        _ => {}
    }
    if ran {
        let m = model.unwrap();
        fx.up += m.gain + 4;
        fx.down += m.loss + 4;
        if m.gain != 0 || m.loss != 0 || pre.unlocked != pre.raw {
            w.taint("fill off fair or during an unlock");
        }
        if m.gain > 0 {
            obs_max("fill gain above raw fair, booked at once (stroops)", m.gain);
        }
        fx.fill = Some(m);
    }
    Ok(())
}

fn step(w: &mut W, a: &A) -> Result<(), TestCaseError> {
    let pre = w.snap();
    let mut fx = Fx {
        pre_capped: pre.ta.is_some() && w.raw_held(pre.t) > pre.held,
        ..Fx::default()
    };
    let honest_mode = w.honest;
    let price = w.last_price();
    // honest sequences: no price moves, donations, off-fair fills or write-offs
    let a = if honest_mode {
        match a.clone() {
            A::SetPrice(..)
            | A::ForcePrice(..)
            | A::DonateVault(..)
            | A::DonateAdapter(..)
            | A::Burn(..)
            | A::WriteOff(..)
            | A::HoldReceived(..)
            | A::ReleaseUnbooked(..) => {
                w.log.push(format!("{a:?} -> skipped (honest)"));
                return check(w, &pre, &pre, &fx);
            }
            A::Confirm(x, _) => A::Confirm(x, 0),
            A::Settle(x, _) => A::Settle(x, 0),
            A::Receive(x, _) => A::Receive(x, 0),
            A::Book(x, _) => A::Book(x, 0),
            other => other,
        }
    } else {
        a.clone()
    };
    let res: String = match &a {
        A::Deposit(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let amount = x.of(pre.uusdc[k]);
            let maxd = ok(w.vault.try_max_deposit(&u)).unwrap_or(-1);
            let prev = ok(w.vault.try_preview_deposit(&amount));
            let r = rec("deposit", w.vault.try_deposit(&amount, &u, &u, &u));
            if r.is_none()
                && maxd > 0
                && amount > 0
                && amount <= pre.uusdc[k]
                && prev.unwrap_or(0) > 0
            {
                return Err(fail(w, "SEP56-max", format!("deposit {amount} <= balance, max_deposit {maxd}, preview {prev:?} but deposit failed")));
            }
            if r.is_some() && pre.closed {
                return Err(fail(
                    w,
                    "deposits-closed",
                    format!("deposit {amount} accepted with deposits closed"),
                ));
            }
            if let (Some(sh), Some(ta)) = (r, pre.ta) {
                fx.up += entry_premium(amount, sh, ta, pre.supply);
            }
            format!("deposit({k}, {amount}) -> {r:?}")
        }
        A::Mint(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let maxs = ok(w.vault.try_preview_deposit(&pre.uusdc[k])).unwrap_or(0);
            let shares = x.of(maxs);
            let r = rec("mint", w.vault.try_mint(&shares, &u, &u, &u));
            if r.is_some() && pre.closed {
                return Err(fail(
                    w,
                    "deposits-closed",
                    format!("mint {shares} accepted with deposits closed"),
                ));
            }
            if let (Some(paid), Some(ta)) = (r, pre.ta) {
                fx.up += entry_premium(paid, shares, ta, pre.supply);
            }
            format!("mint({k}, {shares}) -> {r:?}")
        }
        // exits are queue-only: the synchronous ones must always refuse
        A::Withdraw(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let bal = w.vault.balance(&u);
            let amount = x.of(bal).max(1);
            let r = rec("withdraw", w.vault.try_withdraw(&amount, &u, &u, &u));
            if r.is_some() {
                return Err(fail(
                    w,
                    "queue-only",
                    format!("withdraw {amount} succeeded"),
                ));
            }
            format!("withdraw({k}, {amount}) -> refused")
        }
        A::Redeem(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let shares = x.of(w.vault.balance(&u)).max(1);
            let r = rec("redeem", w.vault.try_redeem(&shares, &u, &u, &u));
            if r.is_some() {
                return Err(fail(w, "queue-only", format!("redeem {shares} succeeded")));
            }
            format!("redeem({k}, {shares}) -> refused")
        }
        A::Request(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let shares = x.of(pre.bal[k]);
            let r = rec("request_redeem", w.vault.try_request_redeem(&shares, &u));
            if let Some(id) = r {
                let req = w.vault.redeem_request(&id).unwrap();
                let expect = pre.seq.saturating_add(pre.cancel_delay);
                if req.unlock_ledger != expect || id != pre.tail {
                    return Err(fail(
                        w,
                        "request",
                        format!(
                            "request id {id} (tail {}) unlock_ledger {} != seq {} + delay {}",
                            pre.tail, req.unlock_ledger, pre.seq, pre.cancel_delay
                        ),
                    ));
                }
                if req.assets < MIN_REQUEST_ASSETS {
                    return Err(fail(
                        w,
                        "request",
                        format!("request quoted {} below the minimum", req.assets),
                    ));
                }
            }
            format!("request_redeem({k}, {shares}) -> {r:?}")
        }
        A::Cancel(p, bogus) => {
            if pre.requests.is_empty() || *bogus && p % 4 == 0 {
                let id = pre.requests.last().map(|r| r.0 + 1).unwrap_or(0) + *p as u64;
                let r = rec("cancel_redeem(bogus)", w.vault.try_cancel_redeem(&id));
                if r.is_some() {
                    return Err(fail(
                        w,
                        "cancel",
                        format!("cancel of unknown id {id} succeeded"),
                    ));
                }
                format!("cancel_redeem(bogus {id}) -> {r:?}")
            } else {
                let (id, req) = pre.requests[*p as usize % pre.requests.len()].clone();
                // the delay is fixed per request: a later change of the
                // owner's setting neither unlocks nor locks it
                let unlocked = pre.seq >= req.unlock_ledger;
                let r = rec("cancel_redeem", w.vault.try_cancel_redeem(&id));
                if r.is_some() != unlocked {
                    return Err(fail(
                        w,
                        "cancel-delay",
                        format!(
                        "cancel id {id} at seq {} (unlock_ledger {}, delay now {}) -> {r:?}, expected ok={unlocked}",
                        pre.seq, req.unlock_ledger, pre.cancel_delay),
                    ));
                }
                if let Some(k) = w.users.iter().position(|x| *x == req.owner) {
                    fx.user_op = Some(k);
                }
                format!(
                    "cancel_redeem({id}) seq {} unlock_ledger {} -> {r:?}",
                    pre.seq, req.unlock_ledger
                )
            }
        }
        A::Process(m) => {
            let r = rec("process_redeems", w.vault.try_process_redeems(&(*m as u32)));
            fx.processed = Some((*m as u32, r));
            format!("process_redeems({m}) -> {r:?}")
        }
        A::Claim(u) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let r = rec("claim", w.vault.try_claim(&u));
            if pre.claimable[k] > 0 && r != Some(pre.claimable[k]) {
                return Err(fail(
                    w,
                    "claim",
                    format!("claimable {} but claim -> {r:?}", pre.claimable[k]),
                ));
            }
            format!("claim({k}) -> {r:?}")
        }
        A::Allocate(x) => {
            let amount = x.of(pre.liquid);
            let r = rec(
                "allocate",
                w.engine.try_allocate(&w.partner.address, &amount),
            );
            fx.up += 2;
            fx.down += 2;
            format!("allocate({amount}) -> {r:?}")
        }
        A::Deallocate(x) => {
            let amount = x.of(pre.available);
            let r = rec(
                "deallocate",
                w.engine.try_deallocate(&w.partner.address, &amount),
            );
            format!("deallocate({amount}) -> {r:?}")
        }
        A::Dispatch(x) => {
            let amount = x.of(pre.adapter_usdc - pre.unbooked);
            let r = rec("dispatch", w.partner.try_dispatch(&amount));
            if r.is_some() && pre.paused {
                return Err(fail(
                    w,
                    "dispatch-paused",
                    "dispatch succeeded with the vault paused".into(),
                ));
            }
            format!("dispatch({amount}) [paused {}] -> {r:?}", pre.paused)
        }
        A::CancelTransit(x) => {
            let amount = x.of(pre.in_transit);
            w.fund_operator(amount);
            let r = rec("cancel_transit", w.partner.try_cancel_transit(&amount));
            format!("cancel_transit({amount}) -> {r:?}")
        }
        A::Confirm(x, o) => {
            let mut usdc = x.of(pre.in_transit);
            if honest_mode {
                usdc = usdc / 10 * 10;
            }
            let fair_units = usdc * 1_000_000 / price.max(1);
            let usdc = val(fair_units, price);
            let units = fair_units * (BPS + *o as i128) / BPS;
            let model = model_fill(w, &pre, usdc, units, Fill::Subscription);
            let r = rec(
                "confirm_subscription",
                w.partner
                    .try_confirm_subscription(&usdc, &units, &crate::oid(&w.partner.env)),
            );
            let pc = usdc > 0 && units > 0 && usdc <= pre.in_transit;
            fill_outcome(
                w,
                &mut fx,
                &pre,
                "confirm_subscription",
                r.is_some(),
                pc,
                model,
                &format!("usdc {usdc} units {units}"),
            )?;
            format!("confirm_subscription(usdc {usdc}, units {units}) @ {price} -> {r:?}")
        }
        A::Settle(x, o) => {
            let mut units = x.of(pre.units);
            if honest_mode {
                units = units / 10 * 10;
            }
            let usdc = val(units, price) * (BPS + *o as i128) / BPS;
            w.fund_operator(usdc);
            let model = model_fill(w, &pre, usdc, units, Fill::Redemption);
            let r = rec(
                "settle_redemption",
                w.partner.try_settle_redemption(&units, &usdc),
            );
            let pc = usdc > 0 && units > 0 && units <= pre.units;
            fill_outcome(
                w,
                &mut fx,
                &pre,
                "settle_redemption",
                r.is_some(),
                pc,
                model,
                &format!("units {units} usdc {usdc}"),
            )?;
            format!("settle_redemption(units {units}, usdc {usdc}) @ {price} -> {r:?}")
        }
        A::Receive(x, o) => {
            let mut units = x.of(pre.units);
            if honest_mode {
                units = units / 10 * 10;
            }
            let usdc = val(units, price) * (BPS + *o as i128) / BPS;
            w.nonce += 1;
            let mut m = [0u8; 24];
            m[0..16].copy_from_slice(&usdc.to_be_bytes());
            m[16..24].copy_from_slice(&w.nonce.to_be_bytes());
            let msg = Bytes::from_slice(&w.e, &m);
            let att = Bytes::from_slice(&w.e, b"ok");
            let model = model_fill(w, &pre, usdc, units, Fill::Redemption);
            let r = rec(
                "receive_redemption",
                w.partner.try_receive_redemption(&units, &msg, &att),
            );
            let ran = r.is_some();
            if ran {
                let post_units = w.partner.units();
                let booked = post_units != pre.units;
                if booked != model.is_ok() {
                    return Err(fail(w, "receive-model", format!(
                        "receive_redemption(units {units}, usdc {usdc}) booked={booked}, model {:?}",
                        model.as_ref().err())));
                }
                if booked {
                    fill_outcome(
                        w,
                        &mut fx,
                        &pre,
                        "receive_redemption",
                        true,
                        true,
                        model,
                        &format!("units {units} usdc {usdc}"),
                    )?;
                } else {
                    // held unbooked: value-neutral, units unchanged
                    let ub = w.partner.unbooked();
                    if ub != pre.unbooked + usdc || post_units != pre.units {
                        return Err(fail(
                            w,
                            "receive-held",
                            format!(
                                "held receipt of {usdc}: unbooked {} -> {ub}, units {} -> {post_units}",
                                pre.unbooked, pre.units
                            ),
                        ));
                    }
                    let tv = ok(w.partner.try_total_value());
                    if pre.partner_tv.is_some() && tv.is_some() && tv != pre.partner_tv {
                        return Err(fail(
                            w,
                            "receive-held",
                            format!(
                                "held receipt moved the adapter value {:?} -> {tv:?}",
                                pre.partner_tv
                            ),
                        ));
                    }
                    stat(format!("receive held: {:?}", model.err()));
                }
            } else if units > 0 && units <= pre.units && usdc > 0 {
                return Err(fail(
                    w,
                    "receive-liveness",
                    format!("receive_redemption(units {units}, usdc {usdc}) reverted"),
                ));
            }
            format!("receive_redemption(units {units}, usdc {usdc}) @ {price} -> {r:?}")
        }
        A::Book(x, o) => {
            let usdc = x.of(pre.unbooked);
            let units = (usdc * 1_000_000 / price.max(1)) * (BPS + *o as i128) / BPS;
            let model = model_fill(w, &pre, usdc, units, Fill::Redemption);
            let r = rec("book_received", w.partner.try_book_received(&units, &usdc));
            let pc = usdc > 0 && units > 0 && units <= pre.units && usdc <= pre.unbooked;
            fill_outcome(
                w,
                &mut fx,
                &pre,
                "book_received",
                r.is_some(),
                pc,
                model,
                &format!("units {units} usdc {usdc}"),
            )?;
            format!("book_received(units {units}, usdc {usdc}) @ {price} -> {r:?}")
        }
        A::HoldReceived(x) => {
            let amount = x.of(pre.adapter_usdc - pre.unbooked);
            let r = rec("hold_received", w.partner.try_hold_received(&amount));
            if r.is_some() {
                w.taint("hold_received");
                fx.exempt = Some(Exempt::HoldReceived);
                if !pre.paused {
                    return Err(fail(
                        w,
                        "hold-paused",
                        "hold_received succeeded with vault unpaused".into(),
                    ));
                }
            }
            format!("hold_received({amount}) [paused {}] -> {r:?}", pre.paused)
        }
        A::ReleaseUnbooked(x) => {
            let amount = x.of(pre.unbooked);
            let r = rec("release_unbooked", w.partner.try_release_unbooked(&amount));
            if r.is_some() {
                w.taint("release_unbooked");
                fx.exempt = Some(Exempt::ReleaseUnbooked);
                if !pre.paused {
                    return Err(fail(
                        w,
                        "release-paused",
                        "release_unbooked succeeded with vault unpaused".into(),
                    ));
                }
            } else if pre.paused && amount > 0 && amount <= pre.unbooked {
                return Err(fail(
                    w,
                    "release-liveness",
                    format!("release_unbooked({amount}) of {} refused", pre.unbooked),
                ));
            }
            format!(
                "release_unbooked({amount}) [paused {}] -> {r:?}",
                pre.paused
            )
        }
        A::WriteOff(x) => {
            let amount = x.of(pre.in_transit);
            let r = rec(
                "write_off_transit",
                w.partner.try_write_off_transit(&amount),
            );
            if r.is_some() {
                w.taint("write-off");
                fx.exempt = Some(Exempt::WriteOff);
                if !pre.paused {
                    return Err(fail(
                        w,
                        "writeoff-paused",
                        "write_off succeeded with vault unpaused".into(),
                    ));
                }
            }
            format!(
                "write_off_transit({amount}) [paused {}] -> {r:?}",
                pre.paused
            )
        }
        A::Pause => {
            let r = rec("pause", w.vault.try_pause(&w.owner));
            format!("pause -> {r:?}")
        }
        A::Unpause => {
            let r = rec("unpause", w.vault.try_unpause(&w.owner));
            format!("unpause -> {r:?}")
        }
        A::SetDepositsClosed(b) => {
            let r = rec("set_deposits_closed", w.vault.try_set_deposits_closed(b));
            format!("set_deposits_closed({b}) -> {r:?}")
        }
        A::SetCancelDelay(s) => {
            let l = [0u32, 1, 10, 720, 17_280, 17_281][(*s % 6) as usize];
            let r = rec("set_cancel_delay", w.vault.try_set_cancel_delay(&l));
            if r.is_some() != (l <= 17_280) {
                return Err(fail(
                    w,
                    "cancel-delay-cap",
                    format!("set_cancel_delay({l}) -> {r:?}"),
                ));
            }
            format!("set_cancel_delay({l}) -> {r:?}")
        }
        A::SetUnlockSecs(s) => {
            let v = [0u64, 60, 3_600, DAY, 7 * DAY, 30 * DAY, 30 * DAY + 1][(*s % 7) as usize];
            let r = rec(
                "set_unlock_secs",
                w.oracle.try_set_unlock_secs(&fshare(), &v),
            );
            if let (Some(_), Some(u)) = (r, &pre.unlock) {
                // the running release goes on from what is released, never
                // faster than it had left
                let t = w.now();
                let remaining = (u.start + u.secs).saturating_sub(t);
                let expect = Unlock {
                    base: u.at(t),
                    target: u.target,
                    start: t,
                    secs: v.max(remaining),
                };
                let got = w.oracle.unlock_state(&fshare());
                if got.as_ref() != Some(&expect) {
                    return Err(fail(
                        w,
                        "I11 unlock_secs",
                        format!("set_unlock_secs({v}) left {got:?}, expected {expect:?}"),
                    ));
                }
            }
            format!("set_unlock_secs({v}) -> {r:?}")
        }
        A::ForcePrice(b) => {
            let p = (price * (BPS + *b as i128) / BPS).max(1);
            let r = rec(
                "force_price",
                w.oracle.try_force_price(&fshare(), &p, &w.now()),
            );
            if r.is_some() {
                fx.wrote = Some(p);
                w.taint("force_price");
                if pre.ul().is_some_and(|cur| p < cur) {
                    fx.exempt = Some(Exempt::ForcedFall);
                }
            }
            format!("force_price({p}) -> {r:?}")
        }
        A::SetLossBudget(b) => {
            let v = [0u32, 1, 10, 50, 100, 101][(*b % 6) as usize];
            let r = rec("set_loss_budget", w.partner.try_set_loss_budget(&v));
            format!("set_loss_budget({v}) -> {r:?}")
        }
        A::SetLimits(a, s) => {
            let age = [
                0u64,
                3_600,
                DAY,
                7 * DAY,
                14 * DAY,
                15 * DAY,
                15 * DAY + 1,
                30 * DAY,
            ][(*a % 8) as usize];
            let slip = [0u32, 50, 100, 100, 300, 500, 501][(*s % 7) as usize];
            let r = rec("set_limits", w.partner.try_set_limits(&age, &slip));
            let valid = age > 0 && age <= 15 * DAY && slip <= 500;
            if r.is_some() != valid {
                return Err(fail(
                    w,
                    "limits",
                    format!("set_limits(max_age {age}, slippage {slip}) -> {r:?}"),
                ));
            }
            format!("set_limits({age}, {slip}) -> {r:?}")
        }
        A::SetReserveFloor(b) => {
            let v = [0u32, 500, 1_000, 5_000, 10_000, 10_001][(*b % 6) as usize];
            let r = rec("set_reserve_floor", w.engine.try_set_reserve_floor(&v));
            format!("set_reserve_floor({v}) -> {r:?}")
        }
        A::SetPrice(b, tb) => {
            let p = (price * (BPS + *b as i128) / BPS).max(1);
            // usually now, often a few minutes on; sometimes back-dated
            // (stale on arrival) or equal to the last
            if (1..=3).contains(&(tb % 8)) {
                let (t, q) = (w.now() + 300, w.e.ledger().sequence() + 60);
                w.e.ledger().set_timestamp(t);
                w.e.ledger().set_sequence_number(q);
            }
            let ts = match tb % 8 {
                0 => w.now().saturating_sub(DAY * (*tb as u64 % 20)),
                _ => w.now(),
            };
            let r = rec(
                "set_price",
                w.oracle.try_set_price(&w.reporter, &fshare(), &p, &ts),
            );
            if r.is_some() && !w.oracle.is_halted(&fshare()) {
                fx.wrote = Some(p);
            }
            if r.is_some() && w.oracle.lastprice(&fshare()).map(|x| x.price) != pre.raw {
                w.taint("price move");
            }
            format!(
                "set_price({p}, ts {ts}) [{b} bps] -> {r:?} halted={}",
                w.oracle.is_halted(&fshare())
            )
        }
        A::Advance(s, l) => {
            let secs = [
                5u64,
                60,
                600,
                3_600,
                6 * 3_600,
                DAY,
                3 * DAY,
                7 * DAY,
                15 * DAY,
            ][(*s % 9) as usize];
            let extra = if l % 4 == 0 { *l as u32 % 20_000 } else { 0 };
            let t = w.now() + secs;
            let seq = w.e.ledger().sequence() + (secs / 5).max(1) as u32 + extra;
            w.e.ledger().set_timestamp(t);
            w.e.ledger().set_sequence_number(seq);
            format!("advance({secs}s, seq -> {seq})")
        }
        A::DonateVault(x) => {
            let amount = x.of(1_000 * USDC).max(1);
            w.sac.mint(&w.donor, &amount);
            w.usdc.transfer(&w.donor, &w.vault.address, &amount);
            fx.up += amount;
            w.taint("donation");
            format!("donate_vault({amount})")
        }
        // SEP-41 burn: a gift of the burned shares' value to the other holders
        A::Burn(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let shares = x.of(pre.bal[k]);
            let r = rec("burn", w.vault.try_burn(&u, &shares));
            if r.is_some() {
                if shares > pre.bal[k] || shares < 0 {
                    return Err(fail(
                        w,
                        "burn",
                        format!("burned {shares} > balance {}", pre.bal[k]),
                    ));
                }
                // valued at the price the jump check compares against: the
                // last snapshot with a readable total (the current one may be
                // stale)
                let (ta, supply) = match (&w.base, pre.ta) {
                    (Some(b), _) => (b.ta, b.supply),
                    (None, Some(ta)) => (ta, pre.supply),
                    (None, None) => (0, 0),
                };
                fx.up += shares * (ta + 1) / (supply + 1) + 1;
                w.taint("burn");
            }
            format!("burn({k}, {shares}) -> {r:?}")
        }
        A::DonateAdapter(x) => {
            let amount = x.of(1_000 * USDC).max(1);
            w.sac.mint(&w.donor, &amount);
            w.usdc.transfer(&w.donor, &w.partner.address, &amount);
            fx.up += amount;
            w.taint("donation");
            format!("donate_adapter({amount})")
        }
        A::Unauth(kind, u) => {
            let (k, u) = w.user(*u);
            w.e.set_auths(&[]);
            let id = pre.requests.first().map(|r| r.0).unwrap_or(0);
            let msg = Bytes::from_slice(&w.e, &[0u8; 24]);
            let att = Bytes::from_slice(&w.e, b"ok");
            let (name, r): (&str, bool) = match kind % 20 {
                0 => (
                    "allocate",
                    w.engine.try_allocate(&w.partner.address, &USDC).is_ok(),
                ),
                1 => (
                    "deallocate",
                    w.engine.try_deallocate(&w.partner.address, &1).is_ok(),
                ),
                2 => ("dispatch", w.partner.try_dispatch(&1).is_ok()),
                3 => ("pause", w.vault.try_pause(&w.owner).is_ok()),
                4 => (
                    "force_price",
                    w.oracle.try_force_price(&fshare(), &ONE, &w.now()).is_ok(),
                ),
                5 => (
                    "set_price",
                    w.oracle
                        .try_set_price(&w.reporter, &fshare(), &price, &w.now())
                        .is_ok(),
                ),
                6 => (
                    "withdraw",
                    w.vault.try_withdraw(&1, &w.donor, &u, &w.donor).is_ok(),
                ),
                7 => (
                    "request_redeem",
                    w.vault.try_request_redeem(&USDC, &u).is_ok(),
                ),
                8 => ("cancel_redeem", w.vault.try_cancel_redeem(&id).is_ok()),
                9 => ("claim", w.vault.try_claim(&u).is_ok()),
                10 => (
                    "confirm_subscription",
                    w.partner
                        .try_confirm_subscription(&1, &1, &crate::oid(&w.partner.env))
                        .is_ok(),
                ),
                11 => (
                    "set_loss_budget",
                    w.partner.try_set_loss_budget(&100).is_ok(),
                ),
                12 => (
                    "release_unbooked",
                    w.partner.try_release_unbooked(&1).is_ok(),
                ),
                13 => ("hold_received", w.partner.try_hold_received(&1).is_ok()),
                14 => (
                    "write_off_transit",
                    w.partner.try_write_off_transit(&1).is_ok(),
                ),
                15 => (
                    "set_deposits_closed",
                    w.vault.try_set_deposits_closed(&true).is_ok(),
                ),
                16 => ("set_limits", w.partner.try_set_limits(&DAY, &100).is_ok()),
                17 => (
                    "set_unlock_secs",
                    w.oracle.try_set_unlock_secs(&fshare(), &0).is_ok(),
                ),
                18 => (
                    "receive_redemption",
                    w.partner.try_receive_redemption(&1, &msg, &att).is_ok(),
                ),
                _ => ("unpause", w.vault.try_unpause(&w.owner).is_ok()),
            };
            w.e.mock_all_auths();
            stat(format!(
                "unauth {name}: {}",
                if r { "OK" } else { "refused" }
            ));
            if r {
                return Err(fail(
                    w,
                    "auth",
                    format!("{name} succeeded without any authorization (user {k})"),
                ));
            }
            format!("unauth {name} -> refused")
        }
    };
    w.log.push(res);
    let post = w.snap();
    // What time and prices moved in this step (I10 allowances).
    // I11 a recorded price below the target is a drop, dated now (F-E)
    let fell = match (fx.wrote, &pre.unlock) {
        (Some(p), Some(u)) => p < u.target,
        _ => false,
    };
    let expect_fall = if fell { post.t } else { pre.last_fall };
    if post.last_fall != expect_fall {
        return Err(fail(
            w,
            "I11 last_fall",
            format!(
                "last_fall {} -> {}, expected {expect_fall} (recorded {:?})",
                pre.last_fall, post.last_fall, fx.wrote
            ),
        ));
    }
    // the old schedule run forward to now (time), then what the action did
    // to the valuation price on top of it
    let on_schedule = pre.unlock.as_ref().map(|u| u.at(post.t));
    let unit_time = match (pre.ul(), on_schedule) {
        (Some(p0), Some(p1)) => val(pre.units, p1) - val(pre.units, p0),
        _ => 0,
    };
    let unit_delta = match (on_schedule, post.ul()) {
        (Some(p0), Some(p1)) => val(pre.units, p1) - val(pre.units, p0),
        _ => 0,
    };
    if unit_delta > 0
        && matches!(a, A::SetPrice(..) | A::ForcePrice(..))
        && post.unlock.as_ref().is_some_and(|u| u.secs == 0)
    {
        // The feed's `unlock_secs` is 0: the owner configured no smoothing,
        // so a rise is meant to reach the valuation at once. With smoothing
        // on, the same push is held to the strict rule.
        fx.up += unit_delta + 1;
        stat("note: unsmoothed rise (unlock_secs 0)".into());
    }
    if post.t > pre.t {
        // released over time: the unlock, the queue surplus, the deferred
        // fill differences (a positive one raises the value as it runs off,
        // a negative one lowers it)
        fx.up += unit_time.max(0)
            // the view reads 0 while the vault cannot be valued (halted
            // feed): the modelled release counts too
            + (pre.held - post.held)
                .max(w.raw_held(pre.t) - w.raw_held(post.t))
                .max(0)
            + (pre.deferred - post.deferred).max(0)
            + 3;
        // the held surplus can grow back as its cap (half of gross)
        // rises with time
        fx.down += (post.deferred - pre.deferred).max(0) + (post.held - pre.held).max(0) + 3;
    }
    // a price fall applies at once, by design, to the unlocked valuation and
    // to the raw cap on it
    let raw_delta = match (&pre.unlock, &post.unlock) {
        (Some(u0), Some(u1)) => val(pre.units, u1.target) - val(pre.units, u0.target),
        _ => 0,
    };
    if unit_delta < 0 || raw_delta < 0 {
        fx.down += (-unit_delta).max(-raw_delta) + 1;
    }
    if fell && fx.wrote.is_some() {
        // a target drop is a fall: it voids a subscription's negative
        // deferral (F-E), whose value is lost at once like any fall
        fx.down += (-pre.deferred).max(0) + 1;
    }
    check(w, &pre, &post, &fx)
}

// ---------------------------------------------------------------- invariants

fn check(w: &mut W, pre: &Snap, s: &Snap, fx: &Fx) -> Result<(), TestCaseError> {
    let n = w.users.len();
    // I1 vault USDC >= reserved
    if s.vault_usdc < s.reserved {
        return Err(fail(
            w,
            "I1 usdc>=reserved",
            format!("usdc {} < reserved {}", s.vault_usdc, s.reserved),
        ));
    }
    // I2 sum claimable == reserved
    let sc: i128 = s.claimable.iter().sum();
    if sc != s.reserved {
        return Err(fail(
            w,
            "I2 claimables",
            format!("sum claimable {sc} != reserved {}", s.reserved),
        ));
    }
    // I3 pending == vault-held shares == sum of open requests
    let sr: i128 = s.requests.iter().map(|r| r.1.shares).sum();
    if s.pending != s.vault_self || s.pending != sr {
        return Err(fail(
            w,
            "I3 pending",
            format!(
                "pending {} vault-held {} requests {sr}",
                s.pending, s.vault_self
            ),
        ));
    }
    // I4 supply == sum of balances (users + vault + seed holder)
    let sb: i128 = s.bal.iter().sum::<i128>() + s.vault_self + s.seed_bal;
    if sb != s.supply {
        return Err(fail(
            w,
            "I4 supply",
            format!("supply {} != sum balances {sb}", s.supply),
        ));
    }
    // I13 process_redeems against an exact model
    let mut process_tol = 0;
    if let Some((max, r)) = fx.processed {
        let model = pre.ta.filter(|_| !pre.paused).map(|ta| {
            let mut supply = pre.supply;
            let mut total = ta;
            let mut liquid = pre.liquid;
            let mut done = 0u32;
            let mut paid = 0u32;
            let mut surplus = 0i128;
            let mut credits = vec![0i128; n];
            if !impaired(supply, total) {
                let mut id = pre.head;
                while id < pre.tail && done < max && paid < MAX_PAID_PER_CALL {
                    let Some((_, req)) = pre.requests.iter().find(|(j, _)| *j == id) else {
                        id += 1;
                        done += 1;
                        continue;
                    };
                    let worth = req.shares * (total + 1) / (supply + 1);
                    let assets = worth.min(req.assets);
                    if assets > liquid {
                        break;
                    }
                    surplus += worth - assets;
                    supply -= req.shares;
                    total -= worth;
                    liquid -= assets;
                    if let Some(k) = w.users.iter().position(|x| *x == req.owner) {
                        credits[k] += assets;
                    }
                    paid += 1;
                    id += 1;
                    done += 1;
                }
            }
            (done, surplus, credits, paid)
        });
        match (model, r) {
            (None, Some(_)) => {
                return Err(fail(
                    w,
                    "I13 process",
                    "process_redeems ran while paused or unvaluable".into(),
                ))
            }
            (Some((done, ..)), None) => {
                return Err(fail(
                    w,
                    "I13 process",
                    format!("process_redeems reverted; model consumes {done}"),
                ))
            }
            (Some((done, surplus, credits, paid)), Some(got)) => {
                if got != done || s.head != pre.head + done as u64 {
                    return Err(fail(
                        w,
                        "I13 process",
                        format!(
                            "consumed {got} (head {} -> {}), model {done}",
                            pre.head, s.head
                        ),
                    ));
                }
                for (k, c) in credits.iter().enumerate() {
                    let d = s.claimable[k] - pre.claimable[k];
                    if d != *c {
                        return Err(fail(
                            w,
                            "I13 process",
                            format!("user {k} credited {d}, model {c}"),
                        ));
                    }
                }
                if surplus > 0 {
                    w.hold_surplus(s.t, surplus);
                }
                obs_max("queue surplus held per process call (stroops)", surplus);
                process_tol = paid as i128;
            }
            (None, None) => {}
        }
    }
    // I5 adapter books: the USDC is idle + unbooked; a positive deferral is
    // a gain still being released, kept on the adapter as cash
    let idle = s.adapter_usdc - s.unbooked;
    if idle < 0
        || s.available != (idle - s.deferred.max(0)).max(0)
        || s.unbooked < 0
        || s.units < 0
        || s.in_transit < 0
    {
        return Err(fail(
            w,
            "I5 adapter",
            format!(
                "usdc {} idle {idle} available {} deferred {} unbooked {} units {} in_transit {}",
                s.adapter_usdc, s.available, s.deferred, s.unbooked, s.units, s.in_transit
            ),
        ));
    }
    // I6 engine == sum adapters
    if s.engine_tv != s.partner_tv {
        return Err(fail(
            w,
            "I6 engine",
            format!("engine {:?} adapter {:?}", s.engine_tv, s.partner_tv),
        ));
    }
    // I7 total_assets = gross - held surplus, gross = liquid + deployed, the
    // held surplus = min(the modelled release, gross / 2); the adapter's
    // value = min(cash + units x unlocked - deferred, cash + units x raw),
    // cash = idle + in transit
    if let Some(ta) = s.ta {
        let Some(tv) = s.engine_tv else {
            return Err(fail(
                w,
                "I7 total",
                "total_assets valued but the engine did not".into(),
            ));
        };
        let gross = s.liquid + tv;
        let raw_held = w.raw_held(s.t);
        let held = raw_held.min(gross.max(0) / 2);
        if s.held != held || ta != (gross - held).max(0) {
            return Err(fail(
                w,
                "I7 total",
                format!(
                    "ta {ta}, held {} (model raw {} cap {}), liquid {} deployed {tv}",
                    s.held,
                    raw_held,
                    gross / 2,
                    s.liquid
                ),
            ));
        }
        let (unl, raw) = match (s.units, s.unlocked, s.raw) {
            (0, _, _) => (0, 0),
            (u, Some(p), Some(r)) => (val(u, p), val(u, r)),
            _ => {
                return Err(fail(
                    w,
                    "I7 adapter(model)",
                    "units valued without a price".into(),
                ))
            }
        };
        let cash = idle + s.in_transit;
        let expect = (cash + unl - s.deferred).min(cash + raw);
        if tv != expect {
            return Err(fail(
                w,
                "I7 adapter(model)",
                format!(
                    "adapter value {tv} != min(cash {cash} + units*unlocked {unl} - deferred {}, cash + units*raw {raw})",
                    s.deferred
                ),
            ));
        }
        if unl - s.deferred > raw {
            obs_max(
                "raw cap binding: smoothed value above units x raw (stroops)",
                unl - s.deferred - raw,
            );
        }
    } else if s.engine_tv.is_some() {
        return Err(fail(
            w,
            "I7 total",
            "engine valued but total_assets failed".into(),
        ));
    }
    let raw_held = w.raw_held(s.t);
    if raw_held > 0 && s.ta.is_some() && s.held < raw_held {
        obs_max(
            "held surplus cap binding: raw held - held (stroops)",
            raw_held - s.held,
        );
    }
    // I11 unlocked <= raw; same availability; matches the unlock state
    match (s.raw, s.unlocked) {
        (Some(r), Some(u)) if u > r || Some(u) != s.ul().map(|x| x.min(r)) => {
            return Err(fail(
                w,
                "I11 unlocked<=raw",
                format!("unlocked {u} raw {r} schedule {:?}", s.ul()),
            ))
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(fail(
                w,
                "I11 unlocked<=raw",
                format!("raw {:?} unlocked {:?}", s.raw, s.unlocked),
            ))
        }
        _ => {}
    }
    if let Some(u) = &s.unlock {
        let expect_end = if u.target > u.base {
            u.start + u.secs
        } else {
            0
        };
        if s.unlock_end != expect_end {
            return Err(fail(
                w,
                "I11 unlock_end",
                format!("unlock_end {} for {u:?}", s.unlock_end),
            ));
        }
        if !s.halted && s.raw != Some(u.target) {
            return Err(fail(
                w,
                "I11 target",
                format!("raw {:?} != unlock target {}", s.raw, u.target),
            ));
        }
    }
    // I12 max_* never panic; zero when unvaluable, paused or closed
    for (k, u) in w.users.clone().iter().enumerate() {
        let m = [
            w.vault.try_max_deposit(u),
            w.vault.try_max_mint(u),
            w.vault.try_max_withdraw(u),
            w.vault.try_max_redeem(u),
        ];
        let mut vals = [0i128; 4];
        for (i, r) in m.into_iter().enumerate() {
            match ok(r) {
                Some(v) => vals[i] = v,
                None => {
                    return Err(fail(
                        w,
                        "I12 max-no-panic",
                        format!("max_* #{i} reverted for user {k}"),
                    ))
                }
            }
        }
        let zero = vals.iter().all(|v| *v == 0);
        if (s.ta.is_none() || s.paused) && !zero {
            return Err(fail(
                w,
                "I12 max-zero",
                format!(
                    "user {k}: ta {:?} paused {} halted {} but max_* = {vals:?}",
                    s.ta, s.paused, s.halted
                ),
            ));
        }
        if s.closed && (vals[0] != 0 || vals[1] != 0) {
            return Err(fail(
                w,
                "I12 closed",
                format!("deposits closed but max_deposit/mint = {vals:?}"),
            ));
        }
        if s.halted && s.ta.is_some() && s.units > 0 {
            return Err(fail(
                w,
                "I12 halt",
                format!(
                    "halted with {} units but total_assets = {:?}",
                    s.units, s.ta
                ),
            ));
        }
        if vals[2] != 0 || vals[3] != 0 {
            return Err(fail(
                w,
                "I12 queue-only",
                format!(
                    "max_withdraw/max_redeem = {:?}, exits are queue-only",
                    &vals[2..]
                ),
            ));
        }
    }
    // I8 loss budget: the views match the model; a charged fill fits it
    if let Some(f) = &fx.fill {
        if let Some((st, budget)) = f.charged {
            if st.1 + st.2 > budget {
                return Err(fail(
                    w,
                    "I8 loss<=budget",
                    format!("used {} + carried {} > budget {budget}", st.1, st.2),
                ));
            }
            w.loss.stored = Some(st);
            w.losses.push((s.t, f.loss, budget));
        }
        if s.deferred != pre.deferred + f.defer {
            return Err(fail(
                w,
                "I7 deferred",
                format!(
                    "deferred {} -> {}, model change {}",
                    pre.deferred, s.deferred, f.defer
                ),
            ));
        }
    }
    let (st, used, prev, base, prev_base) = w.loss.windows(s.t);
    if s.loss_window != (st, used)
        || s.loss_carried != prev
        || s.loss_base != base
        || s.loss_prev_base != prev_base
    {
        return Err(fail(
            w,
            "I8 loss-model",
            format!(
                "views window {:?} carried {} base {} prev base {}, model ({st}, {used}) {prev} {base} {prev_base}",
                s.loss_window, s.loss_carried, s.loss_base, s.loss_prev_base
            ),
        ));
    }
    // any 7-day span sees at most the largest budget charged in the two
    // windows it can overlap
    w.losses.retain(|l| l.0 + 2 * LOSS_WINDOW > s.t);
    let span: i128 = w
        .losses
        .iter()
        .filter(|l| l.0 + LOSS_WINDOW > s.t)
        .map(|l| l.1)
        .sum();
    let cap = w.losses.iter().map(|l| l.2).max().unwrap_or(0);
    if span > cap {
        return Err(fail(
            w,
            "I8 sliding",
            format!("fills lost {span} in the last 7 days, largest budget {cap}"),
        ));
    }
    // I10 share price steps
    let holdings: Vec<i128> = (0..n)
        .map(|k| {
            s.bal[k]
                + s.requests
                    .iter()
                    .filter(|r| r.1.owner == w.users[k])
                    .map(|r| r.1.shares)
                    .sum::<i128>()
        })
        .collect();
    let pps_tol = |ta: i128, sup: i128| 2 * ((ta + 1 + sup) / (sup + 1)) + 3;
    if fx.pre_capped || (s.ta.is_some() && w.raw_held(s.t) > s.held) {
        // strict all the same: recorded to see how often it binds
        stat("note: held-surplus cap (gross/2) binding".into());
    }
    if let Some(x) = fx.exempt {
        w.jump_skip.get_or_insert(match x {
            Exempt::WriteOff => "write-off",
            Exempt::HoldReceived => "hold_received",
            Exempt::ReleaseUnbooked => "release_unbooked",
            Exempt::ForcedFall => "forced fall",
        });
    }
    w.up_acc += fx.up;
    w.down_acc += fx.down;
    if let Some(ta1) = s.ta {
        if let Some(b) = w.base.clone() {
            let s0 = b.supply;
            let ta0 = b.ta;
            // jn/(S0+1) = (TA1+1) - (S1+1)(TA0+1)/(S0+1): the change of the
            // share price times the shares now out, in stroops of value
            let jn = (ta1 + 1) * (s0 + 1) - (s.supply + 1) * (ta0 + 1);
            let tol = pps_tol(ta0, s0) + pps_tol(ta1, s.supply) + process_tol + 2;
            let j = jn / (s0 + 1);
            if let Some(why) = w.jump_skip {
                obs_max(
                    &format!("exempt step ({why}): |value step| (stroops)"),
                    j.abs(),
                );
            } else {
                if jn > (w.up_acc + tol) * (s0 + 1) {
                    return Err(fail(w, "I10 jump-up", format!(
                        "share price rose by {j} stroops of value in one step; allowed {} + rounding {tol}; \
                         TA {ta0} -> {ta1}, supply {s0} -> {}, held {} -> {}, deferred {} -> {}, \
                         unlocked {:?} -> {:?}, raw {:?}, units {} -> {}",
                        w.up_acc, s.supply, pre.held, s.held, pre.deferred, s.deferred,
                        pre.unlocked, s.unlocked, s.raw, pre.units, s.units)));
                }
                if -jn > (w.down_acc + tol) * (s0 + 1) {
                    return Err(fail(w, "I10 jump-down", format!(
                        "share price fell by {} stroops of value in one step; allowed {} + rounding {tol}; \
                         TA {ta0} -> {ta1}, supply {s0} -> {}, held {} -> {}, deferred {} -> {}, \
                         unlocked {:?} -> {:?}, raw {:?}, units {} -> {}",
                        -j, w.down_acc, s.supply, pre.held, s.held, pre.deferred, s.deferred,
                        pre.unlocked, s.unlocked, s.raw, pre.units, s.units)));
                }
            }
        }
        // I9 pro-rata ledger
        if let Some(b) = &w.base {
            for k in 0..n {
                let h = b.holdings[k];
                let d = h * (ta1 + 1) / (s.supply + 1) - h * (b.ta + 1) / (b.supply + 1);
                w.entitled[k] += d;
                w.tol[k] += 1; // floor on each side of the difference
            }
        }
        if let Some(k) = fx.user_op {
            w.tol[k] += 2 * ((ta1 + 1 + s.supply) / (s.supply + 1)) + 2;
        }
        for k in 0..n {
            let queued: i128 = s
                .requests
                .iter()
                .filter(|r| r.1.owner == w.users[k])
                .map(|r| (r.1.shares * (ta1 + 1) / (s.supply + 1)).min(r.1.assets))
                .sum();
            let held = s.bal[k] * (ta1 + 1) / (s.supply + 1) + queued;
            let gain = s.uusdc[k] - w.init_usdc[k] + s.claimable[k] + held;
            let ent = w.entitled[k] + 1;
            if gain > ent + w.tol[k] {
                return Err(fail(
                    w,
                    "I9 pro-rata",
                    format!(
                        "user {k} gain {gain} > entitled yield {ent} + rounding {}",
                        w.tol[k]
                    ),
                ));
            }
            if w.honest && !w.tainted && gain < -w.tol[k] {
                return Err(fail(
                    w,
                    "I9 honest-ledger",
                    format!(
                        "user {k} lost {} (> rounding {}) with no price move/donation/off-fair fill",
                        -gain, w.tol[k]
                    ),
                ));
            }
            if w.honest && !w.tainted {
                obs_max("honest: max user gain (stroops)", gain);
                obs_max("honest: max user loss (stroops)", -gain);
            } else {
                obs_max("any: max (gain - entitled) (stroops)", gain - ent);
            }
        }
        w.base = Some(Base {
            ta: ta1,
            supply: s.supply,
            holdings,
        });
        w.up_acc = 0;
        w.down_acc = 0;
        w.jump_skip = None;
    }
    Ok(())
}

// ---------------------------------------------------------------- runner

fn run_seq(setup: &Setup, actions: &[A]) -> Result<(), TestCaseError> {
    SEQS.fetch_add(1, Ordering::Relaxed);
    let mut w = W::new(setup);
    w.log.push(format!("setup {setup:?}"));
    let pre = w.snap();
    check(&mut w, &pre, &pre, &Fx::default())?;
    for a in actions {
        STEPS.fetch_add(1, Ordering::Relaxed);
        step(&mut w, a)?;
    }
    Ok(())
}

fn env<T: std::str::FromStr>(k: &str) -> Option<T> {
    std::env::var(k).ok().and_then(|v| v.parse().ok())
}

#[test]
fn fuzz_sequences() {
    let cases: u32 = env("PROPTEST_CASES").unwrap_or(24);
    let max_len: usize = env("FUZZ_STEPS").unwrap_or(60);
    let mut cfg = PtConfig::with_cases(cases);
    cfg.max_shrink_iters = env("FUZZ_SHRINK").unwrap_or(20_000);
    cfg.failure_persistence = None;
    // Fixed seed by default, so CI is reproducible; FUZZ_SEED picks another,
    // FUZZ_RANDOM=1 a fresh one.
    let seed: u64 = match (
        env::<u64>("FUZZ_SEED"),
        std::env::var("FUZZ_RANDOM").is_ok(),
    ) {
        (Some(s), _) => s,
        (None, true) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
        (None, false) => 0xA6A3_A5EE_D000_0001,
    };
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &bytes);
    let mut runner = TestRunner::new_with_rng(cfg, rng);
    let strat = (
        setup_strategy(),
        proptest::collection::vec(action(), 1..max_len.max(2)),
    );
    let t0 = std::time::Instant::now();
    let r = runner.run(&strat, |(setup, actions)| run_seq(&setup, &actions));
    std::println!(
        "\n== fuzz (seed {seed}): {cases} cases, {} sequences, {} steps (incl. shrinking) in {:?}",
        SEQS.load(Ordering::Relaxed),
        STEPS.load(Ordering::Relaxed),
        t0.elapsed()
    );
    if std::env::var("FUZZ_STATS").is_ok() {
        for (k, v) in STATS.lock().unwrap().iter() {
            std::println!("  {v:>8}  {k}");
        }
    }
    for (k, v) in OBS.lock().unwrap().iter() {
        std::println!("  obs {k}: {v}");
    }
    match r {
        Ok(()) => {}
        Err(TestError::Fail(why, (setup, actions))) => {
            std::println!(
                "\nMINIMAL FAILING SEQUENCE ({} actions):\nsetup = {setup:?}",
                actions.len()
            );
            for a in &actions {
                std::println!("  {a:?}");
            }
            std::println!("\n{why}");
            panic!("invariant violated");
        }
        Err(e) => panic!("{e}"),
    }
}

// ---------------------------------------------------------------- regressions

fn poc_world<'a>() -> W<'a> {
    W::new(&Setup {
        honest: false,
        users: vec![2_000_000, 2_000_000, 2_000_000],
        unlock_secs: 3, // 7 days
        floor_bps: 0,
        seed_deposit: false,
        pre_yield: 0,
        price0: 1_000, // 1.0
        seed_invest: 0,
    })
}

/// Was F1: a redemption booked at the raw price while a rise was still
/// locked released the locked part at once, so a deposit placed just before
/// it took a pro-rata share. The gap is now deferred on the oracle's
/// schedule: the fill does not move the share price.
#[test]
fn regression_f1_redemption_fill_during_unlock_is_deferred() {
    let w = poc_world();
    let (alice, mallory) = (w.users[0].clone(), w.users[2].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.engine.allocate(&w.partner.address, &(1_000_000 * USDC));
    w.partner.dispatch(&(1_000_000 * USDC));
    w.partner.confirm_subscription(
        &(1_000_000 * USDC),
        &(1_000_000 * 1_000_000),
        &crate::oid(&w.partner.env),
    );
    let t = w.now() + 600;
    w.e.ledger().set_timestamp(t);
    // weekly NAV step +0.4%, visible on Ethereum first
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 1004 / 1000), &t);
    // Mallory deposits just before the operator books a redemption of all units
    let d = 1_000_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let ta0 = w.vault.total_assets();
    let units = w.partner.units();
    let usdc = units * ONE * 1004 / 1000 / 1_000_000;
    w.fund_operator(usdc);
    w.partner.settle_redemption(&units, &usdc);
    let ta1 = w.vault.total_assets();
    assert!(
        w.partner.deferred() > 3_000 * USDC,
        "the locked part is deferred"
    );
    assert!((ta1 - ta0).abs() <= 2, "settle moved TA {ta0} -> {ta1}");
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    assert!(profit <= 2, "Mallory profit {profit} stroops after 0 s");
}

/// Was F2: queued shares paid at their (lower) request-time quote handed the
/// gap to the remaining holders in one step when `process_redeems` ran, so
/// deposit -> process_redeems -> withdraw captured it. The gap is now held
/// and released over 7 days: the sandwich earns nothing.
#[test]
fn regression_f2_process_redeems_surplus_is_released_over_time() {
    let w = poc_world();
    let (alice, bob, mallory) = (w.users[0].clone(), w.users[1].clone(), w.users[2].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.vault.deposit(&(1_000_000 * USDC), &bob, &bob, &bob);
    w.engine.allocate(&w.partner.address, &(2_000_000 * USDC));
    w.partner.dispatch(&(2_000_000 * USDC));
    w.partner.confirm_subscription(
        &(2_000_000 * USDC),
        &(2_000_000 * 1_000_000),
        &crate::oid(&w.partner.env),
    );
    let shares = w.vault.balance(&bob);
    w.vault.request_redeem(&shares, &bob);
    // three weekly +0.4% steps, each fully unlocked
    let mut p = ONE;
    for _ in 0..3 {
        let t = w.now() + 7 * DAY;
        w.e.ledger().set_timestamp(t);
        p = p * 1004 / 1000;
        w.oracle.push(&w.reporter, &fshare(), &p, &t);
    }
    let t = w.now() + 7 * DAY;
    w.e.ledger().set_timestamp(t);
    w.oracle.push(&w.reporter, &fshare(), &p, &t);
    // the operator brings 1.1M of units back
    let units = 1_100_000 * 1_000_000;
    let usdc = val(units, p);
    w.fund_operator(usdc);
    w.partner.settle_redemption(&units, &usdc);
    w.engine.deallocate(&w.partner.address, &usdc);
    let quote = w.vault.redeem_request(&0).unwrap().assets;
    let value = w.vault.preview_redeem(&shares);
    assert!(value - quote > 10_000 * USDC, "a real gap to release");
    // sandwich, all in one ledger
    let d = 1_000_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let ta0 = w.vault.total_assets();
    let s0 = w.vault.total_supply();
    assert_eq!(w.vault.process_redeems(&5), 1);
    let ta1 = w.vault.total_assets();
    let s1 = w.vault.total_supply();
    // price per share unchanged up to rounding
    let jn = (ta1 + 1) * (s0 + 1) - (s1 + 1) * (ta0 + 1);
    assert!(jn.abs() <= 3 * (s0 + 1), "process stepped the price");
    assert!((w.vault.held_surplus() - (value - quote)).abs() <= 2);
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    assert!(profit <= 2, "Mallory sandwich profit {profit} stroops");
}

// ---------------------------------------------------------------- tenth-pass findings
//
// PoCs of what the fuzzer found on the ninth and tenth passes, kept as
// regressions that assert the fixed behaviour.

/// Was F-A: `set_unlock_secs(0)` during a release put the whole locked rise
/// into `total_assets` in that one owner call (not pause-gated), and a
/// deposit just before it took a pro-rata share. A running release now keeps
/// at least its remaining time.
#[test]
fn regression_fa_lowering_unlock_secs_does_not_release_the_locked_rise() {
    let w = poc_world();
    let (alice, mallory) = (w.users[0].clone(), w.users[2].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.engine.allocate(&w.partner.address, &(1_000_000 * USDC));
    w.partner.dispatch(&(1_000_000 * USDC));
    w.partner.confirm_subscription(
        &(1_000_000 * USDC),
        &(1_000_000 * 1_000_000),
        &crate::oid(&w.partner.env),
    );
    let t = w.now() + 600;
    w.e.ledger().set_timestamp(t);
    // +0.4% NAV step, being released over 7 days
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 1004 / 1000), &t);
    let d = 1_000_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let ta0 = w.vault.total_assets();
    w.oracle.set_unlock_secs(&fshare(), &0);
    let ta1 = w.vault.total_assets();
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    std::println!(
        "F-A: TA {ta0} -> {ta1} (+{} USDC) on set_unlock_secs(0); Mallory profit {profit} stroops after 0 s",
        (ta1 - ta0) / USDC
    );
    assert!(ta1 - ta0 <= 2, "an owner setting stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
}

/// Was F-B (found on 1c4120d): a subscription filled during a release
/// defers the locked part as a negative amount. A fall then ended the
/// release, but the negative deferral kept running off on its own schedule:
/// the adapter stayed valued above `units x price` for up to `unlock_secs`,
/// so a holder exiting right after the fall was paid part of the loss.
/// The value is now capped at `cash + units x raw`: the fall applies at once.
#[test]
fn regression_fb_a_fall_after_a_deferred_subscription_applies_at_once() {
    let w = poc_world();
    let (alice, bob) = (w.users[0].clone(), w.users[1].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.vault.deposit(&(1_000_000 * USDC), &bob, &bob, &bob);
    w.engine.allocate(&w.partner.address, &(2_000_000 * USDC));
    w.partner.dispatch(&(2_000_000 * USDC));
    // +0.4% step, then a subscription at the raw price during the release
    let t = w.now() + 600;
    w.e.ledger().set_timestamp(t);
    let raw = ONE * 1004 / 1000;
    w.oracle.push(&w.reporter, &fshare(), &raw, &t);
    let units = 2_000_000 * USDC * 1_000_000 / raw;
    w.partner
        .confirm_subscription(&val(units, raw), &units, &crate::oid(&w.partner.env));
    let deferred0 = w.partner.deferred();
    // a day later the NAV falls 1%, below everything released
    let t = w.now() + DAY;
    w.e.ledger().set_timestamp(t);
    let low = ONE * 994 / 1000;
    w.oracle.push(&w.reporter, &fshare(), &low, &t);
    let market = w.partner.available() + w.partner.in_transit() + val(w.partner.units(), low);
    let booked = w.partner.total_value();
    let excess = booked - market;
    let bob_now = w.vault.preview_redeem(&w.vault.balance(&bob));
    // six days on, with no further move, the deferral has run off
    let t = w.now() + 6 * DAY;
    w.e.ledger().set_timestamp(t);
    w.oracle.push(&w.reporter, &fshare(), &low, &t);
    let bob_later = w.vault.preview_redeem(&w.vault.balance(&bob));
    std::println!(
        "F-B: deferred at the fill {deferred0}; after the fall the adapter is valued {booked} vs units x price {market} \
         ({} USDC above); Bob's shares worth {bob_now} right after the fall, {bob_later} six days later \
         ({} USDC less with no price move)",
        excess / USDC,
        (bob_now - bob_later) / USDC
    );
    assert!(excess <= 2, "the fall has not fully reached the valuation");
    assert!(
        bob_now - bob_later <= 2,
        "the value kept falling with no price move"
    );
}

/// Was F-C: after a fall, the raw cap held the adapter at `cash + units x
/// raw` while a subscription's negative deferral was still running off, and
/// the next rise lifted the cap at once (`min(deferral left, units x rise)`
/// in one reporter push). A fall now voids the negative deferral for good.
#[test]
fn regression_fc_a_rise_after_a_fall_does_not_release_the_deferral() {
    let w = poc_world();
    let (alice, bob, mallory) = (w.users[0].clone(), w.users[1].clone(), w.users[2].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.vault.deposit(&(1_000_000 * USDC), &bob, &bob, &bob);
    w.engine.allocate(&w.partner.address, &(2_000_000 * USDC));
    w.partner.dispatch(&(2_000_000 * USDC));
    // +0.4% step, a subscription at the raw price during its release
    let t = w.now() + 600;
    w.e.ledger().set_timestamp(t);
    let raw = ONE * 1004 / 1000;
    w.oracle.push(&w.reporter, &fshare(), &raw, &t);
    let units = 2_000_000 * USDC * 1_000_000 / raw;
    w.partner
        .confirm_subscription(&val(units, raw), &units, &crate::oid(&w.partner.env));
    // a day later the NAV falls 1%: the value is capped at units x raw
    let t = w.now() + DAY;
    w.e.ledger().set_timestamp(t);
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 994 / 1000), &t);
    // a day later the NAV recovers 0.5%; Mallory deposits just before
    let t = w.now() + DAY;
    w.e.ledger().set_timestamp(t);
    let d = 1_000_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let ta0 = w.vault.total_assets();
    let deferred = w.partner.deferred();
    assert_eq!(deferred, 0, "the fall voided the subscription's deferral");
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 999 / 1000), &t);
    let ta1 = w.vault.total_assets();
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    std::println!(
        "F-C: deferral left {deferred}; TA {ta0} -> {ta1} (+{} USDC) on one set_price; Mallory profit {profit} stroops ({} USDC) after 0 s",
        (ta1 - ta0) / USDC,
        profit / USDC
    );
    assert!(ta1 - ta0 <= 2, "a reporter push stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
}

/// Was F-D: with `held_surplus` capped at a tenth of gross assets, a whale
/// exit (1.9M queued against 50k, two weekly NAV steps) left a surplus above
/// the cap, released in the permissionless `process_redeems` itself; while
/// the cap bound, deposits and withdrawals stepped the price too. At half of
/// gross the same exit stays below the cap.
#[test]
fn regression_fd_whale_exit_surplus_stays_below_the_cap() {
    let w = poc_world();
    let (alice, bob, mallory) = (w.users[0].clone(), w.users[1].clone(), w.users[2].clone());
    w.vault.deposit(&(1_900_000 * USDC), &alice, &alice, &alice);
    w.vault.deposit(&(50_000 * USDC), &bob, &bob, &bob);
    w.engine.allocate(&w.partner.address, &(1_950_000 * USDC));
    w.partner.dispatch(&(1_950_000 * USDC));
    w.partner.confirm_subscription(
        &(1_950_000 * USDC),
        &(1_950_000 * 1_000_000),
        &crate::oid(&w.partner.env),
    );
    let shares = w.vault.balance(&alice);
    w.vault.request_redeem(&shares, &alice);
    // two weekly +0.4% steps while she waits, each fully released
    let mut p = ONE;
    for _ in 0..2 {
        let t = w.now() + 7 * DAY;
        w.e.ledger().set_timestamp(t);
        p = p * 1004 / 1000;
        w.oracle.push(&w.reporter, &fshare(), &p, &t);
    }
    let t = w.now() + 7 * DAY;
    w.e.ledger().set_timestamp(t);
    w.oracle.push(&w.reporter, &fshare(), &p, &t);
    // the operator brings back enough for her quote
    let quote = w.vault.redeem_request(&0).unwrap().assets;
    let units = quote * 1_000_000 / p + 1_000_000;
    let usdc = val(units, p);
    w.fund_operator(usdc);
    w.partner.settle_redemption(&units, &usdc);
    w.engine.deallocate(&w.partner.address, &usdc);
    // Mallory deposits just before the permissionless process call
    let d = 30_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let (ta0, s0) = (w.vault.total_assets(), w.vault.total_supply());
    let bob0 = w.vault.preview_redeem(&w.vault.balance(&bob));
    assert_eq!(w.vault.process_redeems(&5), 1);
    let (ta1, s1) = (w.vault.total_assets(), w.vault.total_supply());
    let bob1 = w.vault.preview_redeem(&w.vault.balance(&bob));
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    // value change on the shares still out, in stroops
    let step = ((ta1 + 1) * (s0 + 1) - (s1 + 1) * (ta0 + 1)) / (s0 + 1);
    std::println!(
        "F-D: surplus held {}; one process_redeems stepped the remaining shares' value by {} USDC; \
         Bob {bob0} -> {bob1}; Mallory profit {profit} stroops ({} USDC) after 0 s",
        w.vault.held_surplus(),
        step / USDC,
        profit / USDC
    );
    // a deposit after it does not move the share price either
    let carol = Address::generate(&w.e);
    w.sac.mint(&carol, &(100_000 * USDC));
    let bob2 = w.vault.preview_redeem(&w.vault.balance(&bob));
    w.vault.deposit(&(100_000 * USDC), &carol, &carol, &carol);
    let bob3 = w.vault.preview_redeem(&w.vault.balance(&bob));
    let carol_value = w.vault.preview_redeem(&w.vault.balance(&carol));
    std::println!(
        "F-D: a 100k deposit moves Bob {bob2} -> {bob3} ({} USDC); Carol's 100k is worth {carol_value}",
        (bob3 - bob2) / USDC
    );
    assert!(step <= 3, "process_redeems stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
    assert!(bob2 - bob3 <= 2, "a deposit stepped the share price down");
}

// ---------------------------------------------------------------- open findings
//
// PoCs that assert the documented behaviour and fail on the current code,
// hence `ignore`. Run:
// cargo test -p agama-integration-tests open_finding -- --ignored --nocapture

/// F-E (fixed): a lower push that stays above the price released so far (a
/// partial retracement of a locked rise) was not a fall in `record_unlock`: no
/// `last_fall`, so a subscription's negative deferral was not voided. It now
/// exceeds what the units can still gain, the raw cap binds, and the next
/// rise lifts it at once: `min(cap gap, units x rise)` in one reporter push,
/// as in F-C.
#[test]
fn regression_fe_a_rise_after_a_partial_retracement_does_not_release_the_deferral() {
    let w = poc_world();
    let (alice, bob, mallory) = (w.users[0].clone(), w.users[1].clone(), w.users[2].clone());
    w.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    w.vault.deposit(&(1_000_000 * USDC), &bob, &bob, &bob);
    w.engine.allocate(&w.partner.address, &(2_000_000 * USDC));
    w.partner.dispatch(&(2_000_000 * USDC));
    // +0.4% step, a subscription at the raw price during its release
    let t = w.now() + 600;
    w.e.ledger().set_timestamp(t);
    let raw = ONE * 1004 / 1000;
    w.oracle.push(&w.reporter, &fshare(), &raw, &t);
    let units = 2_000_000 * USDC * 1_000_000 / raw;
    w.partner
        .confirm_subscription(&val(units, raw), &units, &crate::oid(&w.partner.env));
    // a day later the NAV is revised to +0.2%: lower, but above the
    // released price, so not a fall
    let t = w.now() + DAY;
    w.e.ledger().set_timestamp(t);
    let fall0 = w.oracle.last_fall(&fshare());
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 1002 / 1000), &t);
    assert!(
        w.oracle.last_fall(&fshare()) > fall0,
        "a target drop is dated"
    );
    let deferred = w.partner.deferred();
    // then the NAV is back at +0.5%; Mallory deposits just before the push
    let d = 1_000_000 * USDC;
    w.vault.deposit(&d, &mallory, &mallory, &mallory);
    let ta0 = w.vault.total_assets();
    let t = w.now() + 5;
    w.e.ledger().set_timestamp(t);
    let ta0b = w.vault.total_assets();
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 1005 / 1000), &t);
    let ta1 = w.vault.total_assets();
    // exits are queue-only: the whole position, quoted now, paid at processing
    w.vault.request_redeem(&w.vault.balance(&mallory), &mallory);
    w.vault.process_redeems(&10);
    let out = w.vault.claim(&mallory);
    let left = w.vault.preview_redeem(&w.vault.balance(&mallory));
    let profit = out + left - d;
    std::println!(
        "F-E: deferral left {deferred}; TA {ta0} (5 s later {ta0b}) -> {ta1} (+{} USDC) on one set_price; \
         Mallory profit {profit} stroops ({} USDC) after 5 s",
        (ta1 - ta0b) / USDC,
        profit / USDC
    );
    assert!(ta1 - ta0b <= 2, "a reporter push stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
}
