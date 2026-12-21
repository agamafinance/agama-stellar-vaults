#![cfg(test)]
extern crate std;

use agama_interfaces::{Asset, PriceData, Sep40OracleClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Events as _, Ledger},
    Address, Env,
};

use crate::{AgamaOracle, AgamaOracleClient, OracleError, HISTORY};

const ONE: i128 = 10_000_000; // 7 decimals

fn setup<'a>() -> (Env, Address, Address, AgamaOracleClient<'a>) {
    let e = Env::default();
    e.mock_all_auths();
    e.ledger().set_timestamp(1_000_000);
    let owner = Address::generate(&e);
    let usdc = Address::generate(&e);
    let id = e.register(
        AgamaOracle,
        (owner.clone(), Asset::Stellar(usdc), 7u32, 86_400u32),
    );
    let c = AgamaOracleClient::new(&e, &id);
    let reporter = Address::generate(&e);
    c.set_reporter(&reporter, &true);
    c.add_feed(&fshare(), &200, &0); // 2%, no smoothing
    open_guard(&e, &c, &fshare());
    (e, owner, reporter, c)
}

/// A reporter push as before the confirmer existed: a rise is confirmed at
/// once (the confirmer's own checks are tested in `nav_guard`).
fn rpush(c: &AgamaOracleClient, rep: &Address, asset: &Asset, price: &i128, ts: &u64) {
    c.set_price(rep, asset, price, ts);
    if c.pending_price(asset).is_some_and(|p| p.price == *price) {
        c.confirm_price(&c.confirmer().unwrap(), asset, price);
    }
}

/// Test oracles: a confirmer, sources up to a day old, no push interval.
fn open_guard(e: &Env, c: &AgamaOracleClient, asset: &Asset) {
    c.set_confirmer(&Some(Address::generate(e)));
    c.set_guard(
        asset,
        &crate::Guard {
            max_source_age: crate::MAX_SOURCE_AGE,
            min_interval: 0,
            floor_secs: crate::DEFAULT_FLOOR_SECS,
            confirm: true,
        },
    );
}

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

#[test]
fn sep40_metadata() {
    let (e, _, _, c) = setup();
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(r.decimals(), 7);
    assert_eq!(r.resolution(), 86_400);
    assert_eq!(r.assets().len(), 1);
    assert!(r.lastprice(&fshare()).is_none());
}

#[test]
fn reporter_pushes_and_sep40_reads() {
    let (e, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    rpush(&c, &rep, &fshare(), &(ONE + ONE / 100), &999_500);
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(
        r.lastprice(&fshare()),
        Some(PriceData {
            price: ONE + ONE / 100,
            timestamp: 999_500
        })
    );
    assert_eq!(
        r.price(&fshare(), &999_100),
        Some(PriceData {
            price: ONE,
            timestamp: 999_000
        })
    );
    assert!(r.price(&fshare(), &10).is_none());
    let hist = r.prices(&fshare(), &5).unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist.get(0).unwrap().timestamp, 999_500);
}

