extern crate std;

use agama_allocation_engine::{AllocationEngine, AllocationEngineClient};
use agama_interfaces::Asset;
use agama_oracle::testutils::{open_guard, Push};
use agama_oracle::{AgamaOracle, AgamaOracleClient};
use agama_private_credit_adapter::{
    Config as PcConfig, PrivateCreditAdapter, PrivateCreditAdapterClient,
};
use agama_vault::{AgamaVaultContract, AgamaVaultContractClient, SettleMode, State, SyncMode};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger, MockAuth, MockAuthInvoke},
    token::{StellarAssetClient, TokenClient},
    Address, Env, IntoVal, String, Val,
};

const USDC: i128 = 10_000_000;
const ONE: i128 = 10_000_000;
const TK: i128 = 1_000_000;
const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;

struct System<'a> {
    e: Env,
    owner: Address,
    manager: Address,
    settler: Address,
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
    let manager = Address::generate(&e);
    let settler = Address::generate(&e);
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
            manager.clone(),
            settler.clone(),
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
    vault.set_engine(&engine_id);
    let engine = AllocationEngineClient::new(&e, &engine_id);
    engine.register_adapter(
        &partner_id,
        &symbol_short!("PARTNER"),
        &symbol_short!("LU"),
        &10_000,
    );

    System {
        owner,
        manager,
        settler,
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
    fn now(&self) -> u64 {
        self.e.ledger().timestamp()
    }
    fn push(&self, price: i128) {
        self.oracle
            .push(&self.reporter, &fshare(), &price, &self.now());
    }
    fn holder(&self, usdc: i128) -> Address {
        let u = self.user(usdc);
        crate::enter(&self.vault, &u, usdc);
        u
    }
    /// Curator, operator and partner: `usdc` becomes fund shares at `price`.
    fn invest(&self, usdc: i128, price: i128) {
        self.engine.allocate(&self.partner.address, &usdc);
        self.partner.dispatch(&usdc);
        self.partner.confirm_subscription(
            &usdc,
            &(usdc * TK / price),
            &crate::oid(&self.partner.env),
        );
    }
    /// The partner redeems units worth `usdc` and the USDC comes home.
    fn unwind(&self, usdc: i128, price: i128) {
        let units = usdc * TK / price;
        self.mint.mint(&self.operator, &usdc);
        self.partner.settle_redemption(&units, &usdc);
        self.engine.deallocate(&self.partner.address, &usdc);
    }
    /// The valuation the keeper proposes: free USDC + units at the partner's
    /// published NAV, not the oracle's smoothed price.
    fn at_nav(&self, nav: i128) -> i128 {
        self.vault.liquid_assets()
            + self.partner.available()
            + self.partner.in_transit()
            + self.partner.units() * nav / TK
    }
    fn settle_at(&self, total: i128, mode: SettleMode, picks: &[(Address, i128)]) {
        self.vault.propose_valuation(&total);
        self.vault
            .settle(&total, &mode, &crate::picks(&self.e, picks));
    }
    fn none(&self) -> soroban_sdk::Vec<(Address, i128)> {
        crate::picks(&self.e, &[])
    }
    /// Only `who` signs, only this call.
    fn only(&self, who: &Address, f: &str, args: soroban_sdk::Vec<Val>) {
        self.e.mock_auths(&[MockAuth {
            address: who,
            invoke: &MockAuthInvoke {
                contract: &self.vault.address,
                fn_name: f,
                args,
                sub_invokes: &[],
            },
        }]);
    }
}

fn close_to(a: i128, b: i128, tolerance: i128) {
    assert!((a - b).abs() <= tolerance, "{a} vs {b}");
}

// ---------------------------------------------------------------- the cycle

