#!/usr/bin/env python3
"""Unbounded SMT proofs (z3, integer arithmetic) of the math behind the
Sunbeam rules (certora/specs). Each property is stated over mathematical
integers; floor / ceil division is encoded by its defining inequalities and
i128 overflow, where the code checks it, by an explicit bound. This matches
the Rust code on every non-panicking path: `mul_div_with_rounding` falls back
to I256 on i128 overflow and returns the exact floor / ceil, `value_of` and
the oracle's `within_bound` are checked.

Run: python3 certora/smt/prove.py   (needs `pip install z3-solver`)
Exit status 0 only if every property is PROVED.
"""
import sys
from z3 import And, If, Implies, Int, Ints, Not, Or, Solver, sat, unsat

TIMEOUT_MS = 120_000
BPS = 10_000
I128_MAX = 2**127 - 1
I128_MIN = -(2**127)
results = []


def floor_div(s, n, d, name):
    q = Int(name)
    s.add(q * d <= n, n < (q + 1) * d)  # d > 0
    return q


def ceil_div(s, n, d, name):
    q = Int(name)
    s.add(q * d >= n, n > (q - 1) * d)  # d > 0
    return q


def fits(x):
    return And(x >= I128_MIN, x <= I128_MAX)


def prove(name, build):
    s = Solver()
    s.set("timeout", TIMEOUT_MS)
    goal = build(s)
    # vacuity check: the premises must be satisfiable on their own
    vac = s.check()
    if vac != sat:
        print(f"VACUOUS?           {name} (premises: {vac})", flush=True)
        results.append(vac)
        return
    s.add(Not(goal))
    r = s.check()
    verdict = "PROVED" if r == unsat else "COUNTEREXAMPLE" if r == sat else "UNKNOWN (timeout)"
    line = f"{verdict:18} {name}"
    if r == sat:
        line += f"\n    {s.model()}"
    print(line, flush=True)
    results.append(r)


def nonneg(s, *xs):
    for x in xs:
        s.add(x >= 0)


# ------------------------------------------------------------------ vault
# Snapshot: total T >= 0, supply S >= 0; to_shares(a) = a*(S+1)/(T+1),
# to_assets(s) = s*(T+1)/(S+1), with 0 -> 0 (the code returns 0 early).


def impaired(S, T):
    return And(S > 0, T * 100 < S)


def p_floor_le_ceil(s):
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    f = floor_div(s, a * (S + 1), T + 1, "f")
    c = ceil_div(s, a * (S + 1), T + 1, "c")
    g = floor_div(s, a * (T + 1), S + 1, "g")
    h = ceil_div(s, a * (T + 1), S + 1, "h")
    return And(f <= c, c - f <= 1, g <= h, h - g <= 1)


def p_round_trip_assets(s):
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    sh = floor_div(s, a * (S + 1), T + 1, "sh")
    back = floor_div(s, sh * (T + 1), S + 1, "back")
    return back <= a


def p_round_trip_shares(s):
    T, S, x = Ints("T S x")
    nonneg(s, T, S, x)
    a = floor_div(s, x * (T + 1), S + 1, "a")
    back = floor_div(s, a * (S + 1), T + 1, "back")
    return back <= x


def p_deposit_redeem(s):
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    s.add(Not(impaired(S, T)), a > 0)
    sh = floor_div(s, a * (S + 1), T + 1, "sh")
    s.add(sh > 0)
    out = floor_div(s, sh * (T + a + 1), S + sh + 1, "out")
    return out <= a


def p_mint_redeem(s):
    T, S, sh = Ints("T S sh")
    nonneg(s, T, S, sh)
    s.add(Not(impaired(S, T)), sh > 0)
    paid = ceil_div(s, sh * (T + 1), S + 1, "paid")
    out = floor_div(s, sh * (T + paid + 1), S + sh + 1, "out")
    return out <= paid


def p_withdraw_redeem(s):
    # withdraw(a) burns ceil shares; those shares were worth at least a
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    burned = ceil_div(s, a * (S + 1), T + 1, "burned")
    worth = ceil_div(s, burned * (T + 1), S + 1, "worth")
    return worth >= a


def p_deposit_never_impairs(s):
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    s.add(Not(impaired(S, T)))
    sh = floor_div(s, a * (S + 1), T + 1, "sh")
    return Not(impaired(S + sh, T + a))


