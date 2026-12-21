"""The partner cycle's daily budget (the Roles policy caps): python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import partner_cycle as pc  # noqa: E402

E6 = 10 ** 6


def cycle(cap_usdc=10_000, chain=None, out_chain=None):
    """`chain`: what the subscription side's allowances have left on chain; `out_chain`: the exit side's."""
    c = object.__new__(pc.Cycle)
    c.cap = cap_usdc * E6 * 99 // 100 if cap_usdc else None
    c.legs_read = []

    def left(legs, now):
        c.legs_read.append(legs)
        return out_chain if legs == pc.LEGS[pc.OUT] else chain
    c.allowance_left = left
    return c


class Chain(unittest.TestCase):
    """The Roles allowances read on chain, with v2's refill."""

    def read(self, rows, now):
        c = object.__new__(pc.Cycle)
        c.d, c.roles, c.rpc = {"treasury": {"roleKey": "0x" + "00" * 32}}, "0xroles", "rpc"
        outs = iter(rows)
        fake = lambda *a, **k: "0xkey" if a[1] == "keccak" else "\n".join(f"{v} [x]" for v in next(outs))
        with mock.patch.object(pc, "run", side_effect=fake):
            return c.allowance_left(("swapIn", "bid"), now)

    def test_smallest_balance_and_its_refill(self):
        rows = [(10_000 * E6, 10_000 * E6, 86_400, 5_523 * E6, 1_000), (10_000 * E6, 10_000 * E6, 86_400, 5_526 * E6, 1_000)]
        self.assertEqual(self.read(rows, now=50_000), (5_523 * E6, 87_400))

    def test_refilled_after_the_period(self):
        rows = [(10_000 * E6, 10_000 * E6, 86_400, 2_000 * E6, 1_000)] * 2
        self.assertEqual(self.read(rows, now=90_000), (10_000 * E6, 173_800))

    def test_unreadable_falls_back(self):
        c = object.__new__(pc.Cycle)
        c.d, c.roles, c.rpc = {"treasury": {"roleKey": "0x00"}}, "0xroles", "rpc"
        with mock.patch.object(pc, "run", side_effect=RuntimeError("rpc down")), mock.patch.object(pc, "log"):
            self.assertIsNone(c.allowance_left(("swapIn",), 0))


class Budget(unittest.TestCase):
    def test_cap_is_one_percent_under_the_smallest_policy_limit(self):
        self.assertEqual(cycle().cap, 9_900 * E6)

    def test_spent_in_the_last_day_counts(self):
        c, st = cycle(), {"spent": [[1_000, 4_000 * E6], [50_000, 2_000 * E6]]}
        self.assertEqual(c.budget(st, now=60_000), 3_900 * E6)
        self.assertEqual(c.budget(st, now=1_000 + pc.DAY), 7_900 * E6)  # the first one left the window
        self.assertEqual(st["spent"], [[50_000, 2_000 * E6]])

    def test_the_onchain_allowance_bounds_the_budget(self):
        c = cycle(chain=(5_523 * E6, 99_999))
        self.assertEqual(c.budget({}, now=1), 5_523 * E6 * 99 // 100)
        self.assertEqual(c.next_refill, 99_999)

    def test_no_policy_no_budget(self):
        self.assertIsNone(cycle(None).budget({}))

    def test_redemption_cut_to_the_budget(self):
        c, st = cycle(), {"spentOut": [[int(pc.time.time()), 9_000 * E6]]}
        units, value = c.within_budget(st, 2_000 * E6, int(1.25 * E6))  # 2,500 USDC asked, 900 left
        self.assertEqual(value, 900 * E6)
        self.assertEqual(units, 720 * E6)

    def test_redemption_waits_when_the_budget_is_used(self):
        c, st = cycle(), {"spentOut": [[int(pc.time.time()), 9_900 * E6]]}
        with mock.patch.object(pc, "log") as log:
            self.assertEqual(c.within_budget(st, 10 * E6, E6), (0, 0))
        self.assertIn("waits for the policy's daily exit limit", log.call_args[0][1])

    def test_small_redemption_untouched(self):
        self.assertEqual(cycle().within_budget({}, 100 * E6, E6), (100 * E6, 100 * E6))


class Directions(unittest.TestCase):
    """The policy keeps one allowance per direction: a day of subscriptions does not hold an exit back."""

    def test_each_side_reads_its_own_allowances(self):
        c = cycle()
        c.budget({}, now=1)
        c.budget({}, now=1, side=pc.OUT)
        self.assertEqual(c.legs_read, [("swapIn", "bid"), ("ask", "swapOut", "burn")])

    def test_subscriptions_using_their_day_leave_the_exit_budget_whole(self):
        now = int(pc.time.time())
        c = cycle(chain=(0, now + 3_600), out_chain=(10_000 * E6, now + 3_600))
        st = {"spent": [[now, 9_900 * E6]]}
        self.assertEqual(c.budget(st, now=now), 0)  # the subscription side is used up
        with mock.patch.object(pc, "log"):
            self.assertEqual(c.within_budget(st, 50 * E6, E6), (50 * E6, 50 * E6))  # the exit still goes

    def test_exits_count_on_their_own_side(self):
        c, st = cycle(), {}
        c.spend(st, 3_000 * E6, pc.OUT)
        self.assertEqual(c.budget(st, now=int(pc.time.time())), 9_900 * E6)
        self.assertEqual(c.budget(st, now=int(pc.time.time()), side=pc.OUT), 6_900 * E6)


    def test_the_wait_follows_whichever_limit_binds(self):
        now = int(pc.time.time())
        # on-chain allowance full (just refilled), local record of the day full: the local record binds
        c = cycle(chain=(10_000 * E6, now + 86_000))
        st = {"spent": [[now - 80_000, 9_900 * E6]]}
        self.assertEqual(c.budget(st, now=now), 0)
        self.assertAlmostEqual(c.refill_in(st), pc.DAY - 80_000, delta=5)
        # on-chain allowance empty, nothing spent locally: the on-chain refill binds
        c = cycle(chain=(0, now + 3_600))
        self.assertEqual(c.budget({}, now=now), 0)
        self.assertAlmostEqual(c.refill_in({}), 3_600, delta=5)


if __name__ == "__main__":
    unittest.main()