#[test]
fn request_settle_invest_earn_unwind_and_claim() {
    let s = deploy();
    let keeper = Address::generate(&s.e);

    // 1. Requests join the open epoch. Nothing of them can be invested.
    let alice = s.user(600 * USDC);
    let bob = s.user(400 * USDC);
    assert_eq!(s.vault.request_deposit(&(600 * USDC), &alice, &alice), 1);
    s.vault.request_deposit(&(400 * USDC), &bob, &bob);
    assert!(s.engine.try_allocate(&s.partner.address, &1).is_err());

    // 2. Proposed and settled; the keeper delivers the shares.
    crate::settle(&s.vault, SettleMode::Deposit, &[]);
    for u in [&alice, &bob] {
        let a = s.vault.claimable_deposit_request(u);
        s.vault.deposit(&a, u, u, &keeper);
        assert_eq!(s.vault.balance(u), a);
    }
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);

    // 3. Allocated (10% floor), dispatched, booked.
    s.engine.set_reserve_floor(&1_000);
    assert!(s
        .engine
        .try_allocate(&s.partner.address, &(900 * USDC + 1))
        .is_err());
    s.invest(900 * USDC, ONE);
    assert_eq!(s.vault.live_valuation(), 1_000 * USDC);

    // 4. A week later the fund share is worth 0.3% more. The live view sees
    //    it, the settled number waits for a settlement.
    s.at(107 * DAY);
    let nav = ONE * 1_003 / 1_000;
    s.push(nav);
    let worth = 100 * USDC + 900 * USDC * 1_003 / 1_000;
    assert_eq!(s.vault.live_valuation(), worth);
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);

    // 5. Alice asks to leave, Carol asks to enter: 100 USDC is on hand.
    let shares = s.vault.balance(&alice);
    s.vault.request_redeem(&shares, &alice, &alice);
    let carol = s.user(50 * USDC);
    s.vault.request_deposit(&(50 * USDC), &carol, &carol);
    let v = s.at_nav(nav);
    s.vault.propose_valuation(&v);
    // Dave is late: next epoch
    let dave = s.user(10 * USDC);
    s.vault.request_deposit(&(10 * USDC), &dave, &dave);
    // Alice whole is refused, and refuses everything with her
    let whole = crate::picks(&s.e, &[(alice.clone(), shares)]);
    assert!(s.vault.try_settle(&v, &SettleMode::Both, &whole).is_err());
    // the deposit side settles, and what it brings pays part of her
    let part = crate::picks(&s.e, &[(alice.clone(), 149 * USDC)]);
    s.vault.settle(&v, &SettleMode::Both, &part);
    let price = |x: i128| x * worth / (1_000 * USDC);
    close_to(s.vault.max_withdraw(&alice), price(149 * USDC), 1);
    assert!(s.vault.claimable_deposit_request(&carol) > 0);
    assert_eq!(s.vault.claimable_deposit_request(&dave), 0);

    // 6. The partner redeems the rest and the USDC comes home. What Alice
    //    waits for cannot be sent out again meanwhile.
    s.at(108 * DAY);
    s.unwind(460 * USDC, nav);
    assert!(s
        .engine
        .try_allocate(&s.partner.address, &(10 * USDC))
        .is_err());
    let left = s.vault.pending_redeem_request(&alice);
    assert_eq!(left, 451 * USDC);
    s.settle_at(s.at_nav(nav), SettleMode::Both, &[(alice.clone(), left)]);

    // 7. The keeper pays her, both parts at once.
    let owed = s.vault.claimable_redeem_request(&alice);
    s.vault.redeem(&owed, &alice, &alice, &keeper);
    close_to(s.usdc.balance(&alice), price(600 * USDC), 3);
    assert_eq!(s.vault.pending_shares(), 0);
    assert!(s.vault.reserved_assets() <= 3);

    // 8. Bob kept his share of the yield, Dave entered at the new price.
    close_to(
        s.vault.convert_to_assets(&s.vault.balance(&bob)),
        price(400 * USDC),
        3,
    );
    let dave_shares = crate::claim_shares(&s.vault, &dave);
    assert!(dave_shares < 10 * USDC);
    close_to(s.vault.convert_to_assets(&dave_shares), 10 * USDC, 2);
}

