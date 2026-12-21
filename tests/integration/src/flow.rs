extern crate std;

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
    token::{StellarAssetClient, TokenClient},
    Address, Env, String,
};

const USDC: i128 = 10_000_000;
const ONE: i128 = 10_000_000;
const TK: i128 = 1_000_000;
const DAY: u64 = 86_400;

struct System<'a> {
    e: Env,
    owner: Address,
    operator: Address,
    reporter: Address,
    usdc: TokenClient<'a>,
    mint: StellarAssetClient<'a>,
    vault: AgamaVaultContractClient<'a>,
    engine: AllocationEngineClient<'a>,
    oracle: AgamaOracleClient<'a>,
    partner: PrivateCreditAdapterClient<'a>,
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

fn deploy<'a>() -> System<'a> {
    let e = Env::default();
    // The test env meters every call of a test against one budget; on the
    // network each transaction gets its own. Per-call limits are exercised
    // in the vault's unit tests.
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
            String::from_str(&e, "Agama USD"),
            String::from_str(&e, "agUSD"),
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
    oracle.add_feed(&fshare(), &500, &0);
    open_guard(&e, &oracle, &fshare());
    // A feed's first price comes from the owner; reporters follow.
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
        &symbol_short!("PARTNER"),
        &symbol_short!("LU"),
        &10_000,
    );
    engine.set_reserve_floor(&1_000);

    System {
        owner,
        operator,
        reporter,
        usdc: TokenClient::new(&e, &usdc_id),
        mint: StellarAssetClient::new(&e, &usdc_id),
        vault,
        engine,
        oracle,
        partner: PrivateCreditAdapterClient::new(&e, &partner_id),
        e,
    }
}

impl System<'_> {
    fn user(&self, usdc: i128) -> Address {
        let u = Address::generate(&self.e);
        self.mint.mint(&u, &usdc);
        u
    }
    fn at(&self, t: u64) {
        self.e.ledger().set_timestamp(t);
    }
}

#[test]
fn deposit_allocate_earn_queue_and_exit() {
    let s = deploy();

    // 1. Deposits: agUSD minted 1:1 on an empty vault.
    let alice = s.user(600 * USDC);
    let bob = s.user(400 * USDC);
    s.vault.deposit(&(600 * USDC), &alice, &alice, &alice);
    s.vault.deposit(&(400 * USDC), &bob, &bob, &bob);
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);

    // 2. Curator allocates 900 to the partner, 100 stays (floor 10%).
    s.engine.allocate(&s.partner.address, &(900 * USDC));
    assert!(s.engine.try_allocate(&s.partner.address, &1).is_err()); // floor
    assert_eq!(s.vault.liquid_assets(), 100 * USDC);
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);

    // 3. Operator bridges to the partner and books the fund share units.
    s.partner.dispatch(&(900 * USDC));
    s.partner
        .confirm_subscription(&(900 * USDC), &(900 * TK), &crate::oid(&s.partner.env));
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);

    // 4. A week passes: fund share +0.3%.
    s.at(107 * DAY);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1003 / 1000), &(107 * DAY));
    let expected = 100 * USDC + 900 * USDC * 1003 / 1000;
    assert_eq!(s.vault.total_assets(), expected);
    let alice_value = s.vault.preview_redeem(&s.vault.balance(&alice));
    assert!(alice_value > 601 * USDC);

    // 5. Alice wants out entirely: exits are queue-only.
    assert_eq!(s.vault.max_redeem(&alice), 0);
    let shares = s.vault.balance(&alice);
    s.vault.request_redeem(&shares, &alice);
    assert_eq!(s.vault.process_redeems(&5), 0); // not enough liquidity

    // 6. The partner redeems part of the position; the operator bridges the USDC
    //    back and the curator brings it home.
    let units = 600 * TK;
    let back = 600 * USDC * 1003 / 1000;
    s.mint.mint(&s.operator, &back); // USDC bridged back from Ethereum
    s.partner.settle_redemption(&units, &back);
    s.engine.deallocate(&s.partner.address, &back);

    // 7. The queue is processed and Alice claims.
    assert_eq!(s.vault.process_redeems(&5), 1);
    let owed = s.vault.claimable(&alice);
    assert!(owed > 601 * USDC && owed < 602 * USDC);
    s.vault.claim(&alice);
    assert_eq!(s.usdc.balance(&alice), owed);

    // 8. Bob's position kept its share of the yield.
    let bob_value = s.vault.preview_redeem(&s.vault.balance(&bob));
    assert!(bob_value > 400 * USDC && bob_value < 402 * USDC);
    assert_eq!(s.vault.pending_shares(), 0);
}

