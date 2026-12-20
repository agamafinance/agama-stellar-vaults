"""The partner cycle's daily budget (the Roles policy caps): python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import partner_cycle as pc  # noqa: E402

E6 = 10 ** 6


def cycle(cap_usdc=10_000):
    c = object.__new__(pc.Cycle)
    c.cap = cap_usdc * E6 * 99 // 100 if cap_usdc else None
    return c


class Budget(unittest.TestCase):
    def test_cap_is_one_percent_under_the_smallest_policy_limit(self):
        self.assertEqual(cycle().cap, 9_900 * E6)

    def test_spent_in_the_last_day_counts(self):
        c, st = cycle(), {"spent": [[1_000, 4_000 * E6], [50_000, 2_000 * E6]]}
        self.assertEqual(c.budget(st, now=60_000), 3_900 * E6)
        self.assertEqual(c.budget(st, now=1_000 + pc.DAY), 7_900 * E6)  # the first one left the window
        self.assertEqual(st["spent"], [[50_000, 2_000 * E6]])

    def test_no_policy_no_budget(self):
        self.assertIsNone(cycle(None).budget({}))

    def test_redemption_cut_to_the_budget(self):
        c, st = cycle(), {"spent": [[int(pc.time.time()), 9_000 * E6]]}
        units, value = c.within_budget(st, 2_000 * E6, int(1.25 * E6))  # 2,500 USDC asked, 900 left
        self.assertEqual(value, 900 * E6)
        self.assertEqual(units, 720 * E6)

    def test_redemption_waits_when_the_budget_is_used(self):
        c, st = cycle(), {"spent": [[int(pc.time.time()), 9_900 * E6]]}
        with mock.patch.object(pc, "log") as log:
            self.assertEqual(c.within_budget(st, 10 * E6, E6), (0, 0))
        self.assertIn("waits for the policy's daily limit", log.call_args[0][1])

    def test_small_redemption_untouched(self):
        self.assertEqual(cycle().within_budget({}, 100 * E6, E6), (100 * E6, 100 * E6))


if __name__ == "__main__":
    unittest.main()
