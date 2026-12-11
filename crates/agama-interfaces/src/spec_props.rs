//! Local counterparts of the `value_of` Sunbeam rules (`certora/specs/adapter.rs`):
//! realistic no-overflow, floor, monotonicity, and the exact overflow threshold
//! for the deployed decimals.
extern crate std;
use proptest::prelude::*;

use super::value_of;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100_000))]

    #[test]
    fn prop_realistic_no_overflow_floor(units in 0i128..=10i128.pow(18), price in 0i128..=10i128.pow(9)) {
        let v = value_of(units, price, 6, 7, 7).unwrap();
        prop_assert!(v * 1_000_000 <= units * price && units * price < (v + 1) * 1_000_000);
    }

    #[test]
    fn prop_realistic_14dp(units in 0i128..=10i128.pow(15), price in 0i128..=10i128.pow(16)) {
        prop_assert!(value_of(units, price, 6, 14, 7).is_some());
    }

    #[test]
    fn prop_monotonic(u1 in 0i128..=i128::MAX, u2 in 0i128..=i128::MAX, p1 in 0i128..=10i128.pow(20), p2 in 0i128..=10i128.pow(20), ud in 0u32..=18, pd in 0u32..=18, ad in 0u32..=18) {
        let (u1, u2) = (u1.min(u2), u1.max(u2));
        let (p1, p2) = (p1.min(p2), p1.max(p2));
        if let Some(hi) = value_of(u2, p2, ud, pd, ad) {
            let lo = value_of(u1, p1, ud, pd, ad);
            prop_assert!(lo.is_some() && lo.unwrap() <= hi);
            // monotone in each argument separately too
            prop_assert!(value_of(u1, p2, ud, pd, ad).unwrap() <= hi);
            prop_assert!(value_of(u2, p1, ud, pd, ad).unwrap() <= hi);
        }
    }
}

/// Where the deployed configuration starts returning `None` (the adapter
/// then panics `Overflow` and `total_assets` reverts).
#[test]
fn overflow_threshold_deployed() {
    let price = 10_400_000; // 1.04 USDC at 7 dp
    let limit = i128::MAX / 10_000_000 / price; // units * price * 10^7 <= MAX
    assert!(value_of(limit, price, 6, 7, 7).is_some());
    assert!(value_of(limit + 1, price, 6, 7, 7).is_none());
    std::println!(
        "deployed value_of overflows above {limit} units = {} fund share",
        limit / 1_000_000
    );
}