#[test]
fn stale_credit_price_freezes_the_vault_until_refreshed() {
    let s = deploy();
    let alice = s.user(100 * USDC);
    s.vault.deposit(&(100 * USDC), &alice, &alice, &alice);
    s.engine.allocate(&s.partner.address, &(50 * USDC));
    s.partner.dispatch(&(50 * USDC));
    s.partner
        .confirm_subscription(&(50 * USDC), &(50 * TK), &crate::oid(&s.partner.env));

    s.at(100 * DAY + 15 * DAY);
    let bob = s.user(10 * USDC);
    assert!(s.vault.try_deposit(&(10 * USDC), &bob, &bob, &bob).is_err());
    assert!(s.vault.try_total_assets().is_err());
    // SEP-56 limits never revert: they read 0 while the vault cannot value.
    assert_eq!(s.vault.max_deposit(&bob), 0);
    assert_eq!(s.vault.max_mint(&bob), 0);
    assert_eq!(s.vault.max_withdraw(&alice), 0);
    assert_eq!(s.vault.max_redeem(&alice), 0);

    s.oracle.push(&s.reporter, &fshare(), &ONE, &(115 * DAY));
    s.vault.deposit(&(10 * USDC), &bob, &bob, &bob);
    assert_eq!(s.vault.total_assets(), 110 * USDC);
}

#[test]
fn credit_write_down_hits_every_holder_pro_rata() {
    let s = deploy();
    let alice = s.user(100 * USDC);
    s.vault.deposit(&(100 * USDC), &alice, &alice, &alice);
    s.engine.allocate(&s.partner.address, &(50 * USDC));
    s.partner.dispatch(&(50 * USDC));
    s.partner
        .confirm_subscription(&(50 * USDC), &(50 * TK), &crate::oid(&s.partner.env));

    s.at(101 * DAY);
    s.oracle.force_price(&fshare(), &(ONE / 2), &(101 * DAY));
    assert_eq!(s.vault.total_assets(), 75 * USDC);
    let _ = &s.owner;
    assert_eq!(s.vault.preview_redeem(&(100 * USDC)), 75 * USDC);
}

#[test]
fn a_dust_request_holds_back_only_what_the_queue_needs() {
    // Audit case: with 0% reserve, a tiny request used to block every
    // dispatch to the partner. Now only the queue's shortfall stays idle.
    let s = deploy();
    s.engine.set_reserve_floor(&0);
    s.engine.set_adapter_cap(&s.partner.address, &10_000);
    let alice = s.user(1_000_000 * USDC);
    s.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    let mallory = s.user(2 * USDC);
    s.vault.deposit(&(2 * USDC), &mallory, &mallory, &mallory);
    s.engine.allocate(&s.partner.address, &(1_000_002 * USDC));
    assert_eq!(s.vault.liquid_assets(), 0);
    s.vault.request_redeem(&USDC, &mallory);
    assert_eq!(s.vault.process_redeems(&5), 0);
    // the whole position cannot leave, everything but the request can
    assert!(s.partner.try_dispatch(&(1_000_002 * USDC)).is_err());
    s.partner.dispatch(&(1_000_000 * USDC));
    // the curator brings back what the queue needs, and it is paid
    s.engine.deallocate(&s.partner.address, &(2 * USDC));
    assert_eq!(s.vault.process_redeems(&5), 1);
    assert_eq!(s.vault.claimable(&mallory), USDC);
}

#[test]
fn the_reserve_floor_does_not_count_usdc_owed_to_the_queue() {
    // Audit case: allocate used to count queued exits' USDC towards the floor.
    let s = deploy(); // floor 10%
    let alice = s.user(1_000 * USDC);
    s.vault.deposit(&(1_000 * USDC), &alice, &alice, &alice);
    s.vault.request_redeem(&(300 * USDC), &alice);
    // 1000 liquid, 300 owed: 700 free, the floor needs 100 of it
    assert!(s
        .engine
        .try_allocate(&s.partner.address, &(601 * USDC))
        .is_err());
    s.engine.allocate(&s.partner.address, &(600 * USDC));
    s.vault.process_redeems(&5);
    assert!(
        s.vault.liquid_assets() >= 70 * USDC,
        "floor still holds after the queue is paid"
    );
}

