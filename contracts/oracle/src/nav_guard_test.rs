//! NAV protection (docs/NAV_PROTECTION.md, measures 2 and 4): rises wait for
//! the confirmer, falls reach deposits only once confirmed, reporter sources
//! are dated and spaced.
extern crate std;

use agama_interfaces::{Asset, EntryPriceClient, PriceData, Sep40OracleClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    Address, Env,
};

use crate::{
    AgamaOracle, AgamaOracleClient, Guard, OracleError, DEFAULT_FLOOR_SECS, DEFAULT_MAX_SOURCE_AGE,
    DEFAULT_MIN_INTERVAL,
};

const ONE: i128 = 10_000_000;
const T0: u64 = 1_000_000;

fn fshare() -> Asset {
    Asset::Other(symbol_short!("FSHARE"))
}

struct S<'a> {
    e: Env,
    rep: Address,
    conf: Address,
    c: AgamaOracleClient<'a>,
}

impl S<'_> {
    fn at(&self, t: u64) {
        self.e.ledger().set_timestamp(t);
    }
    fn raw(&self) -> i128 {
        Sep40OracleClient::new(&self.e, &self.c.address)
            .lastprice(&fshare())
            .unwrap()
            .price
    }
    fn entry(&self) -> i128 {
        EntryPriceClient::new(&self.e, &self.c.address)
            .entry_price(&fshare())
            .unwrap()
            .price
    }
}

fn err(e: OracleError) -> Result<soroban_sdk::Error, soroban_sdk::InvokeError> {
    Ok(e.into())
}

/// Default guard (1 h sources, 5 min between pushes, 7-day floor), 2% bound.
fn setup<'a>() -> S<'a> {
    let e = Env::default();
    e.mock_all_auths();
    e.ledger().set_timestamp(T0);
    let owner = Address::generate(&e);
    let id = e.register(
        AgamaOracle,
        (
            owner,
            Asset::Stellar(Address::generate(&e)),
            7u32,
            86_400u32,
        ),
    );
    let c = AgamaOracleClient::new(&e, &id);
    let rep = Address::generate(&e);
    let conf = Address::generate(&e);
    c.set_reporter(&rep, &true);
    c.set_confirmer(&Some(conf.clone()));
    c.add_feed(&fshare(), &200, &0);
    c.force_price(&fshare(), &ONE, &(T0 - 10));
    S { e, rep, conf, c }
}

#[test]
fn defaults() {
    let s = setup();
    assert_eq!(
        s.c.guard(&fshare()),
        Guard {
            max_source_age: DEFAULT_MAX_SOURCE_AGE,
            min_interval: DEFAULT_MIN_INTERVAL,
            floor_secs: DEFAULT_FLOOR_SECS,
            confirm: true
        }
    );
    assert_eq!(s.c.confirmer(), Some(s.conf.clone()));
}

#[test]
fn a_rise_waits_for_the_confirmer() {
    let s = setup();
    let up = ONE * 1_002 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 - 5));
    // nothing moved: the stolen reporter key alone raises nothing
    assert_eq!(s.raw(), ONE);
    assert_eq!(s.entry(), ONE);
    assert_eq!(
        s.c.pending_price(&fshare()),
        Some(PriceData {
            price: up,
            timestamp: T0 - 5
        })
    );
    // only the confirmer, only the same price
    let stranger = Address::generate(&s.e);
    assert_eq!(
        s.c.try_confirm_price(&stranger, &fshare(), &up).err(),
        Some(err(OracleError::NotConfirmer))
    );
    assert_eq!(
        s.c.try_confirm_price(&s.conf, &fshare(), &(up + 1)).err(),
        Some(err(OracleError::NothingToConfirm))
    );
    s.c.confirm_price(&s.conf, &fshare(), &up);
    assert_eq!(s.raw(), up);
    assert_eq!(s.entry(), up);
    assert!(s.c.pending_price(&fshare()).is_none());
    // confirming twice does nothing more
    assert!(s.c.try_confirm_price(&s.conf, &fshare(), &up).is_err());
}

#[test]
fn a_confirmed_rise_is_still_bounded() {
    let s = setup();
    let far = ONE * 105 / 100; // +5% against a 2% bound
    s.c.set_price(&s.rep, &fshare(), &far, &(T0 - 5));
    s.c.confirm_price(&s.conf, &fshare(), &far);
    assert!(s.c.is_halted(&fshare()));
}

#[test]
fn a_stale_pending_rise_cannot_be_confirmed() {
    let s = setup();
    let up = ONE * 1_002 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 - 5));
    s.at(T0 + DEFAULT_MAX_SOURCE_AGE);
    assert_eq!(
        s.c.try_confirm_price(&s.conf, &fshare(), &up).err(),
        Some(err(OracleError::StaleSource))
    );
}

