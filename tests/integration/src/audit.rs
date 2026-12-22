//! Regressions from the 2026-12-21 audit: value moving between holders
//! through a deposit timed after a redemption was paid, and a fall in the same
//! ledger as a subscription.

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient, SettleMode};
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
        crate::enter(&self.vault, who, a);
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
    let before = s.vault.live_valuation();
    s.at(T_PUSH + 2 * DAY);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 995 / 1000),
        &(T_PUSH + 2 * DAY),
    );
    (d, s.vault.live_valuation() - before)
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

/// A redemption settled between two others' moves: what the leaver, the late
/// depositor and the holder who stayed end with.
fn deposit_after_a_redemption(attack: bool) -> (i128, i128, i128) {
    let s = deploy();
    let alice = s.user(1_000_000 * USDC);
    s.invest(&alice, 1_000_000 * USDC);
    let whale = s.user(1_000_000 * USDC);
    s.invest(&whale, 1_000_000 * USDC);
    s.subscribe(2_000_000 * USDC, 2_000_000 * TK);
    let ws = s.vault.balance(&whale);
    s.vault.request_redeem(&ws, &whale, &whale);
    // +0.3% while the whale waits, fully released after a week
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &T_PUSH);
    let t1 = T_PUSH + WEEK + 10;
    s.at(t1);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &t1);
    // the partner sells her part; the USDC comes home
    let units = 1_000_001 * TK;
    let usdc = units * 1003 / 1000 * USDC / TK;
    s.mint.mint(&s.operator, &usdc);
    s.partner.settle_redemption(&units, &usdc);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    crate::settle(&s.vault, SettleMode::Redeem, &[(whale.clone(), ws)]);
    let paid = crate::claim_assets(&s.vault, &whale);
    let mallory = s.user(1_000_000 * USDC);
    if attack {
        crate::enter(&s.vault, &mallory, 1_000_000 * USDC);
    }
    let t2 = t1 + WEEK + 10;
    s.at(t2);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &t2);
    crate::settle(&s.vault, SettleMode::None, &[]);
    let worth = |u: &Address| s.vault.convert_to_assets(&s.vault.balance(u));
    let m = if attack {
        worth(&mallory) - 1_000_000 * USDC
    } else {
        0
    };
    (paid, m, worth(&alice))
}

/// A waiting redemption earns until it is settled and is paid the settled
/// price, so it leaves nothing behind for a deposit timed right after it (the
/// queue paid the price at request time, and such a deposit took 1,497.75
/// USDC from the holders on a 2M vault).
#[test]
fn deposit_after_a_redemption_takes_nothing_from_the_holders() {
    let (paid, _, alice_alone) = deposit_after_a_redemption(false);
    let (_, mallory_gain, alice_with) = deposit_after_a_redemption(true);
    assert!((paid - 1_003_000 * USDC).abs() <= 2, "{paid}");
    assert!(mallory_gain <= 0, "late depositor gained {mallory_gain}");
    assert!((alice_alone - 1_003_000 * USDC).abs() <= 2, "{alice_alone}");
    assert!(
        alice_alone - alice_with <= 2,
        "alice lost {}",
        alice_alone - alice_with
    );
}
