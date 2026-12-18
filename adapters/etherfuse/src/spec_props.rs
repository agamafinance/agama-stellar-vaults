//! Random sequences of purchases, sales, cancellations, clawbacks, withdrawals,
//! cap changes and price moves on the real adapter and oracle, with the
//! valuation, the transit cap and the loss budget checked after every step
//! (the private-credit adapter's fuzzer, for the Etherfuse adapter). A child
//! of `test`, to share its setup.

use proptest::prelude::*;
use soroban_sdk::testutils::EnvTestConfig;

use super::*;
use crate::{BPS, LOSS_WINDOW_SECS, MAX_LOSS_BUDGET_BPS};
use agama_interfaces::value_of;

fn price(s: &S) -> i128 {
    s.oracle.lastprice(&s.feed).unwrap().price
}

/// Oracle value of `bonds` (7 dp) at a 14 dp price, in 7 dp USDC.
fn worth(s: &S, bonds: i128) -> i128 {
    value_of(bonds, price(s), 7, 14, 7).unwrap()
}

/// `total_value` restated, and the booked bonds never above the balance.
fn check_value(s: &S) {
    let booked = s.a.bonds();
    assert!(booked >= 0 && booked <= s.bond.balance(&s.a.address));
    assert!(s.a.usdc_in_transit() >= 0 && s.a.bonds_in_transit() >= 0);
    assert_eq!(s.a.available(), s.usdc.balance(&s.a.address));
    assert_eq!(
        s.a.total_value(),
        s.usdc.balance(&s.a.address)
            + s.a.usdc_in_transit()
            + worth(s, booked + s.a.bonds_in_transit())
    );
}

fn transit_value(s: &S) -> i128 {
    s.a.usdc_in_transit() + worth(s, s.a.bonds_in_transit())
}

#[derive(Clone, Debug)]
enum Op {
    /// Dispatch `pct`% of idle, deliver bonds worth `off` bps more (less, if
    /// negative) than paid; on a refusal the operator returns the USDC.
    Buy(u8, i128),
    /// Send `pct`% of the bonds for sale, settle `off` bps under fair; on a
    /// refusal the operator returns the bonds.
    Sell(u8, i128),
    /// The issuer claws back `pct`% of the adapter's bonds.
    Clawback(u8),
    /// Engine withdraws `pct`% of idle; one stroop more than idle must fail.
    Withdraw(u8),
    /// Owner sets the transit cap to `usdc`.
    Cap(i128),
    /// Time passes and the price moves `mv` bps.
    Tick(u64, i128),
}

fn op() -> impl Strategy<Value = Op> {
    let pct = 1u8..=100;
    let off = -150i128..=150;
    prop_oneof![
        4 => (pct.clone(), off.clone()).prop_map(|(p, o)| Op::Buy(p, o)),
        3 => (pct.clone(), off).prop_map(|(p, o)| Op::Sell(p, o)),
        1 => pct.clone().prop_map(Op::Clawback),
        1 => pct.prop_map(Op::Withdraw),
        1 => (0i128..20_000).prop_map(|u| Op::Cap(u * USDC)),
        3 => (0u64..3 * DAY, -100i128..=100).prop_map(|(t, m)| Op::Tick(t, m)),
    ]
}

struct Model {
    /// Window start and the deviation charged in it, as last seen.
    window: (u64, i128),
    /// The largest value seen at a fill in the current and previous windows.
    max_value: i128,
    prev_max: i128,
}

impl Model {
    /// One fill of `usdc` against `bonds`, checking the fill contract: a fill
    /// outside the slippage band is refused; an accepted one is charged its
    /// full deviation (gains included) and keeps the window within budget.
    fn fill(&mut self, s: &S, usdc: i128, bonds: i128, f: impl FnOnce() -> bool) -> bool {
        let fair = worth(s, bonds);
        let dev = (usdc - fair).abs();
        let outside = dev * BPS > fair * 100; // max_slippage_bps = 100 in setup
        let value = s.a.total_value();
        let (start0, _) = s.a.loss_window();
        if start0 != self.window.0 && self.window.1 > 0 {
            // a new window: the old one's values carry, once
            self.prev_max = self.max_value;
            self.max_value = 0;
            self.window = (start0, 0);
        }
        let ok = f();
        if outside {
            assert!(!ok, "fill {dev} past the band accepted");
            return ok;
        }
        let (start, used) = s.a.loss_window();
        if ok {
            self.max_value = self.max_value.max(value);
            if start == start0 {
                let before = if start == self.window.0 {
                    self.window.1
                } else {
                    0
                };
                assert_eq!(used, before + dev, "deviation not charged in full");
            }
            let budget = self.max_value.max(self.prev_max) * s.a.loss_budget_bps() as i128 / BPS;
            assert!(used <= budget, "window {used} past budget {budget}");
        } else {
            // only the budget refuses a fill inside the band
            assert!(dev > 0, "a fair fill refused");
        }
        self.window = (start, used);
        ok
    }

