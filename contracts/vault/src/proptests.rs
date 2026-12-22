//! Stateful property tests: random sequences of every user, settler and engine
//! action on the real contract, the invariants of the crate documentation
//! checked after each one.
extern crate std;

use proptest::prelude::*;
use soroban_sdk::{testutils::EnvTestConfig, Address, Env};
use std::{vec, vec::Vec};

use crate::test::{setup_in, Setup, DAY, HOUR, USDC};
use crate::{FeeRates, SettleMode, SyncMode};

const USERS: usize = 4;

#[derive(Clone, Debug)]
enum Op {
    RequestDeposit(usize, i128),
    RequestRedeem(usize, u8),
    CancelDeposit(usize),
    CancelRedeem(usize),
    ClaimDeposit(usize, u8, bool),
    ClaimRedeem(usize, u8, bool),
    /// Off the live valuation by so many tenths of a basis point.
    Propose(i16),
    /// Mode, and how much of each waiting redemption is picked (percent).
    Settle(u8, [u8; USERS]),
    SyncDeposit(usize, i128),
    SyncRedeem(usize, u8),
    Expire,
    CherryPick(bool),
    Pull(u8),
    Return(u8),
    Gain(u8),
    Loss(u8),
    Donate(i128),
    Burn(usize, u8),
    Transfer(usize, usize, u8),
    Advance(u32),
}

fn op() -> impl Strategy<Value = Op> {
    let u = 0..USERS;
    let amount = prop_oneof![1i128..100, 1i128..50_000 * USDC];
    prop_oneof![
        6 => (u.clone(), amount.clone()).prop_map(|(u, a)| Op::RequestDeposit(u, a)),
        5 => (u.clone(), 1u8..=100).prop_map(|(u, p)| Op::RequestRedeem(u, p)),
        1 => u.clone().prop_map(Op::CancelDeposit),
        1 => u.clone().prop_map(Op::CancelRedeem),
        3 => (u.clone(), 1u8..=100, any::<bool>()).prop_map(|(u, p, s)| Op::ClaimDeposit(u, p, s)),
        3 => (u.clone(), 1u8..=100, any::<bool>()).prop_map(|(u, p, s)| Op::ClaimRedeem(u, p, s)),
        7 => (-500i16..=500).prop_map(Op::Propose),
        9 => (0u8..4, any::<[u8; USERS]>()).prop_map(|(m, p)| Op::Settle(m, p)),
        3 => (u.clone(), amount).prop_map(|(u, a)| Op::SyncDeposit(u, a)),
        2 => (u.clone(), 1u8..=100).prop_map(|(u, p)| Op::SyncRedeem(u, p)),
        2 => Just(Op::Expire),
        1 => any::<bool>().prop_map(Op::CherryPick),
        3 => (1u8..=100).prop_map(Op::Pull),
        3 => (1u8..=100).prop_map(Op::Return),
        2 => (1u8..=20).prop_map(Op::Gain),
        1 => (1u8..=60).prop_map(Op::Loss),
        1 => (1i128..1_000 * USDC).prop_map(Op::Donate),
        1 => (u.clone(), 1u8..=100).prop_map(|(u, p)| Op::Burn(u, p)),
        1 => (u.clone(), u, 1u8..=100).prop_map(|(a, b, p)| Op::Transfer(a, b, p)),
        2 => (1u32..10 * DAY as u32).prop_map(Op::Advance),
    ]
}

fn rates() -> impl Strategy<Value = FeeRates> {
    prop_oneof![
        Just(FeeRates::default()),
        (0u32..=500, 0u32..=3_000, 0u32..=200, 0u32..=200, 0u32..=200).prop_map(
            |(management, performance, entry, exit, haircut)| FeeRates {
                management,
                performance,
                entry,
                exit,
                haircut,
            }
        ),
    ]
}

struct World<'a> {
    s: Setup<'a>,
    seed: Address,
    users: Vec<Address>,
    /// Most that rounding may have left on the vault: a share and an asset
    /// unit per settled request, each counted in the other at the price then.
    dust: i128,
    rates: FeeRates,
}

fn world<'a>(rates: FeeRates) -> World<'a> {
    let e = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    e.cost_estimate().budget().reset_unlimited();
    let s = setup_in(e, rates.clone());
    s.vault.set_guardrails_active(&false);
    s.vault.set_sync_mode(&SyncMode::Both);
    // no minimum: dust is where rounding shows
    s.vault.set_min_deposit(&0);
    s.vault.set_min_redeem(&0);
    let users = (0..USERS).map(|_| s.user(1_000_000 * USDC)).collect();
    let seed = s.holder(100 * USDC); // never redeemed
    s.vault.set_total_assets_lifespan(&(6 * HOUR));
    World {
        s,
        seed,
        users,
        dust: 4,
        rates,
    }
}