#[test]
fn timestamps_must_increase_and_not_be_in_the_future() {
    let (_, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    assert!(c.try_set_price(&rep, &fshare(), &ONE, &999_000).is_err());
    assert!(c.try_set_price(&rep, &fshare(), &ONE, &2_000_000).is_err());
}

#[test]
fn rejects_unknown_feeds_bad_prices_and_strangers() {
    let (e, _, rep, c) = setup();
    let other = Asset::Other(symbol_short!("NOPE"));
    assert!(c.try_set_price(&rep, &other, &ONE, &999_000).is_err());
    assert!(c.try_set_price(&rep, &fshare(), &0, &999_000).is_err());
    let stranger = Address::generate(&e);
    assert!(c
        .try_set_price(&stranger, &fshare(), &ONE, &999_000)
        .is_err());
    c.set_reporter(&rep, &false);
    assert!(c.try_set_price(&rep, &fshare(), &ONE, &999_000).is_err());
}

#[test]
fn history_is_a_bounded_ring() {
    let (e, _, rep, c) = setup();
    e.ledger().set_timestamp(900_100); // sources are at most a day old
    c.force_price(&fshare(), &ONE, &900_000);
    for i in 1..(HISTORY as u64 + 5) {
        rpush(&c, &rep, &fshare(), &ONE, &(900_000 + i));
    }
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(r.prices(&fshare(), &100).unwrap().len(), HISTORY);
    // the oldest records were overwritten
    assert!(r.price(&fshare(), &900_001).is_none());
    assert_eq!(
        r.lastprice(&fshare()).unwrap().timestamp,
        900_000 + HISTORY as u64 + 4
    );
}

#[test]
#[should_panic]
fn only_owner_adds_feeds() {
    let (e, _, _, c) = setup();
    e.set_auths(&[]);
    c.add_feed(&Asset::Other(symbol_short!("X")), &0, &0);
}

#[test]
fn a_reporter_cannot_open_a_feed() {
    let (_, _, rep, c) = setup();
    // An unbounded first price would become every later push's reference.
    assert!(c
        .try_set_price(&rep, &fshare(), &(1_000 * ONE), &999_000)
        .is_err());
    c.force_price(&fshare(), &ONE, &999_000);
    rpush(&c, &rep, &fshare(), &(ONE * 101 / 100), &999_001);
}

/// Pushes `price` and says whether it halted the feed (a move past the bound).
fn halts(c: &AgamaOracleClient, rep: &Address, price: i128, ts: u64) -> bool {
    rpush(c, rep, &fshare(), &price, &ts);
    c.is_halted(&fshare())
}

#[test]
fn a_move_past_the_bound_halts_the_feed_until_the_owner_prices_it() {
    // Audit case: refusing the push left the old price in force for up to
    // max_age while the market had moved, so holders could exit at it.
    let (_, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    assert!(halts(&c, &rep, ONE * 80 / 100, 999_001));
    assert!(c.lastprice(&fshare()).is_none(), "consumers stop pricing");
    assert!(
        c.price(&fshare(), &999_999).is_none(),
        "history reads stop too"
    );
    assert!(c.prices(&fshare(), &1).is_none());
    assert!(
        c.try_set_price(&rep, &fshare(), &ONE, &999_002).is_err(),
        "reporters cannot resume it"
    );
    c.force_price(&fshare(), &(ONE * 80 / 100), &999_003);
    assert_eq!(c.lastprice(&fshare()).unwrap().price, ONE * 80 / 100);
    assert!(!halts(&c, &rep, ONE * 81 / 100, 999_004));
}

#[test]
fn chained_pushes_cannot_walk_past_the_bound_within_a_window() {
    let (_, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    // +1.5% then another +1.5%: each step is inside 2%, the sum is not
    assert!(!halts(&c, &rep, ONE * 1015 / 1000, 999_001));
    assert!(halts(&c, &rep, ONE * 1030 / 1000, 999_002));
}

#[test]
fn crossing_a_window_boundary_does_not_reset_the_bound() {
    let (e, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    rpush(&c, &rep, &fshare(), &(ONE * 1015 / 1000), &999_001);
    e.ledger().set_timestamp(1_000_000 + 86_400);
    assert!(halts(&c, &rep, ONE * 1030 / 1000, 1_000_100));
}

#[test]
fn the_walk_continues_window_by_window() {
    let (e, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    rpush(&c, &rep, &fshare(), &(ONE * 1015 / 1000), &999_001);
    e.ledger().set_timestamp(1_000_000 + 86_400);
    assert!(!halts(&c, &rep, ONE * 1020 / 1000, 1_086_300));
    e.ledger().set_timestamp(1_000_000 + 2 * 86_400);
    assert!(!halts(&c, &rep, ONE * 1030 / 1000, 1_172_700));
    // a forced price is the new reference
    c.force_price(&fshare(), &(ONE * 90 / 100), &1_172_750);
    assert!(!halts(&c, &rep, ONE * 91 / 100, 1_172_790));
}

#[test]
fn a_move_across_a_window_boundary_is_bounded_once() {
    // Audit case: +2% at the end of a window, +2% one second into the next.
    let (e, _, rep, c) = setup();
    let t0 = 1_000_000u64;
    c.force_price(&fshare(), &ONE, &(t0 - 10));
    rpush(&c, &rep, &fshare(), &ONE, &t0); // opens the window at t0
    e.ledger().set_timestamp(t0 + 86_399);
    rpush(&c, &rep, &fshare(), &(ONE * 102 / 100), &(t0 + 86_399));
    e.ledger().set_timestamp(t0 + 86_401);
    assert!(halts(&c, &rep, ONE * 102 * 102 / 10_000, t0 + 86_401));
}

#[test]
fn a_zero_resolution_is_refused() {
    // Audit case: at 0 both anchors reset on every push, so the bound no
    // longer limits a walk.
    let e = Env::default();
    let owner = Address::generate(&e);
    let usdc = Address::generate(&e);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e.register(AgamaOracle, (owner, Asset::Stellar(usdc), 7u32, 0u32))
    }));
    assert!(r.is_err());
}

#[test]
fn feed_configuration_changes_are_events() {
    let (e, _, _, c) = setup();
    c.set_max_deviation(&fshare(), &50);
    let log = std::format!("{:?}", e.events().all().events());
    assert!(log.contains("feed_config_set"));
    assert_eq!(c.feed_config(&fshare()).max_deviation_bps, 50);
}

// ---------------------------------------------------------------- unlocking

const WEEK: u64 = 7 * 86_400;
const T0: u64 = 1_000_000;

/// Feed opened by the owner at `ONE` at `T0`, rises released over a week.
fn unlocking<'a>() -> (Env, Address, AgamaOracleClient<'a>) {
    let (e, _, rep, c) = setup();
    c.set_unlock_secs(&fshare(), &WEEK);
    c.force_price(&fshare(), &ONE, &T0);
    (e, rep, c)
}

/// Pushes `price` at ledger time `t`.
fn push(e: &Env, c: &AgamaOracleClient, rep: &Address, price: i128, t: u64) {
    e.ledger().set_timestamp(t);
    rpush(c, rep, &fshare(), &price, &t);
}

fn unlocked_at(e: &Env, c: &AgamaOracleClient, t: u64) -> i128 {
    e.ledger().set_timestamp(t);
    c.unlocked_price(&fshare()).unwrap().price
}

#[test]
fn a_rise_is_released_linearly_over_unlock_secs() {
    let (e, rep, c) = unlocking();
    let step = ONE / 1_000; // +0.1%, the fund share's weekly NAV step
    push(&e, &c, &rep, ONE + step, T0 + 10);
    // the raw SEP-40 reads have the step at once
    assert_eq!(c.lastprice(&fshare()).unwrap().price, ONE + step);
    // the valuation read does not
    let u = c.unlocked_price(&fshare()).unwrap();
    assert_eq!(u.price, ONE);
    assert_eq!(u.timestamp, T0 + 10, "raw timestamp: max_age still applies");
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK / 4), ONE + step / 4);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK / 2), ONE + step / 2);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK - 1), ONE + step - 1);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK), ONE + step);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + 3 * WEEK), ONE + step);
}