#[test]
fn a_fall_reaches_exits_at_once_and_deposits_once_confirmed() {
    let s = setup();
    let down = ONE * 995 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &down, &(T0 - 5));
    assert_eq!(s.raw(), down); // exits: at once
    assert_eq!(s.entry(), ONE); // deposits: the price before the fall
    assert_eq!(s.c.entry_floor(&fshare()).unwrap().price, ONE);
    // a second fall keeps the highest price in force
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    let lower = ONE * 990 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &lower, &(T0 + 100));
    assert_eq!(s.entry(), ONE);
    // the confirmer accepts the fall at the current price only
    assert!(s.c.try_confirm_price(&s.conf, &fshare(), &down).is_err());
    s.c.confirm_price(&s.conf, &fshare(), &lower);
    assert_eq!(s.entry(), lower);
    assert!(s.c.entry_floor(&fshare()).is_none());
}

#[test]
fn an_unconfirmed_fall_expires_for_deposits() {
    let s = setup();
    let down = ONE * 995 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &down, &(T0 - 5));
    s.at(T0 + DEFAULT_FLOOR_SECS - 1);
    assert_eq!(s.entry(), ONE);
    s.at(T0 + DEFAULT_FLOOR_SECS);
    assert_eq!(s.entry(), down);
}

#[test]
fn a_rise_back_above_the_floor_clears_it() {
    let s = setup();
    s.c.set_price(&s.rep, &fshare(), &(ONE * 995 / 1_000), &(T0 - 5));
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    let up = ONE * 1_001 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 + 100));
    s.c.confirm_price(&s.conf, &fshare(), &up);
    assert!(s.c.entry_floor(&fshare()).is_none());
    assert_eq!(s.entry(), up);
}

#[test]
fn the_owner_resets_both_sides() {
    let s = setup();
    s.c.set_price(&s.rep, &fshare(), &(ONE * 995 / 1_000), &(T0 - 5));
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 + 100));
    assert!(s.c.pending_price(&fshare()).is_some());
    s.c.force_price(&fshare(), &(ONE * 98 / 100), &(T0 + 200));
    assert!(s.c.pending_price(&fshare()).is_none());
    assert!(s.c.entry_floor(&fshare()).is_none());
    assert_eq!(s.entry(), ONE * 98 / 100);
}

#[test]
fn sources_are_dated_and_pushes_spaced() {
    let s = setup();
    // older than max_source_age, in the future, not after the last
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 - DEFAULT_MAX_SOURCE_AGE - 1))
            .err(),
        Some(err(OracleError::StaleSource))
    );
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 + 1)).err(),
        Some(err(OracleError::FutureTimestamp))
    );
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 - 10)).err(),
        Some(err(OracleError::StaleTimestamp))
    );
    // a refresh applies at once
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 - 5));
    assert_eq!(
        Sep40OracleClient::new(&s.e, &s.c.address)
            .lastprice(&fshare())
            .unwrap()
            .timestamp,
        T0 - 5
    );
    // the next push waits min_interval
    s.at(T0 + DEFAULT_MIN_INTERVAL - 1);
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 + 10)).err(),
        Some(err(OracleError::TooSoon))
    );
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 + 10));
}

#[test]
fn a_pending_rise_is_replaced_or_cleared() {
    let s = setup();
    s.c.set_price(&s.rep, &fshare(), &(ONE * 1_002 / 1_000), &(T0 - 5));
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    let up2 = ONE * 1_003 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up2, &(T0 + 100));
    assert_eq!(s.c.pending_price(&fshare()).unwrap().price, up2);
    s.at(T0 + 2 * DEFAULT_MIN_INTERVAL);
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 + 400));
    assert!(s.c.pending_price(&fshare()).is_none());
}

#[test]
fn guard_bounds_and_owner_only() {
    let s = setup();
    let bad = [
        Guard {
            max_source_age: 0,
            min_interval: 0,
            floor_secs: 0,
            confirm: true,
        },
        Guard {
            max_source_age: crate::MAX_SOURCE_AGE + 1,
            min_interval: 0,
            floor_secs: 0,
            confirm: true,
        },
        Guard {
            max_source_age: 60,
            min_interval: crate::MAX_MIN_INTERVAL + 1,
            floor_secs: 0,
            confirm: true,
        },
        Guard {
            max_source_age: 60,
            min_interval: 0,
            floor_secs: crate::MAX_FLOOR_SECS + 1,
            confirm: true,
        },
    ];
    for g in bad.iter() {
        assert_eq!(
            s.c.try_set_guard(&fshare(), g).err(),
            Some(err(OracleError::InvalidGuard))
        );
    }
    s.e.set_auths(&[]);
    assert!(s.c.try_set_confirmer(&None).is_err());
    assert!(s
        .c
        .try_set_guard(
            &fshare(),
            &Guard {
                max_source_age: 60,
                min_interval: 0,
                floor_secs: 0,
                confirm: true
            }
        )
        .is_err());
}

