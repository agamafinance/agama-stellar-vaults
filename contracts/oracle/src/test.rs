#![cfg(test)]
extern crate std;

use agama_interfaces::{Asset, PriceData, Sep40OracleClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Events as _, Ledger},
    Address, Env,
};

use crate::{AgamaOracle, AgamaOracleClient, HISTORY};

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
    c.add_feed(&tkusd(), &200); // 2%
    (e, owner, reporter, c)
}

fn tkusd() -> Asset {
    Asset::Other(symbol_short!("TKUSD"))
}

#[test]
fn sep40_metadata() {
    let (e, _, _, c) = setup();
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(r.decimals(), 7);
    assert_eq!(r.resolution(), 86_400);
    assert_eq!(r.assets().len(), 1);
    assert!(r.lastprice(&tkusd()).is_none());
}

#[test]
fn reporter_pushes_and_sep40_reads() {
    let (e, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    c.set_price(&rep, &tkusd(), &(ONE + ONE / 100), &999_500);
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(
        r.lastprice(&tkusd()),
        Some(PriceData {
            price: ONE + ONE / 100,
            timestamp: 999_500
        })
    );
    assert_eq!(
        r.price(&tkusd(), &999_100),
        Some(PriceData {
            price: ONE,
            timestamp: 999_000
        })
    );
    assert!(r.price(&tkusd(), &10).is_none());
    let hist = r.prices(&tkusd(), &5).unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist.get(0).unwrap().timestamp, 999_500);
}

#[test]
fn timestamps_must_increase_and_not_be_in_the_future() {
    let (_, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    assert!(c.try_set_price(&rep, &tkusd(), &ONE, &999_000).is_err());
    assert!(c.try_set_price(&rep, &tkusd(), &ONE, &2_000_000).is_err());
}

#[test]
fn rejects_unknown_feeds_bad_prices_and_strangers() {
    let (e, _, rep, c) = setup();
    let other = Asset::Other(symbol_short!("NOPE"));
    assert!(c.try_set_price(&rep, &other, &ONE, &999_000).is_err());
    assert!(c.try_set_price(&rep, &tkusd(), &0, &999_000).is_err());
    let stranger = Address::generate(&e);
    assert!(c
        .try_set_price(&stranger, &tkusd(), &ONE, &999_000)
        .is_err());
    c.set_reporter(&rep, &false);
    assert!(c.try_set_price(&rep, &tkusd(), &ONE, &999_000).is_err());
}

#[test]
fn history_is_a_bounded_ring() {
    let (e, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &900_000);
    for i in 1..(HISTORY as u64 + 5) {
        c.set_price(&rep, &tkusd(), &ONE, &(900_000 + i));
    }
    let r = Sep40OracleClient::new(&e, &c.address);
    assert_eq!(r.prices(&tkusd(), &100).unwrap().len(), HISTORY);
    // the oldest records were overwritten
    assert!(r.price(&tkusd(), &900_001).is_none());
    assert_eq!(
        r.lastprice(&tkusd()).unwrap().timestamp,
        900_000 + HISTORY as u64 + 4
    );
}

#[test]
#[should_panic]
fn only_owner_adds_feeds() {
    let (e, _, _, c) = setup();
    e.set_auths(&[]);
    c.add_feed(&Asset::Other(symbol_short!("X")), &0);
}

#[test]
fn a_reporter_cannot_open_a_feed() {
    let (_, _, rep, c) = setup();
    // An unbounded first price would become every later push's reference.
    assert!(c
        .try_set_price(&rep, &tkusd(), &(1_000 * ONE), &999_000)
        .is_err());
    c.force_price(&tkusd(), &ONE, &999_000);
    c.set_price(&rep, &tkusd(), &(ONE * 101 / 100), &999_001);
}

/// Pushes `price` and says whether it halted the feed (a move past the bound).
fn halts(c: &AgamaOracleClient, rep: &Address, price: i128, ts: u64) -> bool {
    c.set_price(rep, &tkusd(), &price, &ts);
    c.is_halted(&tkusd())
}

#[test]
fn a_move_past_the_bound_halts_the_feed_until_the_owner_prices_it() {
    // Audit case: refusing the push left the old price in force for up to
    // max_age while the market had moved, so holders could exit at it.
    let (_, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    assert!(halts(&c, &rep, ONE * 80 / 100, 999_001));
    assert!(c.lastprice(&tkusd()).is_none(), "consumers stop pricing");
    assert!(
        c.price(&tkusd(), &999_999).is_none(),
        "history reads stop too"
    );
    assert!(c.prices(&tkusd(), &1).is_none());
    assert!(
        c.try_set_price(&rep, &tkusd(), &ONE, &999_002).is_err(),
        "reporters cannot resume it"
    );
    c.force_price(&tkusd(), &(ONE * 80 / 100), &999_003);
    assert_eq!(c.lastprice(&tkusd()).unwrap().price, ONE * 80 / 100);
    assert!(!halts(&c, &rep, ONE * 81 / 100, 999_004));
}

#[test]
fn chained_pushes_cannot_walk_past_the_bound_within_a_window() {
    let (_, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    // +1.5% then another +1.5%: each step is inside 2%, the sum is not
    assert!(!halts(&c, &rep, ONE * 1015 / 1000, 999_001));
    assert!(halts(&c, &rep, ONE * 1030 / 1000, 999_002));
}

#[test]
fn crossing_a_window_boundary_does_not_reset_the_bound() {
    let (e, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    c.set_price(&rep, &tkusd(), &(ONE * 1015 / 1000), &999_001);
    e.ledger().set_timestamp(1_000_000 + 86_400);
    assert!(halts(&c, &rep, ONE * 1030 / 1000, 1_000_100));
}

#[test]
fn the_walk_continues_window_by_window() {
    let (e, _, rep, c) = setup();
    c.force_price(&tkusd(), &ONE, &999_000);
    c.set_price(&rep, &tkusd(), &(ONE * 1015 / 1000), &999_001);
    e.ledger().set_timestamp(1_000_000 + 86_400);
    assert!(!halts(&c, &rep, ONE * 1020 / 1000, 1_000_100));
    e.ledger().set_timestamp(1_000_000 + 2 * 86_400);
    assert!(!halts(&c, &rep, ONE * 1030 / 1000, 1_000_150));
    // a forced price is the new reference
    c.force_price(&tkusd(), &(ONE * 90 / 100), &1_000_200);
    assert!(!halts(&c, &rep, ONE * 91 / 100, 1_000_300));
}

#[test]
fn a_move_across_a_window_boundary_is_bounded_once() {
    // Audit case: +2% at the end of a window, +2% one second into the next.
    let (e, _, rep, c) = setup();
    let t0 = 1_000_000u64;
    c.force_price(&tkusd(), &ONE, &(t0 - 10));
    c.set_price(&rep, &tkusd(), &ONE, &t0); // opens the window at t0
    e.ledger().set_timestamp(t0 + 86_399);
    c.set_price(&rep, &tkusd(), &(ONE * 102 / 100), &(t0 + 86_399));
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
    c.set_max_deviation(&tkusd(), &50);
    let log = std::format!("{:?}", e.events().all().events());
    assert!(log.contains("feed_config_set"));
    assert_eq!(c.feed_config(&tkusd()).max_deviation_bps, 50);
}