#[test]
fn a_fall_is_immediate() {
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 101 / 100, T0 + 10);
    let half = unlocked_at(&e, &c, T0 + 10 + WEEK / 2);
    assert_eq!(half, ONE * 1005 / 1000);
    // below what is released so far, though above the unlock's base
    push(&e, &c, &rep, ONE * 1004 / 1000, T0 + 10 + WEEK / 2);
    assert_eq!(
        c.unlocked_price(&fshare()).unwrap().price,
        ONE * 1004 / 1000
    );
    // below the original price
    push(&e, &c, &rep, ONE * 995 / 1000, T0 + 20 + WEEK / 2);
    assert_eq!(c.unlocked_price(&fshare()).unwrap().price, ONE * 995 / 1000);
    assert_eq!(unlocked_at(&e, &c, T0 + 3 * WEEK), ONE * 995 / 1000);
}

#[test]
fn unlocked_price_is_none_exactly_when_lastprice_is() {
    let (e, _, rep, c) = setup();
    c.set_unlock_secs(&fshare(), &WEEK);
    // no price yet
    assert!(c.lastprice(&fshare()).is_none());
    assert!(c.unlocked_price(&fshare()).is_none());
    // unknown feed
    let other = Asset::Other(symbol_short!("NOPE"));
    assert!(c.unlocked_price(&other).is_none());
    c.force_price(&fshare(), &ONE, &T0);
    push(&e, &c, &rep, ONE * 1005 / 1000, T0 + 10);
    // halted
    push(&e, &c, &rep, ONE * 2, T0 + 20);
    assert!(c.is_halted(&fshare()));
    assert!(c.lastprice(&fshare()).is_none());
    assert!(c.unlocked_price(&fshare()).is_none());
    // the halting push was not recorded, nor unlocked
    e.ledger().set_timestamp(T0 + 30);
    c.force_price(&fshare(), &(ONE * 1005 / 1000), &(T0 + 30));
    assert_eq!(c.lastprice(&fshare()).unwrap().price, ONE * 1005 / 1000);
    assert!(c.unlocked_price(&fshare()).unwrap().price <= ONE * 1005 / 1000);
}