def p_impaired_monotonic(s):
    S1, S2, T1, T2 = Ints("S1 S2 T1 T2")
    s.add(0 <= S1, S1 <= S2, 0 <= T1, T1 <= T2)
    return Implies(impaired(S1, T2), impaired(S2, T1))


# ------------------------------------------------------------------ settlements
# settlement.rs, requests.rs: a side is settled in bulk at (T, S), then each
# request is priced on its own at the same (T, S).


def p_claims_le_settlement(s):
    # floor(x*k) + floor(y*k) <= floor((x+y)*k), both ways of the price
    T, S, x, y = Ints("T S x y")
    nonneg(s, T, S, x, y)
    a = floor_div(s, x * (T + 1), S + 1, "a")
    b = floor_div(s, y * (T + 1), S + 1, "b")
    both = floor_div(s, (x + y) * (T + 1), S + 1, "both")
    return a + b <= both


def p_fees_ge_settlement(s):
    # the fee of the parts, rounded up one by one, covers the fee of the whole
    x, y, bps = Ints("x y bps")
    nonneg(s, x, y, bps)
    s.add(bps <= 200)
    a = ceil_div(s, x * bps, BPS, "a")
    b = ceil_div(s, y * bps, BPS, "b")
    both = ceil_div(s, (x + y) * bps, BPS, "both")
    return And(a + b >= both, a <= x, both <= x + y)


def p_redeem_le_assets(s):
    T, S, x = Ints("T S x")
    nonneg(s, T, S, x)
    s.add(x <= S)
    return floor_div(s, x * (T + 1), S + 1, "a") <= T


def p_deposit_price_never_falls(s):
    # (T + a + 1) / (S + sh + 1) >= (T + 1) / (S + 1)
    T, S, a = Ints("T S a")
    nonneg(s, T, S, a)
    sh = floor_div(s, a * (S + 1), T + 1, "sh")
    return (T + a + 1) * (S + 1) >= (T + 1) * (S + sh + 1)


def p_redeem_price_never_falls(s):
    # (T - paid + 1) / (S - x + 1) >= (T + 1) / (S + 1)
    T, S, x = Ints("T S x")
    nonneg(s, T, S, x)
    s.add(x <= S)
    paid = floor_div(s, x * (T + 1), S + 1, "paid")
    return (T - paid + 1) * (S + 1) >= (T + 1) * (S - x + 1)


def p_partial_claim(s):
    # requests.rs `part`: taking x of the claim's shares pays floor(assets *
    # x / shares); what is left per share never falls below what was
    assets, shares, x = Ints("assets shares x")
    nonneg(s, assets, x)
    s.add(shares > 0, x <= shares)
    paid = floor_div(s, assets * x, shares, "paid")
    return And(paid <= assets, (assets - paid) * shares >= assets * (shares - x),
               Implies(x == shares, paid == assets))


def p_guardrails_widen(s):
    cur, nxt, t, up, low = Ints("cur nxt t up low")
    nonneg(s, cur, nxt, up)
    s.add(t > 0, low <= 0)
    change = (nxt - cur) * BPS * 31_536_000

    def ok(t):
        return And(change <= cur * t * up, change >= cur * t * low)

    return Implies(ok(t), ok(t + 1))


# ------------------------------------------------------------------ value_of
# value_of(u, p, 6, 7, 7) = floor(u * p * 10^7 / (10^6 * 10^7))


def p_value_of_monotonic(s):
    u1, u2, p1, p2, k, d = Ints("u1 u2 p1 p2 k d")
    s.add(0 <= u1, u1 <= u2, 0 <= p1, p1 <= p2, k >= 1, d >= 1)
    v1 = floor_div(s, u1 * p1 * k, d, "v1")
    v2 = floor_div(s, u2 * p2 * k, d, "v2")
    return v1 <= v2


def p_value_of_no_overflow(s):
    u, p = Ints("u p")
    s.add(0 <= u, u <= 10**18, 0 <= p, p <= 10**9)
    s14u, s14p = Ints("s14u s14p")
    s.add(0 <= s14u, s14u <= 10**15, 0 <= s14p, s14p <= 10**16)
    return And(u * p <= I128_MAX, u * p * 10**7 <= I128_MAX, s14u * s14p * 10**7 <= I128_MAX)


# ------------------------------------------------------------------ engine `within`


def p_within(s):
    v, total, c = Ints("v total c")
    s.add(0 <= v, 0 <= total, 0 <= c, c <= BPS)
    q = floor_div(s, c * total, BPS, "q")
    return (v * BPS <= c * total) == (v <= q)