#[test]
fn a_halted_feed_takes_no_proposal_and_no_confirmation() {
    let s = setup();
    let up = ONE * 1_002 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 - 5));
    let g = Address::generate(&s.e);
    s.c.set_guardian(&Some(g.clone()));
    s.c.halt(&g, &fshare());
    assert!(s.c.try_confirm_price(&s.conf, &fshare(), &up).is_err());
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    assert!(s
        .c
        .try_set_price(&s.rep, &fshare(), &up, &(T0 + 100))
        .is_err());
    assert!(EntryPriceClient::new(&s.e, &s.c.address)
        .entry_price(&fshare())
        .is_none());
}

fn trusted(s: &S) {
    s.c.set_guard(
        &fshare(),
        &Guard {
            max_source_age: DEFAULT_MAX_SOURCE_AGE,
            min_interval: DEFAULT_MIN_INTERVAL,
            floor_secs: DEFAULT_FLOOR_SECS,
            confirm: false,
        },
    );
}

#[test]
fn a_trusted_feed_applies_rises_and_falls_at_once() {
    let s = setup();
    trusted(&s);
    let up = ONE * 1_002 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 - 5));
    assert_eq!(s.raw(), up);
    assert_eq!(s.entry(), up);
    assert!(s.c.pending_price(&fshare()).is_none());
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    let down = ONE * 999 / 1_000;
    s.c.set_price(&s.rep, &fshare(), &down, &(T0 + 100));
    assert_eq!(s.raw(), down);
    assert_eq!(s.entry(), down); // no floor: deposits read the fall too
    assert!(s.c.entry_floor(&fshare()).is_none());
}

#[test]
fn a_trusted_feed_keeps_the_bound_and_the_source_rules() {
    let s = setup();
    trusted(&s);
    // +5% against a 2% bound still halts
    s.c.set_price(&s.rep, &fshare(), &(ONE * 105 / 100), &(T0 - 5));
    assert!(s.c.is_halted(&fshare()));
    let s = setup();
    trusted(&s);
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 + 1)).err(),
        Some(err(OracleError::FutureTimestamp))
    );
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 - 5));
    assert_eq!(
        s.c.try_set_price(&s.rep, &fshare(), &ONE, &(T0 - 1)).err(),
        Some(err(OracleError::TooSoon))
    );
}

#[test]
fn trusting_a_feed_clears_what_waited_for_the_confirmer() {
    let s = setup();
    s.c.set_price(&s.rep, &fshare(), &(ONE * 995 / 1_000), &(T0 - 5));
    s.at(T0 + DEFAULT_MIN_INTERVAL);
    s.c.set_price(&s.rep, &fshare(), &ONE, &(T0 + 100));
    assert!(s.c.pending_price(&fshare()).is_some());
    assert!(s.c.entry_floor(&fshare()).is_some());
    trusted(&s);
    assert!(s.c.pending_price(&fshare()).is_none());
    assert!(s.c.entry_floor(&fshare()).is_none());
    assert_eq!(s.entry(), ONE * 995 / 1_000);
}

#[test]
fn feeds_are_guarded_independently() {
    let s = setup();
    let bond = Asset::Other(symbol_short!("BOND"));
    s.c.add_feed(&bond, &200, &0);
    s.c.force_price(&bond, &ONE, &(T0 - 10));
    s.c.set_guard(
        &bond,
        &Guard {
            max_source_age: DEFAULT_MAX_SOURCE_AGE,
            min_interval: DEFAULT_MIN_INTERVAL,
            floor_secs: DEFAULT_FLOOR_SECS,
            confirm: false,
        },
    );
    let up = ONE * 1_001 / 1_000;
    s.c.set_price(&s.rep, &bond, &up, &(T0 - 5));
    s.c.set_price(&s.rep, &fshare(), &up, &(T0 - 5));
    // the bond is trusted, the fund share still waits
    assert_eq!(
        Sep40OracleClient::new(&s.e, &s.c.address)
            .lastprice(&bond)
            .unwrap()
            .price,
        up
    );
    assert_eq!(s.raw(), ONE);
    assert!(s.c.pending_price(&fshare()).is_some());
}