/// Without the standby pool, too little USDC blocks the whole redeem epoch,
/// and never the deposits.
#[test]
fn too_little_usdc_blocks_the_redeem_side_only() {
    let s = deploy();
    s.vault.set_redeem_cherry_pick(&false);
    let alice = s.holder(1_000 * USDC);
    s.invest(950 * USDC, ONE);
    s.vault.request_redeem(&(500 * USDC), &alice, &alice);
    let bob = s.user(100 * USDC);
    s.vault.request_deposit(&(100 * USDC), &bob, &bob);
    let v = s.vault.live_valuation();
    s.vault.propose_valuation(&v);
    for mode in [SettleMode::Redeem, SettleMode::Both] {
        assert!(s.vault.try_settle(&v, &mode, &s.none()).is_err());
    }
    s.vault.settle(&v, &SettleMode::Deposit, &s.none());
    assert_eq!(s.vault.claimable_deposit_request(&bob), 100 * USDC);
    assert_eq!(s.vault.pending_redeem_request(&alice), 500 * USDC);
    s.unwind(350 * USDC, ONE);
    crate::settle(&s.vault, SettleMode::Redeem, &[]);
    assert_eq!(crate::claim_assets(&s.vault, &alice), 500 * USDC);
}

#[test]
fn a_closing_waits_for_the_last_unit_and_pays_everyone() {
    let s = deploy();
    let alice = s.holder(600 * USDC);
    let bob = s.holder(400 * USDC);
    s.invest(1_000 * USDC, ONE);
    s.vault.request_redeem(&(100 * USDC), &alice, &alice);
    s.vault.initiate_closing();
    s.unwind(900 * USDC, ONE);
    assert!(s.engine.try_allocate(&s.partner.address, &USDC).is_err());
    let v = s.vault.live_valuation();
    s.vault.propose_valuation(&v);
    assert!(s.vault.try_close(&v).is_err()); // 100 still with the partner
    s.unwind(100 * USDC, ONE);
    s.vault.close(&v);
    assert_eq!(s.vault.state(), State::Closed);
    s.vault.redeem(&(100 * USDC), &alice, &alice, &alice);
    s.vault.redeem(&(500 * USDC), &alice, &alice, &alice);
    s.vault.redeem(&(400 * USDC), &bob, &bob, &bob);
    assert_eq!(s.usdc.balance(&alice), 600 * USDC);
    assert_eq!(s.usdc.balance(&bob), 400 * USDC);
}

#[test]
fn synchronous_paths_expire_and_can_be_given_up() {
    let s = deploy();
    let alice = s.holder(1_000 * USDC);
    s.invest(500 * USDC, ONE);
    s.vault.set_sync_mode(&SyncMode::Both);
    s.vault.set_total_assets_lifespan(&DAY);
    crate::settle(&s.vault, SettleMode::None, &[]);
    let bob = s.user(100 * USDC);
    s.vault.sync_deposit(&(40 * USDC), &bob, &bob);
    // from the free USDC only
    assert!(s
        .vault
        .try_sync_redeem(&(541 * USDC), &alice, &alice, &0)
        .is_err());
    s.vault.sync_redeem(&(540 * USDC), &alice, &alice, &0);
    assert_eq!(s.vault.total_assets(), s.vault.live_valuation());
    s.at(s.now() + DAY);
    assert!(s.vault.try_sync_deposit(&USDC, &bob, &bob).is_err());
    crate::settle(&s.vault, SettleMode::None, &[]);
    s.vault.sync_deposit(&USDC, &bob, &bob);
    s.vault.set_async_only();
    assert!(s.vault.try_sync_deposit(&USDC, &bob, &bob).is_err());
    assert!(s.vault.try_set_sync_mode(&SyncMode::Both).is_err());
    // requests go on
    s.vault.request_deposit(&USDC, &bob, &bob);
    crate::settle(&s.vault, SettleMode::Deposit, &[]);
    assert_eq!(s.vault.claimable_deposit_request(&bob), USDC);
}