# ------------------------------------------------------------------ oracle bound
# within_bound(p, a, b), checked (oracle lib.rs `within_bound`):
#   d = p - a (None if it leaves i128), |d| (None for i128::MIN), * BPS,
#   rhs = a * b; true iff both fit and lhs <= rhs.


def checked_within(p, a, b):
    d = p - a
    absd = If(d >= 0, d, -d)
    lhs_ok = And(fits(d), fits(absd), fits(absd * BPS))
    rhs_ok = fits(a * b)
    exact = absd * BPS <= a * b
    return And(lhs_ok, rhs_ok, exact), exact, And(lhs_ok, rhs_ok)


def p_within_bound_sound(s):
    # Any i128 price and anchor, any u32 bps: true only if the move is
    # within the band, exactly.
    p, a, b = Ints("p a b")
    s.add(fits(p), fits(a), 0 <= b, b <= 2**32 - 1)
    ok, exact, _ = checked_within(p, a, b)
    return Implies(ok, exact)


def p_within_bound_relative(s):
    p, a, b = Ints("p a b")
    s.add(p > 0, a > 0, b >= 0, fits(p), fits(a), b <= 2**32 - 1)
    ok, exact, no_ovf = checked_within(p, a, b)
    band = And(p * BPS <= a * (BPS + b), p * BPS >= a * (BPS - b))
    return And(exact == band, Implies(no_ovf, ok == band))


def p_within_bound_complete_realistic(s):
    # Up to 10^25 (as the Sunbeam rules assume) nothing overflows: the check
    # is exactly the band.
    p, a, b = Ints("p a b")
    s.add(0 < p, p <= 10**25, 0 < a, a <= 10**25, 0 <= b, b <= 2**32 - 1)
    ok, exact, no_ovf = checked_within(p, a, b)
    return And(no_ovf, ok == exact)


