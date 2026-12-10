//! Local counterparts of the Sunbeam engine rules (`certora/specs/engine.rs`):
//! the cap test `within`, exhaustively and by proptest against the division form.
extern crate std;
use agama_interfaces::BPS;
use proptest::prelude::*;

use crate::within;

#[test]
fn within_exhaustive_small() {
    for v in 0..=200i128 {
        for total in 0..=200i128 {
            for cap in (0..=10_000u32).step_by(37).chain([10_000]) {
                // value <= cap * total / BPS, in exact rational terms
                let exact = v * BPS <= cap as i128 * total;
                assert_eq!(within(v, cap, total), exact);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(50_000))]
    #[test]
    fn prop_within(v in 0i128..=10i128.pow(30), total in 0i128..=10i128.pow(30), c1 in 0u32..=10_000, c2 in 0u32..=10_000) {
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        prop_assert_eq!(within(v, c1, total), v <= c1 as i128 * total / BPS);
        if within(v, c1, total) { prop_assert!(within(v, c2, total)); }
        prop_assert_eq!(within(v, 10_000, total), v <= total);
    }
}