// ---------------------------------------------------------------- one stolen key

/// The valuation key proposes; it cannot settle, and what it proposes is held
/// to the on-chain value.
#[test]
fn a_stolen_valuation_key_moves_nothing() {
    let s = deploy();
    let alice = s.holder(1_000 * USDC);
    s.invest(900 * USDC, ONE);
    s.at(s.now() + DAY);
    s.push(ONE);
    let (manager, v) = (s.manager.clone(), 1_000 * USDC);
    for wrong in [500 * USDC, 994 * USDC, 1_006 * USDC, 5_000 * USDC] {
        s.only(&manager, "propose_valuation", (wrong,).into_val(&s.e));
        assert!(s.vault.try_propose_valuation(&wrong).is_err());
    }
    s.only(&manager, "propose_valuation", (v,).into_val(&s.e));
    s.vault.propose_valuation(&v);
    let args = (v, SettleMode::Both, s.none()).into_val(&s.e);
    s.only(&manager, "settle", args);
    assert!(s
        .vault
        .try_settle(&v, &SettleMode::Both, &s.none())
        .is_err());
    s.only(&manager, "owner_propose_valuation", (v,).into_val(&s.e));
    assert!(s.vault.try_owner_propose_valuation(&v).is_err());
    let args = (USDC, manager.clone(), 0i128).into_val(&s.e);
    s.only(&manager, "release", args);
    assert!(s.vault.try_release(&USDC, &manager, &0).is_err());
    assert_eq!(s.vault.total_assets(), 1_000 * USDC);
    assert_eq!(s.vault.convert_to_assets(&s.vault.balance(&alice)), v);
}

/// The settler settles what was proposed, or nothing: not another number, not
/// an old one, and not its own redemption ahead of a request.
#[test]
fn a_stolen_settler_key_moves_nothing() {
    let s = deploy();
    s.holder(1_000 * USDC);
    s.invest(1_000 * USDC, ONE);
    let settler = s.settler.clone();
    let settle = |total: i128| {
        let args = (total, SettleMode::Both, s.none()).into_val(&s.e);
        s.only(&settler, "settle", args);
        let r = s.vault.try_settle(&total, &SettleMode::Both, &s.none());
        s.e.mock_all_auths();
        r.is_ok()
    };
    assert!(!settle(1_000 * USDC)); // nothing proposed
    let v = 1_000 * USDC;
    s.only(&settler, "propose_valuation", (v,).into_val(&s.e));
    assert!(s.vault.try_propose_valuation(&v).is_err());
    s.e.mock_all_auths();
    s.vault.propose_valuation(&v);
    assert!(!settle(v + 1));
    assert!(!settle(v / 2));
    // kept for the day the fund falls: refused at the old price
    s.at(s.now() + DAY);
    s.push(ONE * 98 / 100);
    assert!(!settle(v));
    assert_eq!(s.vault.total_assets(), v);
}

// ---------------------------------------------------------------- valuation