def p_within_bound_overflow_halts(s):
    # The old FINDING O-1 input (|p - a| * BPS past i128) is now out of bound.
    p, a, b = Ints("p a b")
    s.add(a > 0, fits(a), p > 0, fits(p), p - a > I128_MAX // BPS, 0 <= b, b <= 2**32 - 1)
    ok, _, _ = checked_within(p, a, b)
    return Not(ok)


# ------------------------------------------------------------------ oracle unlock
# Unlock::at(now): target if secs == 0, elapsed >= secs or target <= base;
# else base + floor((target - base) * elapsed / secs).
MAX_UNLOCK = 30 * 86_400


def unlock_at(s, base, target, secs, elapsed, name):
    step = floor_div(s, (target - base) * elapsed, If(secs > 0, secs, 1), name)
    return If(Or(secs == 0, elapsed >= secs, target <= base), target, base + step)


def p_unlock_range_monotone(s):
    base, target, secs, e1, e2 = Ints("base target secs e1 e2")
    s.add(base > 0, target > 0, 0 <= secs, secs <= MAX_UNLOCK, 0 <= e1, e1 <= e2)
    a1 = unlock_at(s, base, target, secs, e1, "q1")
    a2 = unlock_at(s, base, target, secs, e2, "q2")
    lo = If(base < target, base, target)
    return And(lo <= a1, a1 <= target, a1 <= a2)


def p_unlock_fall_at_once(s):
    # State u = (base, target = last raw price), released cur = at(now),
    # unlocked before = min(raw, cur). A push p (oracle `record_unlock`):
    #   forced or no state       -> (p, p)
    #   p == target              -> unchanged
    #   else                     -> (cur if p >= cur else p, p), elapsed 0
    # unlocked after = min(p, at'(now)).
    base, target, secs, el, p = Ints("base target secs el p")
    s.add(base > 0, target > 0, p > 0, 0 <= secs, secs <= MAX_UNLOCK, el >= 0)
    cur = unlock_at(s, base, target, secs, el, "cur")
    before = If(target < cur, target, cur)
    new_base = If(p >= cur, cur, p)
    at_new = If(p == target, cur, unlock_at(s, new_base, p, secs, 0, "q0"))
    after = If(p < at_new, p, at_new)
    return And(after <= p, Implies(p <= before, after == p), before <= target)


# ------------------------------------------------------------------ adapter
# Loss budget (`charge_loss`): a fill with loss l > 0 is accepted only if
# used + l <= budget = floor((value - uncounted) * bps / BPS).


def p_loss_budget_step(s):
    used, loss, value, unc, bps = Ints("used loss value unc bps")
    s.add(used >= 0, value >= unc, unc >= 0, 0 <= bps, bps <= 100)
    budget = floor_div(s, (value - unc) * bps, BPS, "budget")
    accepted = Or(loss <= 0, used + loss <= budget)
    s.add(accepted)
    used2 = If(loss > 0, used + loss, used)
    return And(used2 >= used, Or(used2 == used, used2 <= budget), budget * BPS <= (value - unc) * 100)


def p_loss_budget_window(s):
    # Three accepted lossy fills in one window, each against the value at its
    # own time: the window's total is within the budget of the largest value.
    l1, l2, l3, v1, v2, v3, bps = Ints("l1 l2 l3 v1 v2 v3 bps")
    s.add(l1 > 0, l2 > 0, l3 > 0, v1 >= 0, v2 >= 0, v3 >= 0, 0 <= bps, bps <= 100)
    b1 = floor_div(s, v1 * bps, BPS, "b1")
    b2 = floor_div(s, v2 * bps, BPS, "b2")
    b3 = floor_div(s, v3 * bps, BPS, "b3")
    s.add(l1 <= b1, l1 + l2 <= b2, l1 + l2 + l3 <= b3)
    vmax = Int("vmax")
    s.add(vmax >= v1, vmax >= v2, vmax >= v3, Or(vmax == v1, vmax == v2, vmax == v3))
    return (l1 + l2 + l3) * BPS <= vmax * bps


def p_unbooked_value(s):
    # total_value = (balance - unbooked) + in_transit + units_value.
    bal, unb, tr, uv, x = Ints("bal unb tr uv x")
    s.add(unb >= 0, x > 0, x <= bal - unb)
    v = (bal - unb) + tr + uv
    v_hold = (bal - (unb + x)) + tr + uv  # hold_received(x)
    # receive_redemption, no price: balance + r, unbooked + r
    r = Int("r")
    s.add(r > 0)
    v_recv = ((bal + r) - (unb + r)) + tr + uv
    return And(v_hold == v - x, v_recv == v, bal - (unb + x) >= 0)


if __name__ == "__main__":
    prove("vault: floor <= ceil <= floor + 1 (to_shares, to_assets)", p_floor_le_ceil)
    prove("vault: assets -> shares -> assets never grows", p_round_trip_assets)
    prove("vault: shares -> assets -> shares never grows", p_round_trip_shares)
    prove("vault: deposit then redeem never profits", p_deposit_redeem)
    prove("vault: mint then redeem never profits", p_mint_redeem)
    prove("vault: withdraw burns shares worth >= assets", p_withdraw_redeem)
    prove("vault: deposit never impairs", p_deposit_never_impairs)
    prove("vault: impaired monotonic (less total, more supply)", p_impaired_monotonic)
    prove("settle: the claims never exceed the settlement", p_claims_le_settlement)
    prove("settle: the fees of the claims cover the settlement's", p_fees_ge_settlement)
    prove("settle: a redemption never exceeds the assets", p_redeem_le_assets)
    prove("settle: a deposit never lowers the share price", p_deposit_price_never_falls)
    prove("settle: a redemption never lowers the remaining share price", p_redeem_price_never_falls)
    prove("claim: a part never costs the rest", p_partial_claim)
    prove("guardrails: widen with time", p_guardrails_widen)
    prove("value_of: monotonic in units and price (any scale)", p_value_of_monotonic)
    prove("value_of: no i128 overflow at realistic bounds", p_value_of_no_overflow)
    prove("engine: within == (v <= floor(cap*total/BPS))", p_within)
    prove("oracle: checked within_bound is sound on all of i128", p_within_bound_sound)
    prove("oracle: within_bound == relative band when nothing overflows", p_within_bound_relative)
    prove("oracle: within_bound exact up to 10^25", p_within_bound_complete_realistic)
    prove("oracle: an overflowing move is out of bound (O-1 fixed)", p_within_bound_overflow_halts)
    prove("oracle: unlock stays in [base, target], rises over time", p_unlock_range_monotone)
    prove("oracle: after a push unlocked <= price; a fall applies at once", p_unlock_fall_at_once)
    prove("adapter: a fill never takes the window past its budget", p_loss_budget_step)
    prove("adapter: a window's losses <= budget of its largest value", p_loss_budget_window)
    prove("adapter: unbooked USDC is outside total_value", p_unbooked_value)
    sys.exit(0 if all(r == unsat for r in results) else 1)
