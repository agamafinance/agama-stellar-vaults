"""Watchdog: asks in flight read from Ethereum, majority of RPCs, blind rounds.
python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper as kp  # noqa: E402

SAFE = "0x1309D147F7dbb22F15E7112e8e1810D352236B56"
ENGINE = "0xe669F9FC5BAa8ba9B29fabf904109C6B9EF18fbd"
RPCS = [f"https://rpc{i}.example/x" for i in range(6)]
W = lambda x: "%064x" % x  # noqa: E731


def posted(h, side, units, expiry=None):
    expiry = int(kp.time.time()) if expiry is None else expiry
    words = [h, side, 0xAB, 0, units, 10_000, 0x13, 0x13, expiry, 0x55]
    return {"transactionHash": "0x%064x" % h, "logIndex": "0x0", "data": "0x" + "".join(W(w) for w in words)}


class Chain:
    """Fake Ethereum: OrderPosted logs and postedOrders answers; `fail` makes every call raise."""

    def __init__(self):
        self.logs, self.orders, self.fail = [], {}, False

    def rpc(self, url, method, params):
        if self.fail:
            raise OSError("down")
        if method == "eth_getLogs":
            f = params[0]
            assert f["address"] == ENGINE and f["topics"][0] == kp.ORDER_POSTED
            return self.logs
        if method == "eth_call":
            h = int(params[0]["data"][10:], 16)
            ts, status, remaining = self.orders[h]
            return "0x" + W(0x13) + W(ts) + W(status) + W(remaining)
        raise AssertionError(method)


def watchdog(chain, units=1_000_000_000):
    k = object.__new__(kp.Keeper)
    k.t = {"rpcs": RPCS, "min_rpcs": 3, "engine": ENGINE, "master_vault": "0x" + "4a" * 20}
    k.s = {"round": 1, "recon": 0, "last_block": 0}
    k.watch, k.treasury, k.cycle_state = True, {"safe": SAFE}, "/nonexistent"
    k.share_dec, k.recon_bps, k.recon_rounds = 6, 200, 2
    k.codes, k.logs, k.frozen = set(), [], []
    k.log = lambda level, msg: k.logs.append((level, msg))
    k.rpc = chain.rpc
    k.update_receipts = lambda: None
    k.view = lambda c, fn, *a: units
    k.pin_block = lambda: (1_000, int(kp.time.time()), "0xh", RPCS, 0)
    k.freeze = lambda why: k.frozen.append(why)
    k.c = {"privateCreditAdapter": "C..."}
    k.status = {}
    return k


def safe_holds(chain, shares):
    real = chain.rpc

    def rpc(url, method, params):
        if method == "eth_call" and params[0]["data"].startswith("0x" + kp.SEL_BALANCE_OF):
            if chain.fail:
                raise OSError("down")
            return "0x" + W(shares)
        return real(url, method, params)
    return rpc


class InFlight(unittest.TestCase):
    def setUp(self):
        self.chain = Chain()
        self.retry, kp.PIN_RETRY_SECS = kp.PIN_RETRY_SECS, 0

    def tearDown(self):
        kp.PIN_RETRY_SECS = self.retry

    def k(self, shares, units=1_000_000_000):
        k = watchdog(self.chain, units)
        k.rpc = safe_holds(self.chain, shares)
        return k

    def test_open_ask_is_not_a_gap(self):
        # 10% of the units posted for sale: the Safe holds 90%, the ask's shares are in the engine's escrow
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_POSTED, 100_000_000)
        k = self.k(900_000_000)
        for _ in range(5):
            k.reconcile()
        self.assertTrue(k.recon_checked)
        self.assertEqual(k.s["recon"], 0)
        self.assertEqual(k.frozen, [])

    def test_bids_are_ignored(self):
        self.chain.logs = [posted(2, 0, 100_000_000)]
        k = self.k(1_000_000_000)
        k.reconcile()
        self.assertEqual(k.s["asks"], {})

    def test_filled_stays_in_flight_until_received(self):
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_FILLED, 0)
        k = self.k(900_000_000)
        k.reconcile()
        self.assertEqual(k.s["recon"], 0)
        self.assertIn("0x" + W(1), k.s["asks"])
        # an older receipt of the same size (another ask) does not count
        k.s["receipts"] = [{"units": 100_000_000, "time": 400}]
        k.reconcile()
        self.assertIn("0x" + W(1), k.s["asks"])
        # received on Stellar: the adapter's units drop, the ask is no longer in flight
        k.s["receipts"].append({"units": 100_000_000, "time": 600})
        k.view = lambda c, fn, *a: 900_000_000
        k.reconcile()
        self.assertEqual(k.s["asks"], {})
        self.assertEqual(k.s["receipts"], [{"units": 100_000_000, "time": 400}])
        self.assertEqual(k.s["recon"], 0)

    def test_cancelled_unfilled_returns_to_the_safe(self):
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_CANCELLED, 100_000_000)
        k = self.k(1_000_000_000)
        k.reconcile()
        self.assertEqual(k.s["asks"], {})
        self.assertEqual(k.s["recon"], 0)

    def test_scan_is_incremental(self):
        k = self.k(1_000_000_000)
        k.reconcile()
        self.assertEqual(k.s["ask_block"], 1_000)
        k.pin_block = lambda: (1_010, int(kp.time.time()), "0xh", RPCS, 0)
        seen = []
        real = k.rpc
        k.rpc = lambda u, m, p: (seen.append(p[0]["fromBlock"]) if m == "eth_getLogs" else None) or real(u, m, p)
        k.reconcile()
        self.assertEqual(set(seen), {hex(1_001)})

    def test_scan_failure_gives_no_verdict(self):
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_POSTED, 100_000_000)
        k = self.k(900_000_000)
        real = k.rpc
        k.rpc = lambda u, m, p: (_ for _ in ()).throw(OSError("x")) if m == "eth_getLogs" else real(u, m, p)
        for _ in range(5):
            k.reconcile()
        self.assertFalse(k.recon_checked)
        self.assertEqual(k.s["recon"], 0)
        self.assertEqual(k.frozen, [])
        self.assertTrue(any("no verdict" in m for _, m in k.logs))

    def test_a_real_gap_still_freezes(self):
        k = self.k(900_000_000)  # 10% missing, no ask
        k.reconcile()
        k.reconcile()
        self.assertEqual(len(k.frozen), 1)

    def test_catch_up_then_live_chunks(self):
        k = self.k(1_000_000_000)
        k.pin_block = lambda: (kp.ASK_LOOKBACK_BLOCKS + 2_000, int(kp.time.time()), "0xh", RPCS, 0)
        ranges = []
        real = k.rpc
        k.rpc = lambda u, m, p: (ranges.append((int(p[0]["fromBlock"], 16), int(p[0]["toBlock"], 16)))
                                 if m == "eth_getLogs" and u == RPCS[0] else None) or real(u, m, p)
        k.reconcile()
        self.assertEqual(ranges[0], (2_000, 2_000 + kp.LOG_CHUNK - 1))
        self.assertEqual(ranges[-1][1], kp.ASK_LOOKBACK_BLOCKS + 2_000)
        self.assertTrue(all(b - a < kp.LOG_CHUNK for a, b in ranges))
        ranges.clear()
        k.pin_block = lambda: (kp.ASK_LOOKBACK_BLOCKS + 2_025, int(kp.time.time()), "0xh", RPCS, 0)
        k.reconcile()
        self.assertEqual(ranges, [(kp.ASK_LOOKBACK_BLOCKS + 2_001, kp.ASK_LOOKBACK_BLOCKS + 2_025)])

    def test_a_flaky_rpc_is_retried_not_fatal(self):
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_POSTED, 100_000_000)
        k = self.k(900_000_000)
        calls = {"n": 0}
        real = k.rpc

        def flaky(u, m, p):
            if m == "eth_getLogs" and u in RPCS[:4]:
                calls["n"] += 1
                if calls["n"] <= 4:
                    raise OSError("429")
            return real(u, m, p)
        k.rpc = flaky
        k.reconcile()
        self.assertTrue(k.recon_checked)
        self.assertEqual(k.s["recon"], 0)

    def test_long_past_expiry_is_reported(self):
        k = self.k(900_000_000)
        k.reconcile()  # first scan: nothing posted yet
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000, expiry=1_000)]
        self.chain.orders[1] = (500, kp.ST_FILLED, 0)
        k.pin_block = lambda: (1_010, int(kp.time.time()), "0xh", RPCS, 0)
        k.reconcile()
        self.assertIn("recon.flight", k.codes)
        self.assertEqual(k.s["recon"], 0)  # still counted: the gap is in flight, reported, not frozen on

    def test_first_scan_keeps_only_what_the_gap_explains(self):
        # three asks found filled by the first scan, receipts out of view; the Safe is short of exactly the newest
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000), posted(2, kp.ORDER_ASK, 50_000_000),
                           posted(3, kp.ORDER_ASK, 70_000_000)]
        self.chain.orders[1] = (500, kp.ST_FILLED, 0)
        self.chain.orders[2] = (700, kp.ST_FILLED, 0)
        self.chain.orders[3] = (600, kp.ST_FILLED, 0)
        k = self.k(950_000_000)
        k.reconcile()
        self.assertEqual(list(k.s["asks"]), ["0x" + W(2)])
        self.assertEqual((k.s["recon"], k.s["recon_small"]), (0, 0))
        self.assertNotIn("boot", k.s["asks"]["0x" + W(2)])
        # later passes count it normally until its receipt
        k.reconcile()
        self.assertEqual(list(k.s["asks"]), ["0x" + W(2)])

    def test_first_scan_with_no_gap_is_all_history(self):
        self.chain.logs = [posted(1, kp.ORDER_ASK, 100_000_000)]
        self.chain.orders[1] = (500, kp.ST_FILLED, 0)
        k = self.k(1_000_000_000)
        k.reconcile()
        self.assertEqual(k.s["asks"], {})

class Majority(unittest.TestCase):
    def k(self, answers, watch=True):
        k = object.__new__(kp.Keeper)
        k.t = {"rpcs": RPCS, "min_rpcs": 3}
        k.watch, k.logs = watch, []
        k.log = lambda level, msg: k.logs.append((level, msg))
        k.rpc = lambda u, m, p: answers[RPCS.index(u)]
        return k

    def test_watchdog_goes_with_the_majority(self):
        k = self.k(["a"] * 5 + ["b"])
        value, urls = k.quorum("eth_call", [])
        self.assertEqual((value, len(urls)), ("a", 5))
        self.assertIn("rpc5.example", k.logs[-1][1])

    def test_keeper_still_needs_every_rpc(self):
        with self.assertRaises(kp.Disagreement):
            self.k(["a"] * 5 + ["b"], watch=False).quorum("eth_call", [])

    def test_no_clear_majority(self):
        with self.assertRaises(kp.Disagreement):
            self.k(["a"] * 3 + ["b"] * 3).quorum("eth_call", [])
        with self.assertRaises(kp.Disagreement):
            self.k(["a", "a", "b", "c", "d", "e"]).quorum("eth_call", [])


class Blind(unittest.TestCase):
    def k(self):
        k = object.__new__(kp.Keeper)
        k.s, k.codes, k.logs, k.treasury = {}, set(), [], {"safe": SAFE}
        k.log = lambda level, msg: k.logs.append((level, msg))
        return k

    def test_alerts_after_n_rounds_and_resets(self):
        k = self.k()
        k.recon_checked, k.nav_checked = False, True
        for _ in range(kp.WATCH_BLIND_ROUNDS - 1):
            k.blind_check()
        self.assertEqual(k.codes, set())
        k.blind_check()
        self.assertEqual(k.codes, {"watch.blind"})
        k.recon_checked = True
        k.blind_check()
        self.assertEqual(k.s["blind"], 0)


class NewAdapter(unittest.TestCase):
    def test_a_redeploy_drops_what_the_old_adapter_had_in_flight(self):
        k = watchdog(Chain())
        k.s.update(adapter="OLD", asks={"0xab": {"units": 5}}, receipts=[{"units": 1}], receipt_cursor="7", round=9)
        k.rebind("NEW")
        self.assertEqual((k.s["adapter"], k.s["transit"], k.s["round"]), ("NEW", None, 9))
        self.assertFalse({"asks", "receipts", "receipt_cursor"} & set(k.s))

    def test_the_same_adapter_keeps_them(self):
        k = watchdog(Chain())
        k.s.update(adapter="A", asks={"0xab": {"units": 5}})
        k.rebind("A")
        self.assertEqual(k.s["asks"], {"0xab": {"units": 5}})


if __name__ == "__main__":
    unittest.main()
