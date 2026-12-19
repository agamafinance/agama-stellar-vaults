//! Helpers for tests of contracts that read this oracle, written before
//! reporters' rises needed a confirmer: `push` confirms a rise at once (the
//! confirmer's own rules are tested in `nav_guard_test`).
extern crate std;

use agama_interfaces::Asset;
use soroban_sdk::{testutils::Address as _, Address, Env};

use crate::{AgamaOracleClient, Guard, DEFAULT_FLOOR_SECS, MAX_SOURCE_AGE};

pub trait Push {
    /// `set_price`, then the confirmer confirms the rise if one is pending.
    fn push(&self, reporter: &Address, asset: &Asset, price: &i128, timestamp: &u64);
}

impl Push for AgamaOracleClient<'_> {
    fn push(&self, reporter: &Address, asset: &Asset, price: &i128, timestamp: &u64) {
        self.set_price(reporter, asset, price, timestamp);
        if self.pending_price(asset).is_some_and(|p| p.price == *price) {
            self.confirm_price(&self.confirmer().unwrap(), asset, price);
        }
    }
}

/// A confirmer, sources up to a day old, no interval between pushes.
pub fn open_guard(e: &Env, oracle: &AgamaOracleClient, asset: &Asset) {
    if oracle.confirmer().is_none() {
        oracle.set_confirmer(&Some(Address::generate(e)));
    }
    oracle.set_guard(
        asset,
        &Guard {
            max_source_age: MAX_SOURCE_AGE,
            min_interval: 0,
            floor_secs: DEFAULT_FLOOR_SECS,
            confirm: true,
        },
    );
}