#[test]
fn restore_price_undoes_a_fake_fall_at_once_on_a_halted_feed_only() {
    // fourteenth pass: a stolen reporter key pushes the price down; force_price
    // would release the way back up over a week, keeping it cheap to buy in.
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 997 / 1000, T0 + 10);
    assert_eq!(c.unlocked_price(&fshare()).unwrap().price, ONE * 997 / 1000);
    e.ledger().set_timestamp(T0 + 20);
    assert_eq!(
        c.try_restore_price(&fshare(), &ONE, &(T0 + 20)),
        Err(Ok(OracleError::NotHalted.into()))
    );
    let g = Address::generate(&e);
    c.set_guardian(&Some(g.clone()));
    c.halt(&g, &fshare());
    c.restore_price(&fshare(), &ONE, &(T0 + 20));
    assert!(!c.is_halted(&fshare()));
    assert_eq!(c.unlocked_price(&fshare()).unwrap().price, ONE);
    assert_eq!(c.lastprice(&fshare()).unwrap().price, ONE);
    // the bound is measured from the restored price again
    push(&e, &c, &rep, ONE * 1001 / 1000, T0 + 30);
    assert!(!c.is_halted(&fshare()));
}

#[test]
#[should_panic]
fn only_owner_restores_a_price() {
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 997 / 1000, T0 + 10);
    let g = Address::generate(&e);
    c.set_guardian(&Some(g.clone()));
    c.halt(&g, &fshare());
    e.ledger().set_timestamp(T0 + 20);
    e.set_auths(&[]);
    c.restore_price(&fshare(), &ONE, &(T0 + 20));
}

#[test]
fn force_price_follows_the_unlock_rules() {
    // Full-review F2: forcing a price used to release a running unlock at
    // once (the halt runbook re-forces the last price), and a forced rise
    // past the bound went in at once: both a front-runnable jump.
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 101 / 100, T0 + 10);
    e.ledger().set_timestamp(T0 + 100);
    // re-forcing the current target keeps the release running
    c.force_price(&fshare(), &(ONE * 101 / 100), &(T0 + 100));
    assert!(c.unlocked_price(&fshare()).unwrap().price < ONE * 1001 / 1000);
    // a forced rise is released over unlock_secs too
    e.ledger().set_timestamp(T0 + 200);
    c.force_price(&fshare(), &(ONE * 103 / 100), &(T0 + 200));
    assert!(c.unlocked_price(&fshare()).unwrap().price < ONE * 1001 / 1000);
    assert_eq!(unlocked_at(&e, &c, T0 + 200 + WEEK), ONE * 103 / 100);
    // a forced fall applies at once
    e.ledger().set_timestamp(T0 + 200 + WEEK + 1);
    c.force_price(&fshare(), &(ONE * 90 / 100), &(T0 + 200 + WEEK + 1));
    assert_eq!(c.unlocked_price(&fshare()).unwrap().price, ONE * 90 / 100);
}