#[test]
fn a_loss_past_the_bound_freezes_the_vault_instead_of_paying_the_old_price() {
    // Audit case: the push was refused and the vault kept paying par for up
    // to max_age while fund share had fallen 20%.
    let s = deploy();
    s.engine.set_reserve_floor(&0);
    s.engine.set_adapter_cap(&s.partner.address, &10_000);
    let alice = s.user(1_000 * USDC);
    let bob = s.user(1_000 * USDC);
    s.vault.deposit(&(1_000 * USDC), &alice, &alice, &alice);
    s.vault.deposit(&(1_000 * USDC), &bob, &bob, &bob);
    s.vault.request_redeem(&(100 * USDC), &bob);
    s.vault.process_redeems(&5);
    s.engine.allocate(&s.partner.address, &(1_900 * USDC));
    s.partner.dispatch(&(1_900 * USDC));
    s.partner
        .confirm_subscription(&(1_900 * USDC), &(1_900 * TK), &crate::oid(&s.partner.env));
    s.at(100 * DAY + 600);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 8 / 10), &(100 * DAY + 600));
    assert!(s.oracle.is_halted(&fshare()));
    let carol = s.user(500 * USDC);
    assert!(
        s.vault
            .try_deposit(&(500 * USDC), &carol, &carol, &carol)
            .is_err(),
        "no entry at the old price"
    );
    assert!(
        s.vault.try_redeem(&USDC, &alice, &alice, &alice).is_err(),
        "no exit either"
    );
    // what was already processed stays payable
    assert_eq!(s.vault.claim(&bob), 100 * USDC);
    // the owner confirms the loss; the vault reopens at the new price
    s.at(100 * DAY + 700);
    s.oracle
        .force_price(&fshare(), &(ONE * 8 / 10), &(100 * DAY + 700));
    assert!(s.vault.try_deposit(&USDC, &carol, &carol, &carol).is_ok());
}

// ---------------------------------------------------------------- NAV step front-running

const WEEK: u64 = 7 * DAY;
/// When the attacker deposits; the keeper pushes the step one ledger later.
const T_DEPOSIT: u64 = 100 * DAY + 600;
const T_PUSH: u64 = T_DEPOSIT + 5;

/// 1M USDC from Alice, all of it in the partner units, no reserve; rises released
/// over `unlock` seconds.
fn fully_invested<'a>(unlock: u64) -> System<'a> {
    let s = deploy();
    s.oracle.set_unlock_secs(&fshare(), &unlock);
    s.engine.set_reserve_floor(&0);
    let alice = s.user(1_000_000 * USDC);
    s.vault.deposit(&(1_000_000 * USDC), &alice, &alice, &alice);
    s.engine.allocate(&s.partner.address, &(1_000_000 * USDC));
    s.partner.dispatch(&(1_000_000 * USDC));
    s.partner.confirm_subscription(
        &(1_000_000 * USDC),
        &(1_000_000 * TK),
        &crate::oid(&s.partner.env),
    );
    s
}

/// Audit PoC: deposit `d` just before the weekly +0.1% push (visible on
/// Ethereum first), queue the whole position `hold` seconds after it. Exits
/// are queue-only, so the attacker cannot cash out at once (its own deposit
/// is deployed or owed); what it can capture is the quote its request
/// records, which the queue pays at most. Returns that quote minus `d`.
fn front_run(s: &System, d: i128, hold: u64) -> i128 {
    s.at(T_DEPOSIT);
    let mallory = s.user(d);
    s.vault.deposit(&d, &mallory, &mallory, &mallory);
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1001 / 1000), &T_PUSH);
    s.at(T_PUSH + hold);
    assert_eq!(s.vault.max_withdraw(&mallory), 0);
    let shares = s.vault.balance(&mallory);
    let quote = s.vault.preview_redeem(&shares);
    let id = s.vault.request_redeem(&shares, &mallory);
    assert_eq!(s.vault.redeem_request(&id).unwrap().assets, quote);
    quote - d
}

#[test]
fn without_unlocking_a_timed_deposit_takes_half_the_step() {
    // profit = s·T·D/(T+D) = 0.1% × 1M × 1M / 2M = 500 USDC, from Alice
    let s = fully_invested(0);
    let profit = front_run(&s, 1_000_000 * USDC, 5);
    assert!(profit > 499 * USDC && profit <= 500 * USDC, "{profit}");
}