    fn apply(&mut self, s: &S, op: &Op) {
        let me = &s.a.address;
        match *op {
            Op::Buy(pct, off) => {
                let usdc = s.usdc.balance(me) * pct as i128 / 100;
                if usdc == 0 {
                    return;
                }
                let cap = s.a.max_transit();
                let before = transit_value(s);
                let sent = s.a.try_dispatch(&usdc).is_ok();
                if !sent {
                    assert!(before + usdc > cap, "dispatch within the cap refused");
                    return;
                }
                assert!(transit_value(s) <= cap);
                let bonds = bonds_for(usdc * (BPS + off) / BPS, price(s));
                if bonds <= 0 {
                    s.a.cancel_transit(&usdc);
                    return;
                }
                s.mint_bond.mint(&s.operator, &bonds);
                let ok = self.fill(s, usdc, bonds, || {
                    s.a.try_confirm_purchase(&usdc, &bonds).is_ok()
                });
                if !ok {
                    s.a.cancel_transit(&usdc);
                    s.bond.burn(&s.operator, &bonds);
                }
            }
            Op::Sell(pct, off) => {
                let bonds = s.a.bonds() * pct as i128 / 100;
                if bonds == 0 {
                    return;
                }
                let cap = s.a.max_transit();
                let sent = s.a.try_dispatch_bonds(&bonds).is_ok();
                if !sent {
                    assert!(s.a.usdc_in_transit() + worth(s, s.a.bonds_in_transit() + bonds) > cap);
                    return;
                }
                assert!(transit_value(s) <= cap);
                let usdc = worth(s, bonds) * (BPS - off) / BPS;
                if usdc <= 0 {
                    s.a.cancel_sale(&bonds);
                    return;
                }
                s.mint_usdc.mint(&s.operator, &usdc);
                let ok = self.fill(s, usdc, bonds, || {
                    s.a.try_settle_sale(&bonds, &usdc).is_ok()
                });
                if !ok {
                    s.a.cancel_sale(&bonds);
                }
            }
            Op::Clawback(pct) => {
                let b = s.bond.balance(me) * pct as i128 / 100;
                if b > 0 {
                    s.mint_bond.clawback(me, &b);
                }
            }
            Op::Withdraw(pct) => {
                let idle = s.usdc.balance(me);
                assert!(s.a.try_withdraw(&(idle + 1), &s.engine).is_err());
                let amount = idle * pct as i128 / 100;
                if amount > 0 {
                    s.a.withdraw(&amount, &s.engine);
                }
            }
            Op::Cap(usdc) => s.a.set_max_transit(&usdc),
            Op::Tick(dt, mv) => {
                let now = s.e.ledger().timestamp() + dt;
                s.e.ledger().set_timestamp(now);
                let p = (price(s) * (BPS + mv) / BPS).max(1);
                s.oracle.force_price(&s.feed, &p, &now);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// After every step: the value is idle + in transit + bonds at the oracle
    /// price, the operator never holds more than the cap after a dispatch,
    /// fills outside the band are refused and the accepted ones charge their
    /// whole deviation within the budget.
    #[test]
    fn prop_value_cap_and_loss_budget(
        budget in 1u32..=MAX_LOSS_BUDGET_BPS,
        ops in proptest::collection::vec(op(), 1..40),
    ) {
        let mut s = setup();
        s.e.set_config(EnvTestConfig { capture_snapshot_at_drop: false });
        s.e.cost_estimate().budget().reset_unlimited();
        s.a.set_loss_budget(&budget);
        s.fund(10_000 * USDC);
        let mut m = Model { window: s.a.loss_window(), max_value: 0, prev_max: 0 };
        check_value(&s);
        for op in &ops {
            m.apply(&s, op);
            check_value(&s);
        }
        // windows: one never outlives twice its length without a fill
        let (start, _) = s.a.loss_window();
        prop_assert!(s.e.ledger().timestamp() < start + 2 * LOSS_WINDOW_SECS || s.a.loss_window().1 == 0);
    }
}
