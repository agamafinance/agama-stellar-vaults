//! Regressions from the 2026-12-21 audit: value moving between holders
//! through a deposit timed after queue processing, and a fall in the same
//! ledger as a subscription.

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, BytesN, Env, String,
};

const USDC: i128 = 10_000_000;
const ONE: i128 = 10_000_000;
const TK: i128 = 1_000_000;
const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;
const T_PUSH: u64 = 100 * DAY + 605;

struct S<'a> {
    e: Env,
    operator: Address,
    reporter: Address,
    mint: StellarAssetClient<'a>,
    vault: AgamaVaultContractClient<'a>,
    engine: AllocationEngineClient<'a>,
    oracle: AgamaOracleClient<'a>,
    partner: PrivateCreditAdapterClient<'a>,
    orders: core::cell::Cell<u8>,
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

fn deploy<'a>() -> S<'a> {
    let e = Env::default();
    e.cost_estimate().budget().reset_unlimited();
    e.mock_all_auths();
    e.ledger().set_timestamp(100 * DAY);
    let owner = Address::generate(&e);
    let curator = Address::generate(&e);
    let operator = Address::generate(&e);
    let reporter = Address::generate(&e);
    let usdc_id = e
        .register_stellar_asset_contract_v2(owner.clone())
        .address();
    let vault_id = e.register(
        AgamaVaultContract,
        (
            owner.clone(),
            usdc_id.clone(),
            String::from_str(&e, "A"),
            String::from_str(&e, "A"),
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
    oracle.add_feed(&fshare(), &500, &WEEK);
    open_guard(&e, &oracle, &fshare());
    oracle.force_price(&fshare(), &ONE, &(100 * DAY));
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
                max_age: 14 * DAY,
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
        &symbol_short!("P"),
        &symbol_short!("LU"),
        &10_000,
    );
    engine.set_reserve_floor(&0);
    let partner = PrivateCreditAdapterClient::new(&e, &partner_id);
    partner.set_loss_budget(&100);
    S {
        operator,
        reporter,
        mint: StellarAssetClient::new(&e, &usdc_id),
        vault,
        engine,
        oracle,
        partner,
        e,
        orders: core::cell::Cell::new(0),
    }
}

impl S<'_> {
    fn user(&self, a: i128) -> Address {
        let u = Address::generate(&self.e);
        self.mint.mint(&u, &a);
        u
    }
    fn at(&self, t: u64) {
        self.e.ledger().set_timestamp(t);
    }
    fn invest(&self, who: &Address, a: i128) {
        self.vault.deposit(&a, who, who, who);
        self.engine.allocate(&self.partner.address, &a);
        self.partner.dispatch(&a);
    }
    fn subscribe(&self, usdc: i128, units: i128) {
        let n = self.orders.get() + 1;
        self.orders.set(n);
        self.partner
            .confirm_subscription(&usdc, &units, &BytesN::from_array(&self.e, &[n; 32]));
    }
}

/// The repo's F-C scenario with the fall `gap` seconds after the
/// subscription: (deferral left after the fall, step of `total_assets` on the
/// next rise).
fn fall_after_fill(gap: u64) -> (i128, i128) {
    let s = deploy();
    let alice = s.user(1_000_000 * USDC);
    s.invest(&alice, 1_000_000 * USDC);
    s.subscribe(1_000_000 * USDC, 1_000_000 * TK);
    let bob = s.user(2_000_000 * USDC);
    s.invest(&bob, 2_000_000 * USDC);
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1004 / 1000), &T_PUSH);
    s.at(T_PUSH + 60);
    s.subscribe(2_000_000 * USDC, 2_000_000 * TK * 1000 / 1004);
    s.at(T_PUSH + 60 + gap);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 990 / 1000),
        &(T_PUSH + 60 + gap),
    );
    let d = s.partner.deferred();
    let before = s.vault.total_assets();
    s.at(T_PUSH + 2 * DAY);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 995 / 1000),
        &(T_PUSH + 2 * DAY),
    );
    (d, s.vault.total_assets() - before)
}

/// A fall voids a subscription's negative deferral even in the same ledger
/// as the fill (it compared timestamps, `last_fall > start`, and a fall at
/// the fill's own time kept it: the next rise stepped the vault by 5,691 USDC).
#[test]
fn same_ledger_fall_voids_the_negative_deferral() {
    let (d1, jump1) = fall_after_fill(1);
    let (d0, jump0) = fall_after_fill(0);
    assert_eq!(d1, 0);
    assert_eq!(d0, 0, "a fall in the fill's ledger voids the deferral");
    assert_eq!(jump0, jump1, "the next rise steps nothing either way");
}

/// (held surplus after processing, the late depositor's gain, alice's value
/// after the release).
fn deposit_after_processing(attack: bool) -> (i128, i128, i128) {
    let s = deploy();
    let alice = s.user(1_000_000 * USDC);
    s.invest(&alice, 1_000_000 * USDC);
    let whale = s.user(1_000_000 * USDC);
    s.invest(&whale, 1_000_000 * USDC);
    s.subscribe(2_000_000 * USDC, 2_000_000 * TK);
    let ws = s.vault.balance(&whale);
    s.vault.request_redeem(&ws, &whale);
    // +0.3%, fully released after a week
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &T_PUSH);
    let t1 = T_PUSH + WEEK + 10;
    s.at(t1);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &t1);
    // the partner sells enough units; USDC comes home
    let units = 998_000 * TK;
    let usdc = units * 1003 / 1000 * USDC / TK;
    s.mint.mint(&s.operator, &usdc);
    s.partner.settle_redemption(&units, &usdc);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    let mallory = s.user(1_000_000 * USDC);
    assert_eq!(s.vault.process_redeems(&5), 1);
    let held = s.vault.held_surplus();
    if attack {
        s.vault
            .deposit(&(1_000_000 * USDC), &mallory, &mallory, &mallory);
    }
    let t2 = t1 + WEEK + 10;
    s.at(t2);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &t2);
    let m = if attack {
        s.vault.preview_redeem(&s.vault.balance(&mallory)) - 1_000_000 * USDC
    } else {
        0
    };
    (held, m, s.vault.preview_redeem(&s.vault.balance(&alice)))
}

/// A deposit right after the queue is paid is priced gross of the held
/// surplus, so it buys its share of it rather than collecting it from the
/// holders who stayed (it took 1,497.75 USDC from alice on a 2M vault).
#[test]
fn deposit_after_processing_does_not_collect_the_held_surplus() {
    let (held, _, alice_alone) = deposit_after_processing(false);
    let (_, mallory_gain, alice_with) = deposit_after_processing(true);
    assert!(held > 1_000 * USDC, "the scenario holds a surplus: {held}");
    assert!(mallory_gain <= 0, "late depositor gained {mallory_gain}");
    assert!(
        alice_alone - alice_with <= 2,
        "alice lost {}",
        alice_alone - alice_with
    );
}