/// The partner's NAV is settled, not the oracle's smoothed price: a deposit
/// made before the weekly push, or while it is released, gains nothing.
#[test]
fn a_deposit_timed_around_the_nav_step_gains_nothing() {
    let nav = ONE * 1_002 / 1_000;
    let run = |smoothed: bool| {
        let s = deploy();
        s.oracle.set_unlock_secs(&fshare(), &WEEK);
        s.engine.set_reserve_floor(&0);
        let alice = s.holder(1_000_000 * USDC);
        s.invest(1_000_000 * USDC, ONE);
        s.at(s.now() + WEEK);
        let mallory = s.user(1_000_000 * USDC);
        s.vault
            .request_deposit(&(1_000_000 * USDC), &mallory, &mallory);
        s.push(nav);
        let v = if smoothed {
            s.vault.live_valuation()
        } else {
            s.at_nav(nav)
        };
        s.settle_at(v, SettleMode::Deposit, &[]);
        crate::claim_shares(&s.vault, &mallory);
        // the rise is fully released a week later, the NAV has not moved
        s.at(s.now() + WEEK);
        s.push(nav);
        s.settle_at(s.at_nav(nav), SettleMode::None, &[]);
        let worth = |u: &Address| s.vault.convert_to_assets(&s.vault.balance(u));
        (
            worth(&mallory) - 1_000_000 * USDC,
            worth(&alice) - 1_000_000 * USDC,
        )
    };
    let (mallory, alice) = run(false);
    assert!(mallory <= 0 && mallory > -10, "{mallory}");
    close_to(alice, 2_000 * USDC, 10);
    // what settling the smoothed price would have cost alice
    let (mallory, _) = run(true);
    assert!(mallory > 900 * USDC, "{mallory}");
}

#[test]
fn a_stale_credit_price_stops_valuations_not_claims_nor_requests() {
    let s = deploy();
    let alice = s.holder(100 * USDC);
    s.vault.request_redeem(&(10 * USDC), &alice, &alice);
    crate::settle(&s.vault, SettleMode::Redeem, &[(alice.clone(), 10 * USDC)]);
    s.invest(50 * USDC, ONE);
    s.at(115 * DAY);
    assert!(s.vault.try_live_valuation().is_err());
    assert!(s.vault.try_propose_valuation(&(90 * USDC)).is_err());
    assert_eq!(s.vault.total_assets(), 90 * USDC);
    assert_eq!(crate::claim_assets(&s.vault, &alice), 10 * USDC);
    let bob = s.user(10 * USDC);
    s.vault.request_deposit(&(10 * USDC), &bob, &bob);
    s.push(ONE);
    crate::settle(&s.vault, SettleMode::Deposit, &[]);
    assert_eq!(s.vault.total_assets(), 100 * USDC);
}

#[test]
fn a_loss_past_the_bounds_needs_the_owner_twice() {
    let s = deploy();
    let alice = s.holder(1_000 * USDC);
    let bob = s.holder(1_000 * USDC);
    s.vault.request_redeem(&(100 * USDC), &bob, &bob);
    crate::settle(&s.vault, SettleMode::Redeem, &[(bob.clone(), 100 * USDC)]);
    s.invest(1_900 * USDC, ONE);
    s.vault.request_redeem(&(100 * USDC), &alice, &alice);
    s.at(101 * DAY);
    s.push(ONE * 8 / 10);
    // the feed halts: no valuation at all, at the old price or the new one
    assert!(s.oracle.is_halted(&fshare()));
    assert!(s.vault.try_propose_valuation(&(1_900 * USDC)).is_err());
    assert!(s.vault.try_propose_valuation(&(1_520 * USDC)).is_err());
    // what was settled stays payable
    assert_eq!(crate::claim_assets(&s.vault, &bob), 100 * USDC);
    // the owner confirms the price, then the loss: every holder takes it
    s.at(101 * DAY + 100);
    s.oracle.force_price(&fshare(), &(ONE * 8 / 10), &s.now());
    assert!(s.vault.try_propose_valuation(&(1_520 * USDC)).is_err());
    s.vault.owner_propose_valuation(&(1_520 * USDC));
    s.vault
        .settle(&(1_520 * USDC), &SettleMode::None, &s.none());
    s.unwind(80 * USDC, ONE * 8 / 10);
    crate::settle(&s.vault, SettleMode::Redeem, &[(alice.clone(), 100 * USDC)]);
    close_to(crate::claim_assets(&s.vault, &alice), 80 * USDC, 1);
}

