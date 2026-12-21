"""The partner cycle sizes its USDC <-> AUSD swaps to what the pool takes within SLIPPAGE_BPS (QuoterV2), and
carries the rest over: python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import partner_cycle as pc  # noqa: E402

USDC, AUSD = "0xusdc", "0xausd"
STEP = pc.DEPTH_STEP


def pool(depth):
    """A quote: 1:1 up to `depth`, then 1% under for the rest (so anything above `depth` + a little fails)."""
    def quote(token_in, token_out, x):
        return x if x <= depth else depth + (x - depth) * 99 // 100
    return quote


def cycle(depth, quoter="0xquoter"):
    c = object.__new__(pc.Cycle)
    c.p = {"swap": {"quoter": quoter, "fee": 100, "router": "0xrouter"}, "asset": AUSD}
    c.usdc, c.saves, c.swaps = USDC, 0, []
    c.quote = pool(depth)

    def save():
        c.saves += 1

    def swap(token_in, token_out, amount, rec):
        # a part sent before (swapTx recorded) resumes as it is; a new one must fit the pool
        fits = c.quote(token_in, token_out, amount) * 10_000 >= amount * (10_000 - pc.SLIPPAGE_BPS)
        assert rec.get("swapTx") or fits, f"new swap of {amount} past the slippage bound"
        rec["swapTx"] = rec.get("swapTx") or f"0xswap{len(c.swaps)}"
        c.swaps.append((token_in, amount))
        return amount  # 1:1
    c.save, c.swap = save, swap
    return c


class Depth(unittest.TestCase):
    def test_all_when_it_fits(self):
        self.assertEqual(cycle(10_000 * 10**6).depth(USDC, AUSD, 5_000 * 10**6), 5_000 * 10**6)

    def test_cut_to_whole_steps(self):
        # 1:1 up to 2,350 then 1% under: the largest whole step within 10 bps is 2,600 (2,597.5 for 2,600)
        got = cycle(2_350 * 10**6).depth(USDC, AUSD, 10_000 * 10**6)
        self.assertEqual(got, 2_600 * 10**6)
        q = pool(2_350 * 10**6)
        self.assertGreaterEqual(q(USDC, AUSD, got) * 10_000, got * (10_000 - pc.SLIPPAGE_BPS))
        self.assertLess(q(USDC, AUSD, got + STEP) * 10_000, (got + STEP) * (10_000 - pc.SLIPPAGE_BPS))

    def test_nothing_fits(self):
        self.assertEqual(cycle(10 * 10**6).depth(USDC, AUSD, 10_000 * 10**6), 0)

    def test_no_quoter_keeps_the_amount(self):
        c = cycle(0, quoter=None)
        c.quote = mock.Mock(side_effect=AssertionError("no quote without a quoter"))
        self.assertEqual(c.depth(USDC, AUSD, 7 * 10**6), 7 * 10**6)


class SwapOut(unittest.TestCase):
    def ask(self, ausd):
        return {"units": ausd, "ausd": ausd, "usdc": None}

    def test_one_part_when_it_fits(self):
        c, r = cycle(10_000 * 10**6), self.ask(3_000 * 10**6)
        with mock.patch.object(pc, "log"):
            self.assertTrue(c.swap_out(r))
        self.assertEqual(r["usdc"], 3_000 * 10**6)
        self.assertEqual(len(c.swaps), 1)
        self.assertNotIn("part", r)

    def test_parts_until_all_swapped(self):
        # 1:1 up to 1,000 then 1% under: 1,100 fits within 10 bps, 1,200 does not; quotes do not move here, so
        # 2,500 goes in parts of 1,100, 1,100 and the last 300
        c, r = cycle(1_000 * 10**6), self.ask(2_500 * 10**6)
        with mock.patch.object(pc, "log"):
            self.assertTrue(c.swap_out(r))
        self.assertEqual(r["usdc"], 2_500 * 10**6)
        self.assertEqual(r["ausdLeft"], 0)
        self.assertEqual([a for _, a in c.swaps], [1_100 * 10**6, 1_100 * 10**6, 300 * 10**6])
        self.assertEqual(len(r["swapTxs"]), 3)

    def test_too_shallow_waits_and_alerts(self):
        c, r = cycle(5 * 10**6), self.ask(2_500 * 10**6)
        with mock.patch.object(pc, "log") as log:
            self.assertFalse(c.swap_out(r))
        self.assertIsNone(r["usdc"])
        self.assertEqual(r["ausdLeft"], 2_500 * 10**6)
        self.assertEqual(c.swaps, [])
        self.assertTrue(any("[partner.depth]" in str(a) for a in log.call_args_list))

    def test_resumes_a_part_sent_before_a_restart(self):
        # a part was recorded with its swapTx, then the machine stopped: the same part resumes, nothing is re-sized
        c, r = cycle(1_000 * 10**6), self.ask(1_500 * 10**6)
        r.update(ausdLeft=1_500 * 10**6, usdcGot=0, part={"ausd": 1_000 * 10**6, "swapTx": "0xsent"})
        with mock.patch.object(pc, "log"):
            self.assertTrue(c.swap_out(r))
        self.assertEqual([a for _, a in c.swaps], [1_000 * 10**6, 500 * 10**6])
        self.assertEqual(r["swapTxs"][0], "0xsent")  # the recorded hash: send() reads its receipt, sends nothing

    def test_legacy_single_swap_is_not_repeated(self):
        # an ask whose whole swap the previous version sent (swapTx on the ask): resumed as one part, not quoted
        c, r = cycle(10 * 10**6), self.ask(2_000 * 10**6)
        r["swapTx"] = "0xold"
        with mock.patch.object(pc, "log"):
            self.assertTrue(c.swap_out(r))
        self.assertEqual([a for _, a in c.swaps], [2_000 * 10**6])
        self.assertNotIn("swapTx", r)


if __name__ == "__main__":
    unittest.main()
