//! Local counterparts of the Sunbeam adapter rules (`certora/specs/adapter.rs`):
//! random sequences of fills, CCTP receipts, holds, bookings and price moves
//! on the real adapter and oracle, with the unbooked bucket and the loss
//! budget checked after every step. A child of `test`, to share its setup.

use proptest::prelude::*;
use soroban_sdk::testutils::EnvTestConfig;

use super::*;
use crate::{AdapterError, BPS, LOSS_WINDOW_SECS, MAX_LOSS_BUDGET_BPS};

/// `total_value` restated: idle (balance minus unbooked), in transit, and
/// the units at the unlocked price (6 dp units, 7 dp price and USDC).
fn check_value(s: &S) {
    let bal = s.usdc.balance(&s.a.address);
    let unbooked = s.a.unbooked();
    assert!(
        unbooked >= 0 && unbooked <= bal,
        "unbooked {unbooked} > balance {bal}"
    );
    let price = s.oracle.unlocked_price(&feed()).unwrap().price;
    let units = s.a.units() * price / TK;
    let raw_units = s.a.units() * raw(s) / TK;
    assert_eq!(
        s.a.available(),
        (bal - unbooked - s.a.deferred().max(0)).max(0)
    );
    let cash = bal - unbooked + s.a.in_transit();
    assert_eq!(
        s.a.total_value(),
        (cash + units - s.a.deferred()).min(cash + raw_units)
    );
}

fn raw(s: &S) -> i128 {
    s.oracle.lastprice(&feed()).unwrap().price
}

#[derive(Clone, Debug)]
enum Op {
    /// Settle `pct`% of the units, `off` bps under (over, if negative) fair.
    Redeem(u8, i128),
    /// Dispatch `pct`% of idle and subscribe it, `off` bps short of fair.
    Subscribe(u8, i128),
    /// CCTP proceeds for `pct`% of the units, `off` bps short, with the feed
    /// halted around the mint when `halt`.
    Receive(u8, i128, bool),
    /// Owner (vault paused) sets `pct`% of idle aside as unbooked.
    Hold(u8),
    /// Operator books `pct`% of the unbooked USDC against its units.
    Book(u8),
    /// Proceeds relayed by a third party: idle USDC with units still booked.
    Relay(i128),
    /// Engine withdraws `pct`% of idle; one stroop more than idle must fail.
    Withdraw(u8),
    /// Time passes and the reporter pushes a price `mv` bps away.
    Tick(u64, i128),
}

fn op() -> impl Strategy<Value = Op> {
    let pct = 1u8..=100;
    let off = -100i128..=100;
    prop_oneof![
        3 => (pct.clone(), off.clone()).prop_map(|(p, o)| Op::Redeem(p, o)),
        3 => (pct.clone(), off.clone()).prop_map(|(p, o)| Op::Subscribe(p, o)),
        2 => (pct.clone(), off, any::<bool>()).prop_map(|(p, o, h)| Op::Receive(p, o, h)),
        1 => pct.clone().prop_map(Op::Hold),
        1 => pct.clone().prop_map(Op::Book),
        1 => (1i128..1_000).prop_map(|u| Op::Relay(u * USDC)),
        1 => pct.prop_map(Op::Withdraw),
        3 => (0u64..3 * DAY, -100i128..=100).prop_map(|(t, m)| Op::Tick(t, m)),
    ]
}

/// What a fill loses against the raw oracle value of `units`.
fn fill_loss(s: &S, usdc: i128, units: i128, redemption: bool) -> i128 {
    let fair = units * raw(s) / TK;
    if redemption {
        fair - usdc
    } else {
        usdc - fair
    }
}

struct Model {
    nonce: u8,
}

impl Model {
    /// Runs one fill through `f`, checking the loss-budget contract: an
    /// accepted fill adds exactly its deviation from fair, gains included
    /// (never netted), and leaves
    /// the window within the budget of the value it was measured on; a
    /// budget refusal happens only past that budget.
    fn fill<F>(s: &S, usdc: i128, units: i128, redemption: bool, uncounted: i128, f: F)
    where
        F: FnOnce() -> Result<(), Option<AdapterError>>,
    {
        let loss = fill_loss(s, usdc, units, redemption).abs();
        let (start, used) = s.a.loss_window();
        let carried = s.a.loss_carried();
        let now_value = s.a.total_value() - uncounted;
        let base = if used == 0 {
            now_value
        } else {
            now_value.max(s.a.loss_base())
        };
        let limit = if carried > 0 {
            base.max(s.a.loss_prev_base())
        } else {
            base
        };
        let budget = limit * s.a.loss_budget_bps() as i128 / BPS;
        match f() {
            Ok(()) => {
                let (start2, used2) = s.a.loss_window();
                assert_eq!(start2, start);
                assert_eq!(used2, used + loss);
                if loss > 0 {
                    assert!(
                        carried + used2 <= budget,
                        "window {used2} + {carried} past budget {budget}"
                    );
                }
            }
            Err(Some(AdapterError::LossBudgetExceeded)) => {
                assert!(loss > 0 && carried + used + loss > budget);
                assert_eq!(s.a.loss_window(), (start, used));
            }
            Err(_) => {}
        }
    }