#[test]
fn chained_pushes_during_an_unlock_never_jump() {
    let (e, rep, c) = unlocking();
    // hourly pushes: rises, unchanged refreshes, a dip, rises again
    let prices = [1001, 1002, 1002, 1002, 1001, 1003, 1003, 1004];
    let mut t = T0;
    let mut prev = ONE;
    for (i, p) in prices.iter().enumerate() {
        t += 3_600;
        let price = ONE * p / 1000;
        e.ledger().set_timestamp(t);
        let before = c.unlocked_price(&fshare()).unwrap().price;
        assert!(
            before >= prev,
            "the released price only rises between pushes"
        );
        rpush(&c, &rep, &fshare(), &price, &t);
        let after = c.unlocked_price(&fshare()).unwrap().price;
        if price >= before {
            assert_eq!(after, before, "push {i}: no jump at a rise");
        } else {
            assert_eq!(after, price, "push {i}: a fall applies at once");
        }
        assert!(after <= price, "never above the raw price");
        prev = after;
    }
    // and it reaches the last price within one unlock of the last change
    assert_eq!(unlocked_at(&e, &c, t + WEEK), ONE * 1004 / 1000);
}

#[test]
fn refreshing_an_unchanged_price_does_not_restart_the_unlock() {
    // A keeper re-pushes the same price every refresh; that must not restart
    // the unlock, or it would never complete.
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 1002 / 1000, T0 + 10);
    for k in 1..20u64 {
        push(&e, &c, &rep, ONE * 1002 / 1000, T0 + 10 + k * 3_600);
    }
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK), ONE * 1002 / 1000);
}

#[test]
fn the_bound_and_halt_work_on_raw_prices_as_before() {
    let (e, rep, c) = unlocking();
    // +1.5% then another +1.5% within the window: halts, as without
    // unlocking (the released price barely moved; the bound is on pushes)
    push(&e, &c, &rep, ONE * 1015 / 1000, T0 + 10);
    assert!(!c.is_halted(&fshare()));
    push(&e, &c, &rep, ONE * 1030 / 1000, T0 + 20);
    assert!(c.is_halted(&fshare()));
    assert!(c.try_set_price(&rep, &fshare(), &ONE, &(T0 + 30)).is_err());
    e.ledger().set_timestamp(T0 + 40);
    c.force_price(&fshare(), &(ONE * 1015 / 1000), &(T0 + 40));
    assert!(!c.is_halted(&fshare()));
    // resuming at the last price keeps its release running
    assert!(c.unlocked_price(&fshare()).unwrap().price < ONE * 1001 / 1000);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK), ONE * 1015 / 1000);
}

#[test]
fn zero_unlock_secs_is_the_raw_price() {
    let (e, _, rep, c) = setup(); // unlock_secs = 0
    c.force_price(&fshare(), &ONE, &T0);
    push(&e, &c, &rep, ONE * 1015 / 1000, T0 + 10);
    assert_eq!(c.unlocked_price(&fshare()), c.lastprice(&fshare()));
}

#[test]
fn changing_unlock_secs_continues_from_the_released_price() {
    let (e, rep, c) = unlocking();
    let t = T0 + 10;
    push(&e, &c, &rep, ONE * 1002 / 1000, t);
    e.ledger().set_timestamp(t + WEEK / 2);
    assert_eq!(
        c.unlocked_price(&fshare()).unwrap().price,
        ONE * 1001 / 1000
    );
    // twice as long from here: no jump, half the rest a week later
    c.set_unlock_secs(&fshare(), &(2 * WEEK));
    assert_eq!(
        c.unlocked_price(&fshare()).unwrap().price,
        ONE * 1001 / 1000
    );
    assert_eq!(
        unlocked_at(&e, &c, t + WEEK / 2 + WEEK),
        ONE * 10015 / 10000
    );
    // zero applies to later rises: the running release keeps its pace
    c.set_unlock_secs(&fshare(), &0);
    let log = std::format!("{:?}", e.events().all().events());
    assert!(log.contains("feed_config_set"));
    assert_eq!(
        c.unlocked_price(&fshare()).unwrap().price,
        ONE * 10015 / 10000
    );
    assert_eq!(c.feed_config(&fshare()).unlock_secs, 0);
}

