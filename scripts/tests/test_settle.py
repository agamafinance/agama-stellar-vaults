"""Exits are paid only in a round that verified the fund NAV and the Safe: python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper as kp  # noqa: E402


def keeper(codes=(), failed=(), recon=True, treasury=True):
    k = object.__new__(kp.Keeper)
    k.codes, k.failed, k.recon_checked = set(codes), set(failed), recon
    k.treasury = {"safe": "0x" + "11" * 20} if treasury else None
    k.c = {"vault": "VAULT"}
    k.s = {"stall": 0}
    k.status, k.dry, k.stall_rounds, k.caller = {}, False, 12, "agv-keeper"
    k.logs, k.sent = [], []
    k.log = lambda level, msg: k.logs.append((level, msg))
    k.view = lambda contract, fn, *a: {"pending_shares": 5 * kp.ONE, "queue_bounds": (0, 1)}[fn]
    k.call = lambda who, contract, fn, *a, send=True: (k.sent.append(fn) if send else None) or 1
    return k


class SettleHold(unittest.TestCase):
    def test_a_clean_round_pays(self):
        k = keeper()
        self.assertIsNone(k.settle_hold())
        k.queue()
        self.assertEqual(k.sent, ["process_redeems"])

    def test_a_fall_being_confirmed_holds_the_queue(self):
        k = keeper(codes={"price.held"})
        self.assertIn("price.held", k.settle_hold())
        k.queue()
        self.assertEqual(k.sent, [])
        self.assertEqual(k.s["held"], 1)
        self.assertEqual(k.logs[-1][0], "WARN")

    def test_nav_read_failure_and_safe_gap_hold(self):
        for codes in ({"nav.read"}, {"recon.small"}, {"recon.gap"}, {"feed.halted"}):
            self.assertIsNotNone(keeper(codes=codes).settle_hold(), codes)

    def test_failed_steps_and_unreconciled_safe_hold(self):
        self.assertIn("partner failed", keeper(failed={"partner"}).settle_hold())
        self.assertIn("not reconciled", keeper(recon=False).settle_hold())
        self.assertIsNone(keeper(recon=False, treasury=False).settle_hold())

    def test_unrelated_alerts_do_not_hold(self):
        self.assertIsNone(keeper(codes={"partner.allowance", "health.error"}, failed={"bond_relay"}).settle_hold())

    def test_held_for_an_hour_alerts_then_pays_and_resets(self):
        k = keeper(codes={"nav.read"})
        k.s["held"] = kp.SETTLE_HOLD_ROUNDS
        k.alert = lambda code, msg: k.logs.append(("ALERT", code))
        k.queue()
        self.assertEqual(k.logs[-1], ("ALERT", "queue.held"))
        k.codes = set()
        k.queue()
        self.assertEqual(k.sent, ["process_redeems"])
        self.assertEqual(k.s["held"], 0)


class UnpushedFall(unittest.TestCase):
    """A fall the oracle refused (min_interval #4016, or any error) leaves the old, higher price in force: the
    queue waits for it. A refused rise does not hold: the price in force is then the lower one."""

    def pushing(self, price, err):
        k = keeper()
        k.s.update({"last_log_count": 1, "pending": {"price": price, "round": 0, "block": 1}, "last_pushed": None,
                    "round": 1})
        k.price_hold, k.refresh, k.reporter, k.reporter_key, k.c = None, 3600, "R", "agv-reporter", {"oracle": "O",
                                                                                                         "vault": "VAULT"}
        views = {"is_halted": False, "lastprice": {"price": 10 ** 7, "timestamp": 100}, "pending_price": None,
                 "feed_config": {"max_deviation_bps": 300}}
        k.view = lambda contract, fn, *a: {**views, "pending_shares": 5 * kp.ONE, "queue_bounds": (0, 1)}[fn]
        k.alert = lambda code, msg: k.codes.add(code)

        def call(who, contract, fn, *a, send=True):
            if fn == "set_price":
                raise RuntimeError(err)
            k.sent.append(fn) if send else None
            return 1
        k.call = call
        try:
            k.push("FSHARE", "fund share", price, 200, 2, 2)
        except RuntimeError:
            pass
        return k

    def test_refused_fall_holds(self):
        for err in ("Error(Contract, #4016)", "rpc timeout"):
            k = self.pushing(10 ** 7 - 5_000, err)
            self.assertIn("not on the oracle", k.settle_hold() or "", err)
            k.queue()
            self.assertEqual(k.sent, [], err)

    def test_refused_rise_does_not_hold(self):
        k = self.pushing(10 ** 7 + 1_000, "Error(Contract, #4016)")
        self.assertIsNone(k.settle_hold())


class HeldCount(unittest.TestCase):
    def test_reset_when_the_queue_empties(self):
        k = keeper()
        k.s["held"] = 3
        k.view = lambda contract, fn, *a: {"pending_shares": 0}[fn]
        k.queue()
        self.assertEqual(k.s["held"], 0)

    def test_reset_when_nothing_is_payable(self):
        k = keeper()
        k.s["held"] = 3
        k.call = lambda who, contract, fn, *a, send=True: 0
        k.queue()
        self.assertEqual(k.s["held"], 0)


if __name__ == "__main__":
    unittest.main()