    fn apply(&mut self, s: &S, t: &MockTransmitterClient, op: &Op) {
        let budget_err: soroban_sdk::Error = AdapterError::LossBudgetExceeded.into();
        let err = |r: Result<Result<(), _>, Result<soroban_sdk::Error, _>>| match r {
            Ok(_) => Ok(()),
            Err(Ok(e)) if e == budget_err => Err(Some(AdapterError::LossBudgetExceeded)),
            Err(_) => Err(None),
        };
        let price = raw(s);
        match *op {
            Op::Redeem(pct, off) => {
                let units = (s.a.units() * pct as i128 / 100).max(1);
                let fair = units * price / TK;
                let usdc = fair - fair * off / BPS;
                if usdc <= 0 {
                    return;
                }
                s.mint.mint(&s.operator, &usdc);
                Self::fill(s, usdc, units, true, 0, || {
                    err(s.a.try_settle_redemption(&units, &usdc))
                });
            }
            Op::Subscribe(pct, off) => {
                let amount = s.a.available() * pct as i128 / 100;
                if amount <= 0 || s.a.try_dispatch(&amount).is_err() {
                    return;
                }
                let fair_units = amount * TK / price;
                let units = fair_units - fair_units * off / BPS;
                if units <= 0 {
                    return;
                }
                Self::fill(s, amount, units, false, 0, || {
                    err(s
                        .a
                        .try_confirm_subscription(&amount, &units, &crate::oid(&s.a.env)))
                });
            }
            Op::Receive(pct, off, halt) => {
                let units = (s.a.units() * pct as i128 / 100).max(1);
                if units > s.a.units() {
                    return;
                }
                let fair = units * price / TK;
                let amount6 = (fair - fair * off / BPS) / 10;
                if amount6 <= 0 {
                    return;
                }
                self.nonce = self.nonce.wrapping_add(1);
                let m = cctp_message(
                    &s.e,
                    self.nonce,
                    &s.a.address,
                    Some(&s.a.address),
                    amount6 as u64,
                    0,
                );
                let usdc = amount6 * 10;
                s.mint.mint(&t.address, &usdc);
                if halt {
                    let now = s.e.ledger().timestamp() + 1;
                    s.price(price * 2, now); // past the bound: halts
                    let (bal, unbooked, units_before) =
                        (s.usdc.balance(&s.a.address), s.a.unbooked(), s.a.units());
                    if s.a.try_receive_redemption(&units, &m, &ok(&s.e)).is_ok() {
                        // held unbooked: idle and units unchanged, value-neutral
                        assert_eq!(s.a.unbooked(), unbooked + usdc);
                        assert_eq!(s.usdc.balance(&s.a.address), bal + usdc);
                        assert_eq!(s.a.units(), units_before);
                    }
                    s.oracle.force_price(&feed(), &price, &now);
                } else {
                    // measured before the mint: the USDC is not on the adapter
                    // yet. A fill outside the band or the budget completes
                    // the mint and holds the USDC unbooked, charging nothing.
                    let (unbooked, window, units_before) =
                        (s.a.unbooked(), s.a.loss_window(), s.a.units());
                    let mut held = false;
                    Self::fill(s, usdc, units, true, 0, || {
                        let r = s.a.try_receive_redemption(&units, &m, &ok(&s.e));
                        if r.is_ok() && s.a.unbooked() > unbooked {
                            held = true;
                            return Err(None);
                        }
                        err(r)
                    });
                    if held {
                        assert_eq!(s.a.unbooked(), unbooked + usdc);
                        assert_eq!(s.a.loss_window(), window);
                        assert_eq!(s.a.units(), units_before);
                    }
                }
            }
            Op::Hold(pct) => {
                let usdc = s.a.available() * pct as i128 / 100;
                if usdc <= 0 {
                    return;
                }
                let before = s.a.total_value();
                s.vault.set_paused(&true);
                assert!(s
                    .a
                    .try_hold_received(&(s.usdc.balance(&s.a.address) - s.a.unbooked() + 1))
                    .is_err());
                s.a.hold_received(&usdc);
                s.vault.set_paused(&false);
                assert_eq!(s.a.total_value(), before - usdc);
            }
            Op::Book(pct) => {
                let usdc = s.a.unbooked() * pct as i128 / 100;
                let units = (usdc * TK / price).min(s.a.units());
                if usdc <= 0 || units <= 0 {
                    return;
                }
                let (unbooked, held) = (s.a.unbooked(), s.a.units());
                let idle = s.usdc.balance(&s.a.address) - unbooked;
                let mut ok = false;
                Self::fill(s, usdc, units, true, 0, || {
                    let r = err(s.a.try_book_received(&units, &usdc));
                    ok = r.is_ok();
                    r
                });
                if ok {
                    assert_eq!(s.a.unbooked(), unbooked - usdc);
                    assert_eq!(s.a.units(), held - units);
                    assert_eq!(s.usdc.balance(&s.a.address) - s.a.unbooked(), idle + usdc);
                }
            }
            Op::Relay(usdc) => s.mint.mint(&s.a.address, &usdc),
            Op::Withdraw(pct) => {
                let idle = s.a.available();
                assert!(s.a.try_withdraw(&(idle + 1), &s.engine).is_err());
                let amount = idle * pct as i128 / 100;
                if amount > 0 {
                    s.a.withdraw(&amount, &s.engine);
                }
            }
            Op::Tick(dt, mv) => {
                let now = s.e.ledger().timestamp() + dt + 1;
                let next = (price + price * mv / BPS).max(1);
                s.price(next, now);
                if s.oracle.is_halted(&feed()) {
                    // a walk past the window's bound: the owner confirms it
                    s.oracle.force_price(&feed(), &next, &now);
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// After every step: `total_value` excludes unbooked USDC, `available`
    /// is the idle USDC only, and every fill respects the loss budget.
    #[test]
    fn prop_unbooked_and_loss_budget(
        budget in 1u32..=MAX_LOSS_BUDGET_BPS,
        unlock in prop_oneof![Just(0u64), Just(7 * DAY)],
        ops in proptest::collection::vec(op(), 1..40),
    ) {
        let mut s = setup();
        s.e.set_config(EnvTestConfig { capture_snapshot_at_drop: false });
        s.e.cost_estimate().budget().reset_unlimited();
        s.a.set_loss_budget(&budget);
        s.oracle.set_unlock_secs(&feed(), &unlock);
        let t = with_units(&s);
        s.mint.mint(&s.operator, &(1_000 * USDC));
        let mut m = Model { nonce: 100 };
        check_value(&s);
        for op in &ops {
            m.apply(&s, &t, op);
            check_value(&s);
        }
    }

    /// Within one window the realised fill loss never exceeds the budget of
    /// the largest value seen in it; losses only accumulate until the window
    /// closes.
    #[test]
    fn prop_window_total_within_budget(
        offs in proptest::collection::vec((1u8..=30, 0i128..=100, 0u64..2 * DAY), 1..30),
    ) {
        let mut s = setup();
        s.e.set_config(EnvTestConfig { capture_snapshot_at_drop: false });
        s.e.cost_estimate().budget().reset_unlimited();
        big(&s);
        let bps = s.a.loss_budget_bps() as i128;
        let (mut start, mut used_before) = s.a.loss_window();
        let mut max_value = s.a.total_value();
        let mut prev_max = 0i128;
        for (pct, off, dt) in offs {
            let now = s.e.ledger().timestamp() + dt + 1;
            s.price(raw(&s), now);
            let (st, used) = s.a.loss_window();
            if st != start {
                // a new window opens empty, and only once the last one with a
                // loss in it is over
                prop_assert_eq!(used, 0);
                prop_assert!(used_before == 0 || now >= start + LOSS_WINDOW_SECS);
                start = st;
                // each window measures its budget afresh; the carried loss
                // keeps the base of the window it was charged in (a window
                // the view reopens with no charge leaves that base alone)
                if used_before > 0 {
                    prev_max = max_value;
                }
                max_value = s.a.total_value();
            }
            max_value = max_value.max(s.a.total_value());
            let units = (s.a.units() * pct as i128 / 100).max(1);
            let fair = units * raw(&s) / TK;
            let usdc = fair - fair * off / BPS;
            let _ = s.a.try_settle_redemption(&units, &usdc);
            let (st, used) = s.a.loss_window();
            prop_assert!(st == start || used_before == 0);
            start = st;
            used_before = used;
            // the carried loss was measured on its own window's value; it
            // only bounds this window once a loss is charged in it
            let carried = if used > 0 { s.a.loss_carried() } else { 0 };
            let limit = if carried > 0 { max_value.max(prev_max) } else { max_value };
            prop_assert!(
                (used + carried) * BPS <= limit * bps,
                "{} lost in a window, budget of {}", used, limit
            );
        }
    }
}