#[test]
fn unlock_secs_is_owner_only_and_capped() {
    let (e, _, _, c) = setup();
    assert!(c
        .try_set_unlock_secs(&fshare(), &(crate::MAX_UNLOCK_SECS + 1))
        .is_err());
    assert!(c
        .try_add_feed(
            &Asset::Other(symbol_short!("Y")),
            &50,
            &(crate::MAX_UNLOCK_SECS + 1)
        )
        .is_err());
    c.add_feed(
        &Asset::Other(symbol_short!("Y")),
        &50,
        &crate::MAX_UNLOCK_SECS,
    );
    // each setter leaves the other field alone
    c.set_unlock_secs(&fshare(), &WEEK);
    assert_eq!(c.feed_config(&fshare()).max_deviation_bps, 200);
    c.set_max_deviation(&fshare(), &50);
    assert_eq!(c.feed_config(&fshare()).unlock_secs, WEEK);
    e.set_auths(&[]);
    assert!(c.try_set_unlock_secs(&fshare(), &0).is_err());
}

#[test]
fn the_feed_list_is_capped() {
    // Scout dynamic_storage: the list is in instance storage, read every call.
    let (e, _, _, c) = setup();
    for _ in 1..crate::MAX_FEEDS {
        c.add_feed(&Asset::Stellar(Address::generate(&e)), &0, &0);
    }
    assert_eq!(c.assets().len(), crate::MAX_FEEDS);
    assert!(c
        .try_add_feed(&Asset::Stellar(Address::generate(&e)), &0, &0)
        .is_err());
}

#[test]
fn an_absurd_push_halts_instead_of_trapping() {
    // Sunbeam/z3 counterexample: the bound check overflowed and trapped,
    // so the feed kept running instead of halting.
    let (_e, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    assert!(halts(
        &c,
        &rep,
        17_014_118_346_046_923_173_168_730_381_588_411,
        1_000_000
    ));
}

#[test]
fn noise_does_not_restart_a_running_unlock() {
    // Off-chain review: any tiny change in the relayed price restarted the
    // 7-day release, so it never finished and depositors bought below fair.
    let (e, rep, c) = unlocking();
    let step = ONE / 1_000;
    push(&e, &c, &rep, ONE + step, T0 + 10);
    // (a rise above the target, however small, restarts a full release:
    // the keeper filters moves under 1 bp; see the chained-rises test)
    // a stale read just below the target does not wipe the release
    push(&e, &c, &rep, ONE + step - 10, T0 + 10 + WEEK / 2);
    assert!(unlocked_at(&e, &c, T0 + 10 + WEEK / 2 + 1) >= ONE + step / 2);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK), ONE + step - 10);
    // a real new step mid-release still starts its own full release
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE + step, T0 + 10);
    push(&e, &c, &rep, ONE + 2 * step, T0 + 10 + WEEK / 2);
    assert!(unlocked_at(&e, &c, T0 + 10 + WEEK) < ONE + 2 * step);
    assert_eq!(
        unlocked_at(&e, &c, T0 + 10 + WEEK / 2 + WEEK),
        ONE + 2 * step
    );
}

#[test]
fn chained_small_rises_near_the_end_do_not_release_fast() {
    // Ninth pass: keeping the end time for any rise of at most 1 bp let a
    // reporter chain such rises in the last minute of a release and get
    // them out almost at once.
    let (e, rep, c) = unlocking();
    let step = ONE / 1_000;
    push(&e, &c, &rep, ONE + step, T0 + 10);
    let t = T0 + 10 + WEEK - 60;
    let mut p = ONE + step;
    for i in 0..50 {
        p += p / 10_000; // +1 bp
        push(&e, &c, &rep, p, t + i);
    }
    // an hour later almost none of the extra ~0.5% is out
    let out = unlocked_at(&e, &c, t + 3_600);
    assert!(out < ONE + step + (p - ONE - step) / 100, "{out} of {p}");
    // a week later all of it is
    assert_eq!(unlocked_at(&e, &c, t + 50 + WEEK), p);
}