const MODES: [SettleMode; 4] = [
    SettleMode::None,
    SettleMode::Deposit,
    SettleMode::Redeem,
    SettleMode::Both,
];

/// `(t2 + 1) / (s2 + 1) >= (t1 + 1) / (s1 + 1)`
fn not_cheaper(before: (i128, i128), after: (i128, i128)) -> bool {
    (after.0 + 1) * (before.1 + 1) >= (before.0 + 1) * (after.1 + 1)
}

fn dust(assets: i128, supply: i128) -> i128 {
    let per_share = (assets + 1) / (supply + 1);
    let per_asset = (supply + 1) / (assets + 1);
    2 * USERS as i128 * (3 + per_share.max(per_asset))
}

impl World<'_> {
    fn book(&self) -> (i128, i128) {
        (self.s.vault.total_assets(), self.s.vault.total_supply())
    }

    fn apply(&mut self, op: &Op) {
        let s = &self.s;
        let v = &s.vault;
        let before = self.book();
        let pct = |x: i128, p: u8| x * p.min(100) as i128 / 100;
        // what may change `total_assets`
        let mut priced = false;
        match *op {
            Op::RequestDeposit(u, a) => {
                let who = &self.users[u];
                let claimable = v.max_mint(who);
                let had = v.balance(who);
                if v.try_request_deposit(&a, who, who).is_ok() {
                    assert_eq!(v.balance(who), had + claimable, "claimed first");
                }
            }
            Op::RequestRedeem(u, p) => {
                let who = &self.users[u];
                let claimable = v.max_withdraw(who);
                let had = s.usdc.balance(who);
                let shares = pct(v.balance(who), p);
                if v.try_request_redeem(&shares, who, who).is_ok() {
                    assert_eq!(s.usdc.balance(who), had + claimable, "claimed first");
                }
            }
            Op::CancelDeposit(u) => {
                let who = &self.users[u];
                let (had, back) = (s.usdc.balance(who), v.pending_deposit_request(who));
                if v.try_cancel_request_deposit(who).is_ok() {
                    assert_eq!(s.usdc.balance(who), had + back);
                }
            }
            Op::CancelRedeem(u) => {
                let who = &self.users[u];
                let (had, back) = (v.balance(who), v.pending_redeem_request(who));
                if v.try_cancel_request_redeem(who).is_ok() {
                    assert_eq!(v.balance(who), had + back);
                }
            }
            Op::ClaimDeposit(u, p, by_shares) => {
                let who = &self.users[u];
                let (a, sh) = (v.max_deposit(who), v.max_mint(who));
                if by_shares && pct(sh, p) > 0 {
                    let x = pct(sh, p);
                    let paid = v.mint(&x, who, who, who);
                    // never cheaper than the settlement
                    assert!(paid * sh >= x * a && paid <= a);
                } else if !by_shares && pct(a, p) > 0 {
                    let x = pct(a, p);
                    let got = v.deposit(&x, who, who, who);
                    assert!(got * a <= x * sh && got <= sh);
                }
            }
            Op::ClaimRedeem(u, p, by_shares) => {
                let who = &self.users[u];
                let (a, sh) = (v.max_withdraw(who), v.max_redeem(who));
                if by_shares && pct(sh, p) > 0 {
                    let x = pct(sh, p);
                    let got = v.redeem(&x, who, who, who);
                    assert!(got * sh <= x * a && got <= a);
                } else if !by_shares && pct(a, p) > 0 {
                    let x = pct(a, p);
                    let burned = v.withdraw(&x, who, who, who);
                    assert!(burned * a >= x * sh && burned <= sh);
                }
            }
            Op::Propose(off) => {
                let live = v.live_valuation();
                let _ = v.try_propose_valuation(&(live + live * off as i128 / 100_000));
            }
            Op::Settle(m, picked) => {
                if let Some(p) = v.proposed_valuation() {
                    let picks: Vec<_> = self
                        .users
                        .iter()
                        .zip(picked)
                        .map(|(u, x)| (u, pct(v.pending_redeem_request(u), x)))
                        .filter(|x| x.1 > 0)
                        .collect();
                    let mode = MODES[m as usize];
                    let redeems = matches!(mode, SettleMode::Redeem | SettleMode::Both);
                    let picks = if redeems { picks } else { vec![] };
                    let fees = v.balance(&s.fees);
                    if v.try_settle(&p, &mode, &s.picks(&picks)).is_ok() {
                        priced = true;
                        self.dust += dust(p, before.1);
                        let after = self.book();
                        // Settling requests never lowers the price: only the
                        // valuation and its two fees do.
                        if self.rates.management == 0 && self.rates.performance == 0 {
                            assert!(
                                not_cheaper((p, before.1), after),
                                "{p} {before:?} {after:?}"
                            );
                        }
                        assert!(v.balance(&s.fees) >= fees);
                        assert!(v.liquid_assets() >= 0);
                    }
                }
            }
            Op::SyncDeposit(u, a) => {
                let who = &self.users[u];
                let quote = v.preview_sync_deposit(&a);
                if let Ok(Ok(got)) = v.try_sync_deposit(&a, who, who) {
                    priced = true;
                    assert_eq!(got, quote);
                    assert!(not_cheaper(before, self.book()), "diluted by a deposit");
                    assert!(v.convert_to_assets(&got) <= a);
                    assert!(v.proposed_valuation().is_none());
                }
            }
            Op::SyncRedeem(u, p) => {
                let who = &self.users[u];
                let shares = pct(v.balance(who), p);
                let quote = v.preview_sync_redeem(&shares);
                let worth = v.convert_to_assets(&shares);
                let liquid = v.liquid_assets();
                if let Ok(Ok(got)) = v.try_sync_redeem(&shares, who, who, &0) {
                    priced = true;
                    assert_eq!(got, quote);
                    assert!(got <= worth && got <= liquid);
                    assert!(not_cheaper(before, self.book()), "diluted by an exit");
                    assert!(v.proposed_valuation().is_none());
                }
            }
            Op::Expire => v.expire_total_assets(&s.settler),
            Op::CherryPick(on) => v.set_redeem_cherry_pick(&on),
            Op::Pull(p) => {
                let deployed = s.engine.total_value();
                let free = v.free_liquidity_given(&deployed);
                let a = pct(v.liquid_assets(), p);
                if a > 0 {
                    assert_eq!(s.engine.try_pull(&a).is_ok(), a <= free);
                }
            }
            Op::Return(p) => s.return_capital(pct(s.engine.total_value(), p)),
            Op::Gain(p) => {
                let x = s.engine.total_value();
                s.engine.set_value(&(x + pct(x, p)));
            }
            Op::Loss(p) => {
                let x = s.engine.total_value();
                s.engine.set_value(&(x - pct(x, p)));
            }
            Op::Donate(a) => s.usdc_admin.mint(&v.address, &a),
            Op::Burn(u, p) => v.burn(&self.users[u], &pct(v.balance(&self.users[u]), p)),
            Op::Transfer(a, b, p) => {
                let x = pct(v.balance(&self.users[a]), p);
                v.transfer(&self.users[a], &self.users[b], &x);
            }
            Op::Advance(t) => s.pass(t as u64),
        }
        if !priced {
            assert_eq!(v.total_assets(), before.0, "{op:?} moved total_assets");
        }
    }

    fn check(&self) {
        let v = &self.s.vault;
        let all: Vec<&Address> = self.users.iter().chain([&self.seed]).collect();
        let sum = |f: &dyn Fn(&Address) -> i128| all.iter().map(|u| f(u)).sum::<i128>();
        let (pending, reserved, liquid) =
            (v.pending_assets(), v.reserved_assets(), v.liquid_assets());
        // three owners, nothing counted twice
        assert!(pending >= 0 && reserved >= 0 && liquid >= 0);
        assert_eq!(self.s.usdc.balance(&v.address), pending + reserved + liquid);
        assert_eq!(pending, sum(&|u| v.pending_deposit_request(u)));
        assert_eq!(v.pending_shares(), sum(&|u| v.pending_redeem_request(u)));
        // what was minted or reserved covers every claim, but for rounding
        let owed = sum(&|u| v.max_withdraw(u));
        assert!(owed <= reserved, "claims {owed} over reserved {reserved}");
        assert!(reserved - owed <= self.dust);
        let custody = v.balance(&v.address);
        let claims = v.pending_shares() + sum(&|u| v.max_mint(u));
        assert!(claims <= custody, "claims {claims} over custody {custody}");
        assert!(custody - claims <= self.dust);
        assert_eq!(
            v.total_supply(),
            sum(&|u| v.balance(u)) + custody + v.balance(&self.s.fees)
        );
        assert!(v.convert_to_assets(&v.total_supply()) <= v.total_assets());
        // every request is listed once, oldest first
        self.check_list(
            v.deposit_request_bounds(),
            &|i| v.deposit_request_at(i),
            &|u| v.open_requests(u).0.map(|r| r.seq),
        );
        self.check_list(
            v.redeem_request_bounds(),
            &|i| v.redeem_request_at(i),
            &|u| v.open_requests(u).1.map(|r| r.seq),
        );
    }

    fn check_list(
        &self,
        (first, end): (u64, u64),
        at: &dyn Fn(&u64) -> Option<crate::RequestRef>,
        seq: &dyn Fn(&Address) -> Option<u64>,
    ) {
        let list: Vec<_> = (0..end).filter_map(|i| at(&i).map(|r| (i, r))).collect();
        if let Some((i, _)) = list.first() {
            assert!(first <= *i);
        }
        for w in list.windows(2) {
            assert!(w[0].1.requested_at <= w[1].1.requested_at);
        }
        for u in &self.users {
            let n = list.iter().filter(|(_, r)| r.controller == *u).count();
            assert!(n <= 1);
            if let Some(q) = seq(u) {
                assert!(list.iter().any(|(i, r)| *i == q && r.controller == *u));
            }
        }
    }

    /// Share price below 1% of par, with room for the fees of a settlement.
    fn written_off(&self) -> bool {
        self.s.vault.live_valuation() * 100 < self.s.vault.total_supply() * 2
    }

    /// Everything home, nothing fresh, nothing proposed.
    fn come_home(&mut self) {
        let s = &self.s;
        s.vault.expire_total_assets(&s.settler);
        s.return_capital(s.engine.total_value());
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    #[test]
    fn invariants_hold_under_random_operations(
        rates in rates(),
        ops in proptest::collection::vec(op(), 1..70),
    ) {
        let mut w = world(rates);
        w.check();
        for o in &ops {
            w.apply(o);
            w.check();
        }
    }

    /// Whatever happened, once the capital is home two settlements pay every
    /// holder out.
    #[test]
    fn everyone_can_leave_through_requests(
        rates in rates(),
        ops in proptest::collection::vec(op(), 1..50),
    ) {
        let mut w = world(rates);
        for o in &ops { w.apply(o); }
        w.come_home();
        // a written-off vault settles no deposit: its own tests cover it
        prop_assume!(!w.written_off());
        for round in 0..2 {
            w.s.vault.set_redeem_cherry_pick(&(round == 0));
            let waiting: Vec<_> = w.users.iter()
                .filter(|u| w.s.vault.open_requests(u).1.is_some_and(|r| r.standby))
                .map(|u| (u, w.s.vault.pending_redeem_request(u))).collect();
            let picks: Vec<_> = waiting.iter().map(|(u, a)| (*u, *a)).collect();
            w.s.settle(SettleMode::Both, &picks);
            w.dust += dust(w.s.vault.total_assets(), w.s.vault.total_supply());
            for u in &w.users {
                if w.s.vault.max_deposit(u) > 0 { w.s.claim_shares(u); }
                if w.s.vault.max_redeem(u) > 0 { w.s.claim_assets(u); }
                let b = w.s.vault.balance(u);
                if b > 0 { w.s.vault.request_redeem(&b, u, u); }
            }
            w.s.pass(DAY);
        }
        let picks: Vec<_> = w.users.iter()
            .filter(|u| w.s.vault.open_requests(u).1.is_some_and(|r| r.standby))
            .map(|u| (u, w.s.vault.pending_redeem_request(u))).collect();
        w.s.settle(SettleMode::Both, &picks);
        w.dust += dust(w.s.vault.total_assets(), w.s.vault.total_supply());
        for u in &w.users {
            if w.s.vault.max_redeem(u) > 0 { w.s.claim_assets(u); }
            prop_assert_eq!(w.s.vault.balance(u), 0);
            prop_assert_eq!(w.s.vault.pending_redeem_request(u), 0);
        }
        w.check();
    }

    /// Same through a closing: every request settled in bulk, every holder
    /// paid without one, and nothing left but rounding.
    #[test]
    fn everyone_is_paid_by_a_closing(
        rates in rates(),
        ops in proptest::collection::vec(op(), 1..50),
    ) {
        let mut w = world(rates);
        for o in &ops { w.apply(o); }
        w.come_home();
        let written_off = w.written_off();
        let v = &w.s.vault;
        v.initiate_closing();
        let p = w.s.propose();
        v.close(&p);
        if written_off {
            // the deposits are left out, and can be cancelled
            for u in &w.users {
                if v.pending_deposit_request(u) > 0 { v.cancel_request_deposit(u); }
            }
        }
        for u in w.users.iter().chain([&w.seed, &w.s.fees]) {
            if v.max_deposit(u) > 0 { w.s.claim_shares(u); }
            // the claims, then the balance
            for _ in 0..2 {
                let n = v.max_redeem(u);
                if n > 0 { v.redeem(&n, u, u, u); }
            }
            prop_assert_eq!(v.max_redeem(u) * (u != &w.s.fees) as i128, 0);
        }
        prop_assert_eq!(v.pending_assets(), 0);
        prop_assert_eq!(v.pending_shares(), 0);
        prop_assert!(v.liquid_assets() >= 0);
    }
}