/// A stolen reporter key pushes a false fall inside the oracle's bound:
/// nobody can enter at it.
#[test]
fn a_false_fall_is_not_settled() {
    let s = deploy();
    s.holder(1_000 * USDC);
    s.invest(1_000 * USDC, ONE);
    s.at(101 * DAY);
    s.push(ONE * 99 / 100);
    let v = s.vault.live_valuation();
    assert_eq!(v, 990 * USDC);
    // at the false price: too fast for the guardrails; at the true one: too
    // far from the oracle. Everything waits for the owner.
    assert!(s.vault.try_propose_valuation(&v).is_err());
    assert!(s.vault.try_propose_valuation(&(1_000 * USDC)).is_err());
}

#[test]
fn a_rise_is_released_in_the_live_valuation_and_a_fall_applies_at_once() {
    let s = deploy();
    s.oracle.set_unlock_secs(&fshare(), &WEEK);
    s.engine.set_reserve_floor(&0);
    s.holder(1_000_000 * USDC);
    s.invest(1_000_000 * USDC, ONE);
    let t = s.now() + 605;
    s.at(t);
    s.push(ONE * 1_001 / 1_000);
    assert_eq!(s.vault.live_valuation(), 1_000_000 * USDC);
    s.at(t + WEEK / 2);
    assert_eq!(s.vault.live_valuation(), 1_000_500 * USDC);
    s.at(t + WEEK);
    assert_eq!(s.vault.live_valuation(), 1_001_000 * USDC);
    s.push(ONE * 999 / 1_000);
    assert_eq!(s.vault.live_valuation(), 999_000 * USDC);
}

// ---------------------------------------------------------------- liquidity

#[test]
fn a_small_request_holds_back_only_what_it_needs() {
    // Audit case: with 0% reserve, a tiny request used to block every
    // dispatch to the partner. Now only what the requests need stays idle.
    let s = deploy();
    s.engine.set_reserve_floor(&0);
    s.holder(1_000_000 * USDC);
    let mallory = s.holder(2 * USDC);
    s.engine.allocate(&s.partner.address, &(1_000_002 * USDC));
    s.vault.request_redeem(&USDC, &mallory, &mallory);
    assert!(s.partner.try_dispatch(&(1_000_002 * USDC)).is_err());
    s.partner.dispatch(&(1_000_000 * USDC));
    s.engine.deallocate(&s.partner.address, &(2 * USDC));
    crate::settle(&s.vault, SettleMode::Redeem, &[(mallory.clone(), USDC)]);
    assert_eq!(crate::claim_assets(&s.vault, &mallory), USDC);
}

#[test]
fn the_reserve_floor_does_not_count_usdc_owed_to_requests() {
    // Audit case: allocate used to count requested exits' USDC as reserve.
    let s = deploy();
    s.engine.set_reserve_floor(&1_000);
    let alice = s.holder(1_000 * USDC);
    s.vault.request_redeem(&(300 * USDC), &alice, &alice);
    // 1000 liquid, 300 owed: 700 free, the floor needs 100 of it
    assert!(s
        .engine
        .try_allocate(&s.partner.address, &(601 * USDC))
        .is_err());
    s.engine.allocate(&s.partner.address, &(600 * USDC));
    crate::settle(&s.vault, SettleMode::Redeem, &[(alice.clone(), 300 * USDC)]);
    assert!(s.vault.liquid_assets() >= 70 * USDC);
}

// ---------------------------------------------------------------- adapter cases

#[test]
fn an_adapter_holding_unbooked_usdc_cannot_be_removed() {
    // Full review F4: unbooked USDC is outside `total_value` and `available`,
    // so removing the adapter stranded it.
    let s = deploy();
    s.holder(1_000 * USDC);
    s.engine.allocate(&s.partner.address, &(100 * USDC));
    s.vault.pause(&s.owner);
    s.partner.hold_received(&(40 * USDC));
    s.vault.unpause(&s.owner);
    assert!(s.engine.try_remove_adapter(&s.partner.address).is_err());
    // released back to idle, the removal returns everything to the vault
    s.vault.pause(&s.owner);
    s.partner.release_unbooked(&(40 * USDC));
    s.vault.unpause(&s.owner);
    let before = s.vault.live_valuation();
    s.engine.remove_adapter(&s.partner.address);
    assert_eq!(s.usdc.balance(&s.partner.address), 0);
    assert_eq!(s.vault.live_valuation(), before);
}