#[test]
fn lowering_unlock_secs_never_speeds_up_a_running_release() {
    // Stateful fuzz F-A: set_unlock_secs(0) during a release put the locked
    // rise into valuations at once.
    let (e, rep, c) = unlocking();
    push(&e, &c, &rep, ONE * 1004 / 1000, T0 + 10);
    e.ledger().set_timestamp(T0 + 10 + WEEK / 2);
    let mid = c.unlocked_price(&fshare()).unwrap().price;
    c.set_unlock_secs(&fshare(), &0);
    assert_eq!(c.unlocked_price(&fshare()).unwrap().price, mid);
    assert_eq!(unlocked_at(&e, &c, T0 + 10 + WEEK), ONE * 1004 / 1000);
}

#[test]
fn a_fall_is_dated() {
    let (e, rep, c) = unlocking();
    assert_eq!(c.last_fall(&fshare()), 0);
    push(&e, &c, &rep, ONE * 1002 / 1000, T0 + 10);
    assert_eq!(c.last_fall(&fshare()), 0);
    push(&e, &c, &rep, ONE * 999 / 1000, T0 + 20);
    assert_eq!(c.last_fall(&fshare()), T0 + 20);
}

#[test]
fn falls_are_counted_and_a_restore_counts_as_one() {
    // Audit 2026-12-21: a deferral compared `last_fall` with its own start,
    // so a fall in the same second did not void it. A count tells them apart.
    let (e, rep, c) = unlocking();
    assert_eq!(c.fall_count(&fshare()), 0);
    push(&e, &c, &rep, ONE * 1002 / 1000, T0 + 10);
    assert_eq!(c.fall_count(&fshare()), 0);
    push(&e, &c, &rep, ONE * 999 / 1000, T0 + 20);
    assert_eq!(c.fall_count(&fshare()), 1);
    // re-pushing the same target is no fall
    push(&e, &c, &rep, ONE * 999 / 1000, T0 + 30);
    assert_eq!(c.fall_count(&fshare()), 1);
    // an owner restore replaces the release: counted, whatever its direction
    let g = Address::generate(&e);
    c.set_guardian(&Some(g.clone()));
    c.halt(&g, &fshare());
    e.ledger().set_timestamp(T0 + 40);
    c.restore_price(&fshare(), &ONE, &(T0 + 40));
    assert_eq!(c.fall_count(&fshare()), 2);
    assert_eq!(c.last_fall(&fshare()), T0 + 40);
}

// ---------------------------------------------------------------- guardian

#[test]
fn guardian_halts_and_only_force_price_resumes() {
    let (e, _, rep, c) = setup();
    c.force_price(&fshare(), &ONE, &999_000);
    let g = Address::generate(&e);
    assert!(c.try_halt(&g, &fshare()).is_err());
    c.set_guardian(&Some(g.clone()));
    assert_eq!(c.guardian(), Some(g.clone()));
    assert!(c.try_halt(&Address::generate(&e), &fshare()).is_err());
    // Unknown feed is refused.
    assert!(c
        .try_halt(&g, &Asset::Other(symbol_short!("NOPE")))
        .is_err());
    c.halt(&g, &fshare());
    c.halt(&g, &fshare()); // idempotent
    assert!(c.is_halted(&fshare()));
    let r = Sep40OracleClient::new(&e, &c.address);
    assert!(r.lastprice(&fshare()).is_none());
    // The reporter cannot resume it.
    assert!(c.try_set_price(&rep, &fshare(), &ONE, &999_600).is_err());
    assert!(c.is_halted(&fshare()));
    // The owner confirms a price.
    c.force_price(&fshare(), &ONE, &999_700);
    assert!(!c.is_halted(&fshare()));
    assert_eq!(r.lastprice(&fshare()).unwrap().price, ONE);
}
