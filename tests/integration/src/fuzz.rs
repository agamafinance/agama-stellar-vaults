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
//! - I1-I4: vault books (USDC = liquid + pending deposits + reserved, claims
//!   covered, custody, supply); the settled valuation moves only when settled
//! - I5-I7: adapter books (`available` keeps a positive deferral as cash),
//!   engine = adapter, live valuation = liquid + deployed, adapter value
//!   `min(cash + units x unlocked - deferred, cash + units x raw)`, deferral
//!   changes per fill
//! - I8: loss budget, exact model of the two-window accounting (carried loss
//!   judged on its own window's base), plus a sliding 7-day bound on what
//!   fills lose
//! - I10: no step of the live share price beyond rounding, up or down, on any
//!   single action, except value that comes from outside (a donation, a fill
//!   above the raw price) or goes outside (a fill below it, a price fall), time
//!   releases, owner repricing (write-off, hold/release of unbooked USDC,
//!   forced fall; see `Exempt`), and a settlement at a proposal the live
//!   valuation has left, for the part of the requests settled
//! - I9: pro-rata ledger: no user gains more than their holdings' share
//! - I11: unlocked price <= raw, released no faster than the schedule;
//!   `set_unlock_secs` never speeds up a running release; every drop of the
//!   target is dated (`last_fall`)
//! - I12: `max_*` never revert, are zero when paused
//! - I13: a settlement matches an exact model (deposits first, picks at the
//!   settled price, all or nothing)
//! - per call: refusals and successes match the contracts' documented rules
//!   (cancel until frozen, deposits closed, dispatch while paused,
//!   `max_age` cap, owner-only and paused-only calls, fill bounds)
extern crate std;

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient, Unlock};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient, SettleMode};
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
const GAP_BPS: i128 = 50;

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
    RequestDeposit(u8, Amt),
    RequestRedeem(u8, Amt),
    CancelDeposit(u8),
    CancelRedeem(u8),
    ClaimShares(u8, Amt),
    ClaimAssets(u8, Amt),
    /// Off the live valuation by so many tenths of a basis point.
    Propose(i16),
    /// Settles the pending proposal; how much of each request to pick.
    SettleProposed(u8, u8),
    /// Proposes the live valuation and settles it at once.
    Epoch(u8, u8),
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
        7 => (u, amt()).prop_map(|(u, a)| A::RequestDeposit(u, a)),
        8 => (u, amt()).prop_map(|(u, a)| A::RequestRedeem(u, a)),
        1 => u.prop_map(A::CancelDeposit),
        1 => u.prop_map(A::CancelRedeem),
        5 => (u, amt()).prop_map(|(u, a)| A::ClaimShares(u, a)),
        6 => (u, amt()).prop_map(|(u, a)| A::ClaimAssets(u, a)),
        3 => (-600i16..=600).prop_map(A::Propose),
        4 => (0u8..4, any::<u8>()).prop_map(|(m, p)| A::SettleProposed(m, p)),
        7 => (0u8..4, any::<u8>()).prop_map(|(m, p)| A::Epoch(m, p)),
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
        0u32..100_000_000,
        0u16..2_000,
        any::<u8>(),
    )
        .prop_map(
            |(honest, users, unlock_secs, floor_bps, pre_yield, price0, seed_invest)| Setup {
                seed_invest,
                pre_yield,
                price0,
                honest,
                users,
                unlock_secs,
                floor_bps,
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
    /// (assets, shares) each user can claim: the vault's own views read 0
    /// while paused, and claims do not move then
    claims: core::cell::RefCell<Vec<(i128, i128)>>,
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
    ta: Option<i128>,
    supply: i128,
    liquid: i128,
    reserved: i128,
    /// the settled valuation
    settled: i128,
    proposed: Option<i128>,
    pending_assets: i128,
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
    max_age: u64,
    slippage: u32,
    bal: Vec<i128>,
    /// waiting requests: assets of deposits, shares of redemptions
    pend_assets: Vec<i128>,
    pend_shares: Vec<i128>,
    /// frozen by the pending proposal, or pickable once it is settled
    frozen_dep: Vec<bool>,
    frozen_red: Vec<bool>,
    claim_assets: Vec<i128>,
    claim_shares: Vec<i128>,
    uusdc: Vec<i128>,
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

fn val(units: i128, price: i128) -> i128 {
    units * price / 1_000_000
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
                owner.clone(),
                owner.clone(),
                owner.clone(),
                agama_vault::FeeRates::default(),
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
        // prices move by up to 30% at once here: the guardrails have their own tests
        vault.set_guardrails_active(&false);
        // no minimum: dust is where rounding shows
        vault.set_min_deposit(&0);
        vault.set_min_redeem(&0);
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
        // deployment seed (not a tracked user), then pre-existing yield so the
        // share price is not exactly 1 and rounding is exercised
        sac.mint(&donor, &(10 * USDC + s.pre_yield as i128 * 7));
        crate::enter(&vault, &donor, 10 * USDC);
        usdc_c.transfer(&donor, &vault.address, &(s.pre_yield as i128 * 7));
        crate::settle(&vault, SettleMode::None, &[]);
        let seed_units = [0i128, 0, 10_000, 500_000][(s.seed_invest % 4) as usize] * USDC;
        if seed_units > 0 && !s.honest {
            // a deployment seed already invested: units from the first step
            sac.mint(&donor, &seed_units);
            crate::enter(&vault, &donor, seed_units);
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
        // two users hold shares from the start, so that short sequences redeem
        for (u, usdc) in users.iter().zip(&init).take(2) {
            crate::enter(&vault, u, usdc / 2);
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
            // the first deposits' rounding: a share, worth up to 8 stroops
            // after the pre-existing yield
            tol: vec![24; n],
            base: None,
            up_acc: 0,
            down_acc: 0,
            jump_skip: None,
            loss: LossModel::default(),
            claims: core::cell::RefCell::new(vec![(0, 0); n]),
            losses: Vec::new(),
            log: Vec::new(),
            e,
        }
    }

    fn now(&self) -> u64 {
        self.e.ledger().timestamp()
    }

    fn snap(&self) -> Snap {
        let v = &self.vault;
        let (de, re) = v.epoch_ids();
        let open: Vec<_> = self.users.iter().map(|u| v.open_requests(u)).collect();
        let amount = |r: &Option<agama_vault::Request>| r.as_ref().map_or(0, |r| r.amount);
        let old =
            |r: &Option<agama_vault::Request>, e: u64| r.as_ref().is_some_and(|r| r.epoch != e);
        if !v.paused() {
            *self.claims.borrow_mut() = self
                .users
                .iter()
                .map(|u| (v.max_withdraw(u), v.max_mint(u)))
                .collect();
        }
        let claims = self.claims.borrow().clone();
        let (liquid, engine_tv) = (v.liquid_assets(), ok(self.engine.try_total_value()));
        let adapter = self.partner.address.clone();
        let cfg = self.partner.config();
        let last = self.oracle.lastprice(&fshare());
        Snap {
            t: self.now(),
            ta: engine_tv.map(|d| liquid + d),
            supply: v.total_supply(),
            liquid,
            reserved: v.reserved_assets(),
            settled: v.total_assets(),
            proposed: v.proposed_valuation(),
            pending_assets: v.pending_assets(),
            vault_usdc: self.usdc.balance(&v.address),
            pending: v.pending_shares(),
            vault_self: v.balance(&v.address),
            seed_bal: v.balance(&self.donor),
            engine_tv,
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
            closed: v.max_cap() == 0,
            max_age: cfg.max_age,
            slippage: cfg.max_slippage_bps,
            bal: self.users.iter().map(|u| v.balance(u)).collect(),
            pend_assets: open.iter().map(|o| amount(&o.0)).collect(),
            pend_shares: open.iter().map(|o| amount(&o.1)).collect(),
            frozen_dep: open.iter().map(|o| old(&o.0, de)).collect(),
            frozen_red: open.iter().map(|o| old(&o.1, re)).collect(),
            claim_assets: claims.iter().map(|c| c.0).collect(),
            claim_shares: claims.iter().map(|c| c.1).collect(),
            uusdc: self.users.iter().map(|u| self.usdc.balance(u)).collect(),
            loss_window: self.partner.loss_window(),
            loss_carried: self.partner.loss_carried(),
            loss_base: self.partner.loss_base(),
            loss_prev_base: self.partner.loss_prev_base(),
            loss_bps: self.partner.loss_budget_bps(),
        }
    }

    /// Deposits through a settlement at the live valuation.
    fn enter(&self, u: &Address, assets: i128) {
        crate::enter(&self.vault, u, assets);
    }

    /// Redeems the whole position at the live valuation: what the liquid USDC
    /// pays, plus what the rest is worth.
    fn leave(&self, u: &Address) -> i128 {
        let shares = self.vault.balance(u);
        self.vault.request_redeem(&shares, u, u);
        let live = self.vault.live_valuation();
        let supply = self.vault.total_supply();
        let pick = shares.min(self.vault.liquid_assets() * supply / (live + 1));
        crate::settle(&self.vault, SettleMode::Redeem, &[(u.clone(), pick)]);
        let out = crate::claim_assets(&self.vault, u);
        out + (shares - pick) * (live + 1) / (supply + 1)
    }

    /// The position at the live valuation.
    fn worth(&self, u: &Address) -> i128 {
        let v = &self.vault;
        v.balance(u) * (v.live_valuation() + 1) / (v.total_supply() + 1)
    }

    /// Usually a user for whom `has` is not 0, so that sequences reach the
    /// redeem side; any user one time in four.
    fn user_with(&self, i: u8, has: &[i128]) -> (usize, Address) {
        let some: Vec<usize> = (0..has.len()).filter(|k| has[*k] > 0).collect();
        if some.is_empty() || i.is_multiple_of(4) {
            return self.user(i);
        }
        let k = some[i as usize % some.len()];
        (k, self.users[k].clone())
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

// ---------------------------------------------------------------- settlement model

const MODES: [SettleMode; 4] = [
    SettleMode::None,
    SettleMode::Deposit,
    SettleMode::Redeem,
    SettleMode::Both,
];

/// What a settlement at `total` should leave.
#[derive(Debug, PartialEq)]
struct Settled {
    total: i128,
    supply: i128,
    reserved: i128,
    /// assets credited to each user
    credits: Vec<i128>,
    /// shares each deposit is worth
    minted: Vec<i128>,
    /// value moved in or out at the settled price
    moved: i128,
}

/// `frozen`: the requests the settlement may take. `None`: refused (not enough
/// USDC, or deposits in a written-off vault).
fn model_settle(
    pre: &Snap,
    total: i128,
    mode: u8,
    picks: &[i128],
    frozen: &[bool],
) -> Option<Settled> {
    let n = picks.len();
    let (mut ta, mut supply, mut liquid) = (total, pre.supply, pre.liquid);
    let (mut minted, mut credits) = (vec![0; n], vec![0; n]);
    let mut moved = 0;
    let deposits: i128 = (0..n)
        .filter(|k| frozen[*k])
        .map(|k| pre.pend_assets[k])
        .sum();
    if matches!(MODES[mode as usize], SettleMode::Deposit | SettleMode::Both) && deposits > 0 {
        // a written-off vault settles no deposit
        if ta * 100 < supply {
            return None;
        }
        for k in (0..n).filter(|k| frozen[*k]) {
            minted[k] = pre.pend_assets[k] * (supply + 1) / (ta + 1);
        }
        let shares = deposits * (supply + 1) / (ta + 1);
        ta += deposits;
        supply += shares;
        liquid += deposits;
        moved += deposits;
    }
    let mut reserved = pre.reserved;
    let shares: i128 = picks.iter().sum();
    if shares > 0 {
        for k in 0..n {
            credits[k] = picks[k] * (ta + 1) / (supply + 1);
        }
        let assets = shares * (ta + 1) / (supply + 1);
        if assets > liquid {
            return None;
        }
        ta -= assets;
        supply -= shares;
        reserved += assets;
        moved += assets;
    }
    Some(Settled {
        total: ta,
        supply,
        reserved,
        credits,
        minted,
        moved,
    })
}

/// Settles `total` and checks the outcome against the model.
#[allow(clippy::too_many_arguments)]
fn settle_step(
    w: &mut W,
    fx: &mut Fx,
    pre: &Snap,
    name: &str,
    total: i128,
    (mode, pick): (u8, u8),
    frozen_dep: &[bool],
    frozen_red: &[bool],
    allowed: bool,
) -> Result<String, TestCaseError> {
    let n = w.users.len();
    let redeems = matches!(MODES[mode as usize], SettleMode::Redeem | SettleMode::Both);
    // each user's share of the pick varies with the selector
    let picks: Vec<i128> = (0..n)
        .map(
            |k| match (redeems && frozen_red[k], (pick as usize + k) % 4) {
                (false, _) | (_, 3) => 0,
                (_, 0) => pre.pend_shares[k],
                (_, 1) => pre.pend_shares[k] / 2,
                _ => pre.pend_shares[k].min(1),
            },
        )
        .collect();
    let list: Vec<_> = w.users.iter().cloned().zip(picks.iter().copied()).collect();
    let r = rec(
        name,
        w.vault
            .try_settle(&total, &MODES[mode as usize], &crate::picks(&w.e, &list)),
    );
    let model = model_settle(pre, total, mode, &picks, frozen_dep);
    if r.is_some() != (allowed && model.is_some()) {
        return Err(fail(
            w,
            "I13 settle",
            format!("{name}({total}) -> {r:?}, allowed {allowed}, model {model:?}"),
        ));
    }
    if r.is_some() {
        let m = model.unwrap();
        let got = (
            w.vault.total_assets(),
            w.vault.total_supply(),
            w.vault.reserved_assets(),
        );
        if got != (m.total, m.supply, m.reserved) {
            return Err(fail(w, "I13 settle", format!("{got:?} but model {m:?}")));
        }
        for (k, u) in w.users.clone().iter().enumerate() {
            let c = (
                w.vault.max_withdraw(u) - pre.claim_assets[k],
                w.vault.max_mint(u) - pre.claim_shares[k],
            );
            if c != (m.credits[k], m.minted[k]) {
                return Err(fail(
                    w,
                    "I13 settle",
                    format!("user {k} got {c:?}, model {m:?}"),
                ));
            }
        }
        // Requests settled at a price the live one has left move that part
        // of the gap between those who pass and those who stay.
        let live = pre.ta.unwrap();
        let gap = (live - total).abs();
        let shift = m.moved * gap / (total + 1) + 2 * n as i128 + 4;
        fx.up += shift;
        fx.down += shift;
        for t in w.tol.iter_mut() {
            *t += shift + 2 * ((live + 1 + pre.supply) / (pre.supply + 1));
        }
        if gap > 0 {
            w.taint("settled off the live valuation");
        }
        fx.settled = true;
    }
    Ok(format!(
        "{name}({total}, {:?}, {picks:?}) -> {r:?}",
        MODES[mode as usize]
    ))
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
    /// a settlement ran in this step
    settled: bool,
    user_op: Option<usize>,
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
    let mut fx = Fx::default();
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
        A::RequestDeposit(u, x) => {
            let (k, u) = w.user(*u);
            fx.user_op = Some(k);
            let amount = x.of(pre.uusdc[k]);
            let r = rec(
                "request_deposit",
                w.vault.try_request_deposit(&amount, &u, &u),
            );
            let locked = pre.pend_assets[k] > 0 && pre.frozen_dep[k] && pre.proposed.is_some();
            let expect =
                !pre.paused && !pre.closed && !locked && amount > 0 && amount <= pre.uusdc[k];
            if r.is_some() != expect {
                return Err(fail(
                    w,
                    "request",
                    format!("request_deposit {amount} -> {r:?}, expected ok={expect}"),
                ));
            }
            format!("request_deposit({k}, {amount}) -> {r:?}")
        }
        A::RequestRedeem(u, x) => {
            let (k, u) = w.user_with(*u, &pre.bal);
            fx.user_op = Some(k);
            let shares = x.of(pre.bal[k]);
            let r = rec(
                "request_redeem",
                w.vault.try_request_redeem(&shares, &u, &u),
            );
            let locked = pre.pend_shares[k] > 0 && pre.frozen_red[k] && pre.proposed.is_some();
            let expect = !pre.paused && !locked && shares > 0 && shares <= pre.bal[k];
            if r.is_some() != expect {
                return Err(fail(
                    w,
                    "request",
                    format!("request_redeem {shares} -> {r:?}, expected ok={expect}"),
                ));
            }
            format!("request_redeem({k}, {shares}) -> {r:?}")
        }
        A::CancelDeposit(u) => {
            let (k, u) = w.user_with(*u, &pre.pend_assets);
            fx.user_op = Some(k);
            let r = rec("cancel_deposit", w.vault.try_cancel_request_deposit(&u));
            let locked = pre.frozen_dep[k] && pre.proposed.is_some();
            if r.is_some() != (!pre.paused && pre.pend_assets[k] > 0 && !locked) {
                return Err(fail(w, "cancel", format!("cancel deposit -> {r:?}")));
            }
            format!("cancel_request_deposit({k}) -> {r:?}")
        }
        A::CancelRedeem(u) => {
            let (k, u) = w.user_with(*u, &pre.pend_shares);
            fx.user_op = Some(k);
            let r = rec("cancel_redeem", w.vault.try_cancel_request_redeem(&u));
            let locked = pre.frozen_red[k] && pre.proposed.is_some();
            if r.is_some() != (!pre.paused && pre.pend_shares[k] > 0 && !locked) {
                return Err(fail(w, "cancel", format!("cancel redeem -> {r:?}")));
            }
            format!("cancel_request_redeem({k}) -> {r:?}")
        }
        A::ClaimShares(u, x) => {
            let (k, u) = w.user_with(*u, &pre.claim_shares);
            fx.user_op = Some(k);
            let shares = x.of(pre.claim_shares[k]);
            let r = rec("mint", w.vault.try_mint(&shares, &u, &u, &w.donor));
            if r.is_some() != (!pre.paused && shares > 0 && shares <= pre.claim_shares[k]) {
                return Err(fail(w, "claim", format!("mint {shares} -> {r:?}")));
            }
            format!("mint({k}, {shares}) -> {r:?}")
        }
        A::ClaimAssets(u, x) => {
            let (k, u) = w.user_with(*u, &pre.claim_assets);
            fx.user_op = Some(k);
            let assets = x.of(pre.claim_assets[k]);
            let r = rec("withdraw", w.vault.try_withdraw(&assets, &u, &u, &w.donor));
            if r.is_some() != (!pre.paused && assets > 0 && assets <= pre.claim_assets[k]) {
                return Err(fail(w, "claim", format!("withdraw {assets} -> {r:?}")));
            }
            format!("withdraw({k}, {assets}) -> {r:?}")
        }
        A::Propose(o) => {
            let live = pre.ta.unwrap_or(pre.settled);
            let total = live + live * *o as i128 / 100_000;
            let r = rec("propose_valuation", w.vault.try_propose_valuation(&total));
            let expect =
                !pre.paused && pre.ta.is_some() && (total - live).abs() * BPS <= GAP_BPS * live;
            if r.is_some() != expect {
                return Err(fail(
                    w,
                    "propose",
                    format!("propose {total} (live {live}) -> {r:?}, expected ok={expect}"),
                ));
            }
            format!("propose_valuation({total}) live {live} -> {r:?}")
        }
        A::SettleProposed(mode, pick) => match pre.proposed {
            None => "settle -> skipped (nothing proposed)".into(),
            Some(total) => {
                let allowed = !pre.paused
                    && pre
                        .ta
                        .is_some_and(|live| (total - live).abs() * BPS <= GAP_BPS * live);
                let (fd, fr) = (pre.frozen_dep.clone(), pre.frozen_red.clone());
                settle_step(
                    w,
                    &mut fx,
                    &pre,
                    "settle",
                    total,
                    (*mode, *pick),
                    &fd,
                    &fr,
                    allowed,
                )?
            }
        },
        A::Epoch(mode, pick) => {
            let r = pre
                .ta
                .and_then(|live| rec("propose_valuation", w.vault.try_propose_valuation(&live)));
            if r.is_some() != (pre.ta.is_some() && !pre.paused) {
                return Err(fail(w, "propose", format!("live valuation refused: {r:?}")));
            }
            match (r, pre.ta) {
                (Some(_), Some(live)) => {
                    let all = vec![true; w.users.len()];
                    settle_step(
                        w,
                        &mut fx,
                        &pre,
                        "epoch",
                        live,
                        (*mode, *pick),
                        &all,
                        &all,
                        true,
                    )?
                }
                _ => "epoch -> no valuation".into(),
            }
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
            let cap = if *b { 0 } else { i128::MAX };
            let r = rec("set_max_cap", w.vault.try_set_max_cap(&cap));
            format!("set_max_cap({cap}) -> {r:?}")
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
                    w.vault.try_request_redeem(&USDC, &u, &u).is_ok(),
                ),
                8 => (
                    "cancel_request_redeem",
                    w.vault.try_cancel_request_redeem(&u).is_ok(),
                ),
                9 => (
                    "settle",
                    w.vault
                        .try_settle(
                            &pre.proposed.unwrap_or(pre.settled),
                            &SettleMode::None,
                            &crate::picks(&w.e, &[]),
                        )
                        .is_ok(),
                ),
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
                    "propose_valuation",
                    w.vault.try_propose_valuation(&pre.settled).is_ok(),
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
        // released over time: the unlock, the deferred
        // fill differences (a positive one raises the value as it runs off,
        // a negative one lowers it)
        fx.up += unit_time.max(0) + (pre.deferred - post.deferred).max(0) + 3;
        fx.down += (post.deferred - pre.deferred).max(0) + 3;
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
    // I1 the vault's USDC has three owners, each counted once
    let sp: i128 = s.pend_assets.iter().sum();
    if s.vault_usdc != s.reserved + s.pending_assets + s.liquid
        || s.pending_assets != sp
        || s.liquid < 0
    {
        return Err(fail(
            w,
            "I1 usdc",
            format!(
                "usdc {} reserved {} pending {} (requests {sp}) liquid {}",
                s.vault_usdc, s.reserved, s.pending_assets, s.liquid
            ),
        ));
    }
    // I2 the claims are covered, but for rounding
    let sc: i128 = s.claim_assets.iter().sum();
    if sc > s.reserved {
        return Err(fail(
            w,
            "I2 claims",
            format!("claims {sc} > reserved {}", s.reserved),
        ));
    }
    // I3 custody covers the waiting redemptions and the unclaimed deposits
    let sr: i128 = s.pend_shares.iter().sum();
    let sm: i128 = s.claim_shares.iter().sum();
    if s.pending != sr || s.vault_self < sr + sm {
        return Err(fail(
            w,
            "I3 custody",
            format!(
                "pending {} requests {sr} unclaimed {sm} vault-held {}",
                s.pending, s.vault_self
            ),
        ));
    }
    // I4 supply == sum of balances (users + vault + seed holder); the settled
    // valuation moves only in a settlement
    let sb: i128 = s.bal.iter().sum::<i128>() + s.vault_self + s.seed_bal;
    if sb != s.supply {
        return Err(fail(
            w,
            "I4 supply",
            format!("supply {} != sum balances {sb}", s.supply),
        ));
    }
    if !fx.settled && s.settled != pre.settled {
        return Err(fail(
            w,
            "I4 settled",
            format!(
                "total_assets {} -> {} without a settlement",
                pre.settled, s.settled
            ),
        ));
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
    // I7 the adapter's value = min(cash + units x unlocked - deferred, cash +
    // units x raw), cash = idle + in transit; the vault's live view adds its
    // liquid USDC
    if let Some(ta) = s.ta {
        let tv = s.engine_tv.unwrap();
        if ok(w.vault.try_live_valuation()) != Some(ta) {
            return Err(fail(w, "I7 live", format!("live_valuation is not {ta}")));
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
    } else if ok(w.vault.try_live_valuation()).is_some() {
        return Err(fail(w, "I7 live", "valued without the engine".into()));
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
    // I12 max_* never panic; zero when paused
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
        if s.paused && !zero {
            return Err(fail(
                w,
                "I12 max-zero",
                format!(
                    "user {k}: ta {:?} paused {} halted {} but max_* = {vals:?}",
                    s.ta, s.paused, s.halted
                ),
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
        .map(|k| s.bal[k] + s.pend_shares[k] + s.claim_shares[k])
        .collect();
    let pps_tol = |ta: i128, sup: i128| 2 * ((ta + 1 + sup) / (sup + 1)) + 3;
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
            let tol = pps_tol(ta0, s0) + pps_tol(ta1, s.supply) + 2;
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
                         TA {ta0} -> {ta1}, supply {s0} -> {}, deferred {} -> {}, \
                         unlocked {:?} -> {:?}, raw {:?}, units {} -> {}",
                        w.up_acc, s.supply, pre.deferred, s.deferred,
                        pre.unlocked, s.unlocked, s.raw, pre.units, s.units)));
                }
                if -jn > (w.down_acc + tol) * (s0 + 1) {
                    return Err(fail(w, "I10 jump-down", format!(
                        "share price fell by {} stroops of value in one step; allowed {} + rounding {tol}; \
                         TA {ta0} -> {ta1}, supply {s0} -> {}, deferred {} -> {}, \
                         unlocked {:?} -> {:?}, raw {:?}, units {} -> {}",
                        -j, w.down_acc, s.supply, pre.deferred, s.deferred,
                        pre.unlocked, s.unlocked, s.raw, pre.units, s.units)));
                }
            }
        }
        // I9 pro-rata ledger
        if let Some(b) = &w.base {
            for (k, now) in holdings.iter().enumerate() {
                // Shares settled in this step left at the settled price: the
                // step is borne by those that stay (what the leavers gained
                // or lost on it is in the settlement's tolerance).
                let h = if fx.settled {
                    b.holdings[k].min(*now)
                } else {
                    b.holdings[k]
                };
                let d = h * (ta1 + 1) / (s.supply + 1) - h * (b.ta + 1) / (b.supply + 1);
                w.entitled[k] += d;
                w.tol[k] += 1; // floor on each side of the difference
            }
        }
        if let Some(k) = fx.user_op {
            w.tol[k] += 2 * ((ta1 + 1 + s.supply) / (s.supply + 1)) + 2;
        }
        for (k, h) in holdings.iter().enumerate() {
            let held = h * (ta1 + 1) / (s.supply + 1);
            let gain = s.uusdc[k] - w.init_usdc[k] + s.claim_assets[k] + s.pend_assets[k] + held;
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
    w.enter(&alice, 1_000_000 * USDC);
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
    w.enter(&mallory, d);
    let ta0 = w.vault.live_valuation();
    let units = w.partner.units();
    let usdc = units * ONE * 1004 / 1000 / 1_000_000;
    w.fund_operator(usdc);
    w.partner.settle_redemption(&units, &usdc);
    let ta1 = w.vault.live_valuation();
    assert!(
        w.partner.deferred() > 3_000 * USDC,
        "the locked part is deferred"
    );
    assert!((ta1 - ta0).abs() <= 2, "settle moved TA {ta0} -> {ta1}");
    // out at once, at the valuation right after
    let profit = w.leave(&mallory) - d;
    assert!(profit <= 2, "Mallory profit {profit} stroops after 0 s");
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
    w.enter(&alice, 1_000_000 * USDC);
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
    w.enter(&mallory, d);
    let ta0 = w.vault.live_valuation();
    w.oracle.set_unlock_secs(&fshare(), &0);
    let ta1 = w.vault.live_valuation();
    // out at once, at the valuation right after
    let profit = w.leave(&mallory) - d;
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
    w.enter(&alice, 1_000_000 * USDC);
    w.enter(&bob, 1_000_000 * USDC);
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
    let bob_now = w.worth(&bob);
    // six days on, with no further move, the deferral has run off
    let t = w.now() + 6 * DAY;
    w.e.ledger().set_timestamp(t);
    w.oracle.push(&w.reporter, &fshare(), &low, &t);
    let bob_later = w.worth(&bob);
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
    w.enter(&alice, 1_000_000 * USDC);
    w.enter(&bob, 1_000_000 * USDC);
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
    w.enter(&mallory, d);
    let ta0 = w.vault.live_valuation();
    let deferred = w.partner.deferred();
    assert_eq!(deferred, 0, "the fall voided the subscription's deferral");
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 999 / 1000), &t);
    let ta1 = w.vault.live_valuation();
    // out at once, at the valuation right after
    let profit = w.leave(&mallory) - d;
    std::println!(
        "F-C: deferral left {deferred}; TA {ta0} -> {ta1} (+{} USDC) on one set_price; Mallory profit {profit} stroops ({} USDC) after 0 s",
        (ta1 - ta0) / USDC,
        profit / USDC
    );
    assert!(ta1 - ta0 <= 2, "a reporter push stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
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
    w.enter(&alice, 1_000_000 * USDC);
    w.enter(&bob, 1_000_000 * USDC);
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
    w.enter(&mallory, d);
    let ta0 = w.vault.live_valuation();
    let t = w.now() + 5;
    w.e.ledger().set_timestamp(t);
    let ta0b = w.vault.live_valuation();
    w.oracle
        .push(&w.reporter, &fshare(), &(ONE * 1005 / 1000), &t);
    let ta1 = w.vault.live_valuation();
    // out at once, at the valuation right after
    let profit = w.leave(&mallory) - d;
    std::println!(
        "F-E: deferral left {deferred}; TA {ta0} (5 s later {ta0b}) -> {ta1} (+{} USDC) on one set_price; \
         Mallory profit {profit} stroops ({} USDC) after 5 s",
        (ta1 - ta0b) / USDC,
        profit / USDC
    );
    assert!(ta1 - ta0b <= 2, "a reporter push stepped the share price");
    assert!(profit <= 2, "Mallory profit {profit}");
}