/// 1M USDC invested, rises released over a week.
fn fully_invested<'a>() -> System<'a> {
    let s = deploy();
    s.oracle.set_unlock_secs(&fshare(), &WEEK);
    s.engine.set_reserve_floor(&0);
    s.holder(1_000_000 * USDC);
    s.invest(1_000_000 * USDC, ONE);
    s
}

const T_PUSH: u64 = 100 * DAY + 605;

#[test]
fn a_full_exit_during_an_unlock_keeps_the_adapter_value_non_negative() {
    // Tenth-pass review: the deferred gain is cash on the adapter; taking it
    // all home left the adapter at minus the deferral.
    let s = fully_invested();
    s.at(T_PUSH);
    s.push(ONE * 1_004 / 1_000);
    s.at(T_PUSH + 60);
    let paid = 1_000_000 * USDC * 1_004 / 1_000;
    s.mint.mint(&s.operator, &paid);
    s.partner.settle_redemption(&(1_000_000 * TK), &paid);
    assert!(s.partner.deferred() > 3_900 * USDC);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    assert!(s.partner.total_value() >= 0);
    assert!(s.partner.available() == 0);
    // released on schedule, it can then come home
    s.at(T_PUSH + WEEK + 1);
    s.push(ONE * 1_004 / 1_000);
    assert_eq!(s.partner.deferred(), 0);
    s.engine
        .deallocate(&s.partner.address, &s.partner.available());
    s.engine.remove_adapter(&s.partner.address);
}

#[test]
fn a_fall_after_a_subscription_reaches_the_value_at_once() {
    // Tenth-pass review: a subscription's negative deferral kept the value
    // above units x the new price after a fall, bleeding the rest over a week.
    let s = fully_invested();
    s.holder(1_000_000 * USDC);
    s.engine.allocate(&s.partner.address, &(1_000_000 * USDC));
    s.partner.dispatch(&(1_000_000 * USDC));
    s.at(T_PUSH);
    s.push(ONE * 1_004 / 1_000);
    s.at(T_PUSH + 60);
    let units = 1_000_000 * TK * 1_000 / 1_004;
    s.partner
        .confirm_subscription(&(1_000_000 * USDC), &units, &crate::oid(&s.partner.env));
    s.at(T_PUSH + DAY);
    s.push(ONE);
    let fair = s.partner.units() * USDC / TK; // units x 1.000
    assert!(s.partner.total_value() <= fair + s.partner.available() + 1);
}

#[test]
fn a_rise_after_a_fall_does_not_release_a_subscription_deferral_at_once() {
    // Stateful fuzz F-C: after a fall the raw cap held the value down, and the
    // next rise lifted the cap and released the negative deferral at once.
    let s = fully_invested();
    s.holder(2_000_000 * USDC);
    s.engine.allocate(&s.partner.address, &(2_000_000 * USDC));
    s.partner.dispatch(&(2_000_000 * USDC));
    s.at(T_PUSH);
    s.push(ONE * 1_004 / 1_000);
    s.at(T_PUSH + 60);
    let units = 2_000_000 * TK * 1_000 / 1_004;
    s.partner
        .confirm_subscription(&(2_000_000 * USDC), &units, &crate::oid(&s.partner.env));
    s.at(T_PUSH + DAY);
    s.push(ONE * 990 / 1_000);
    assert_eq!(s.partner.deferred(), 0);
    let before = s.vault.live_valuation();
    s.at(T_PUSH + 2 * DAY);
    s.push(ONE * 995 / 1_000);
    let after = s.vault.live_valuation();
    assert!(after - before <= USDC, "{before} -> {after}");
}