#[test]
fn unlocking_leaves_a_timed_deposit_only_what_it_held_through() {
    let full = 500 * USDC; // s·T·D/(T+D), the profit without unlocking
    for hold in [5, 3_600, DAY] {
        let s = fully_invested(WEEK);
        let profit = front_run(&s, 1_000_000 * USDC, hold);
        // at most the share of the step released while it held, as any holder
        let bound = full * hold as i128 / WEEK as i128 + 1;
        assert!(profit <= bound, "hold {hold}: profit {profit} > {bound}");
        assert!(profit >= bound - USDC, "hold {hold}: {profit} vs {bound}");
    }
}

#[test]
fn after_unlock_secs_the_full_step_is_in_the_share_price() {
    let s = fully_invested(WEEK);
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 1001 / 1000), &T_PUSH);
    assert_eq!(s.vault.total_assets(), 1_000_000 * USDC);
    s.at(T_PUSH + WEEK / 2);
    assert_eq!(s.vault.total_assets(), 1_000_500 * USDC);
    s.at(T_PUSH + WEEK);
    assert_eq!(s.vault.total_assets(), 1_001_000 * USDC);
    // the keeper refreshing the same price meanwhile changes nothing
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 1001 / 1000),
        &(T_PUSH + WEEK),
    );
    assert_eq!(s.vault.total_assets(), 1_001_000 * USDC);
}

#[test]
fn with_unlocking_a_fall_reaches_the_share_price_at_once() {
    let s = fully_invested(WEEK);
    s.at(T_PUSH);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 999 / 1000), &T_PUSH);
    assert_eq!(s.vault.total_assets(), 999_000 * USDC);
}

#[test]
fn an_adapter_holding_unbooked_usdc_cannot_be_removed() {
    // Full review F4: unbooked USDC is outside `total_value` and `available`,
    // so removing the adapter stranded it.
    let s = deploy();
    let alice = s.user(1_000 * USDC);
    s.vault.deposit(&(1_000 * USDC), &alice, &alice, &alice);
    s.engine.allocate(&s.partner.address, &(100 * USDC));
    s.vault.pause(&s.owner);
    s.partner.hold_received(&(40 * USDC));
    s.vault.unpause(&s.owner);
    assert!(s.engine.try_remove_adapter(&s.partner.address).is_err());
    // released back to idle, the removal returns everything to the vault
    s.vault.pause(&s.owner);
    s.partner.release_unbooked(&(40 * USDC));
    s.vault.unpause(&s.owner);
    let before = s.vault.total_assets();
    s.engine.remove_adapter(&s.partner.address);
    assert_eq!(s.usdc.balance(&s.partner.address), 0);
    assert_eq!(s.vault.total_assets(), before);
}

/// +`bp_tenths`/10 % pushed at `t`, released over a week.
fn rise_at(s: &System, bp_tenths: i128, t: u64) {
    s.at(t);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * (1000 + bp_tenths) / 1000),
        &t,
    );
}

#[test]
fn a_full_exit_during_an_unlock_keeps_the_adapter_value_non_negative() {
    // Tenth-pass review: the deferred gain is cash on the adapter; taking it
    // all home left the adapter at minus the deferral.
    let s = fully_invested(WEEK);
    rise_at(&s, 4, T_PUSH);
    s.at(T_PUSH + 60);
    let paid = 1_000_000 * USDC * 1004 / 1000;
    s.mint.mint(&s.operator, &paid);
    s.partner.settle_redemption(&(1_000_000 * TK), &paid);
    let d = s.partner.deferred();
    assert!(d > 3_900 * USDC);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    assert!(s.partner.total_value() >= 0);
    assert!(s.partner.available() == 0);
    // released on schedule, it can then come home
    s.at(T_PUSH + WEEK + 1);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 1004 / 1000),
        &(T_PUSH + WEEK + 1),
    );
    assert_eq!(s.partner.deferred(), 0);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    s.engine.remove_adapter(&s.partner.address);
}

#[test]
fn a_fall_after_a_subscription_reaches_the_value_at_once() {
    // Tenth-pass review: a subscription's negative deferral kept the value
    // above units × the new price after a fall, bleeding the rest over a week.
    let s = fully_invested(WEEK);
    let bob = s.user(1_000_000 * USDC);
    s.vault.deposit(&(1_000_000 * USDC), &bob, &bob, &bob);
    s.engine.allocate(&s.partner.address, &(1_000_000 * USDC));
    s.partner.dispatch(&(1_000_000 * USDC));
    rise_at(&s, 4, T_PUSH);
    s.at(T_PUSH + 60);
    let units = 1_000_000 * TK * 1000 / 1004;
    s.partner
        .confirm_subscription(&(1_000_000 * USDC), &units, &crate::oid(&s.partner.env));
    s.at(T_PUSH + DAY);
    s.oracle.push(&s.reporter, &fshare(), &ONE, &(T_PUSH + DAY));
    let fair = s.partner.units() * USDC / TK; // units × 1.000
    assert!(s.partner.total_value() <= fair + s.partner.available() + 1);
}

#[test]
fn a_rise_after_a_fall_does_not_release_a_subscription_deferral_at_once() {
    // Stateful fuzz F-C: after a fall the raw cap held the value down, and the
    // next rise lifted the cap and released the negative deferral at once.
    let s = fully_invested(WEEK);
    let bob = s.user(2_000_000 * USDC);
    s.vault.deposit(&(2_000_000 * USDC), &bob, &bob, &bob);
    s.engine.allocate(&s.partner.address, &(2_000_000 * USDC));
    s.partner.dispatch(&(2_000_000 * USDC));
    rise_at(&s, 4, T_PUSH);
    s.at(T_PUSH + 60);
    let units = 2_000_000 * TK * 1000 / 1004;
    s.partner
        .confirm_subscription(&(2_000_000 * USDC), &units, &crate::oid(&s.partner.env));
    s.at(T_PUSH + DAY);
    s.oracle
        .push(&s.reporter, &fshare(), &(ONE * 990 / 1000), &(T_PUSH + DAY));
    assert_eq!(
        s.partner.deferred(),
        0,
        "a fall voids the subscription deferral"
    );
    let before = s.vault.total_assets();
    s.at(T_PUSH + 2 * DAY);
    s.oracle.push(
        &s.reporter,
        &fshare(),
        &(ONE * 995 / 1000),
        &(T_PUSH + 2 * DAY),
    );
    let after = s.vault.total_assets();
    assert!(after - before <= USDC, "{before} -> {after}");
}

/// docs/NAV_PROTECTION.md end to end: a fall the confirmer has not accepted
/// reaches exits at once and deposits only once confirmed; a rise reaches
/// nobody until confirmed; stale prices stop trades.
#[test]
fn an_unconfirmed_fall_is_paid_by_exits_not_by_deposits() {
    let s = deploy();
    s.vault.set_limits(&agama_vault::DEFAULT_LIMITS);
    let alice = s.user(1_000 * USDC);
    s.vault.deposit(&(1_000 * USDC), &alice, &alice, &alice);
    s.engine.allocate(&s.partner.address, &(900 * USDC));
    s.partner.dispatch(&(900 * USDC));
    s.partner
        .confirm_subscription(&(900 * USDC), &(900 * TK), &crate::oid(&s.partner.env));

    // the reporter pushes -1%: exits see it at once
    s.at(100 * DAY + 600);
    s.oracle.set_price(
        &s.reporter,
        &fshare(),
        &(ONE * 99 / 100),
        &(100 * DAY + 600),
    );
    let after_fall = 100 * USDC + 900 * USDC * 99 / 100;
    assert_eq!(s.vault.total_assets(), after_fall);
    assert_eq!(
        s.vault.preview_redeem(&(100 * USDC)),
        100 * USDC * after_fall / (1_000 * USDC)
    );
    // a deposit still pays the price before the fall: no cheap shares
    assert_eq!(s.vault.preview_deposit(&(100 * USDC)), 100 * USDC);
    // once the confirmer accepts the fall, deposits get it too
    s.oracle
        .confirm_price(&s.oracle.confirmer().unwrap(), &fshare(), &(ONE * 99 / 100));
    assert_eq!(
        s.vault.preview_deposit(&(100 * USDC)),
        100 * USDC * 1_000 * USDC / after_fall
    );

    // a rise waits for the confirmer: nobody can exit at it
    s.at(100 * DAY + 1_200);
    s.oracle.set_price(
        &s.reporter,
        &fshare(),
        &(ONE * 101 / 100),
        &(100 * DAY + 1_200),
    );
    assert_eq!(s.vault.total_assets(), after_fall);

    // six hours without a push: no instant exit, no deposit
    s.at(100 * DAY + 600 + 6 * 3_600 + 1);
    assert_eq!(s.vault.max_redeem(&alice), 0);
    assert_eq!(s.vault.max_deposit(&alice), 0);
}
