"""A valuation is proposed only in a round that verified the fund NAV and the Safe (the rounds: test_epochs.py): python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper as kp  # noqa: E402


def keeper(codes=(), failed=(), recon=True, treasury=True):
    k = object.__new__(kp.Keeper)
    k.codes, k.failed, k.recon_checked = set(codes), set(failed), recon
    k.treasury = {"safe": "0x" + "11" * 20} if treasury else None
    k.s, k.dry, k.logs, k.nav = {}, False, [], None
    k.log = lambda level, msg: k.logs.append((level, msg))
    return k


class SettleHold(unittest.TestCase):
    def test_a_clean_round_does_not_hold(self):
        self.assertIsNone(keeper().settle_hold())

    def test_a_fall_being_confirmed_holds(self):
        self.assertIn("price.held", keeper(codes={"price.held"}).settle_hold())

    def test_nav_read_failure_and_safe_gap_hold(self):
        for codes in ({"nav.read"}, {"recon.small"}, {"recon.gap"}, {"feed.halted"}):
            self.assertIsNotNone(keeper(codes=codes).settle_hold(), codes)

    def test_failed_steps_and_unreconciled_safe_hold(self):
        self.assertIn("partner failed", keeper(failed={"partner"}).settle_hold())
        self.assertIn("not reconciled", keeper(recon=False).settle_hold())
        self.assertIsNone(keeper(recon=False, treasury=False).settle_hold())

    def test_unrelated_alerts_do_not_hold(self):
        self.assertIsNone(keeper(codes={"partner.allowance", "health.error"}, failed={"bond_relay"}).settle_hold())


class UnpushedFall(unittest.TestCase):
    """A fall the oracle refused (min_interval #4016, or any error) leaves the old, higher price in force: the
    valuation waits for it. A refused rise does not hold: the price in force is then the lower one."""

    def pushing(self, price, err):
        k = keeper()
        k.s.update({"last_log_count": 1, "pending": {"price": price, "round": 0, "block": 1}, "last_pushed": None,
                    "round": 1})
        k.price_hold, k.refresh, k.reporter, k.reporter_key, k.c = None, 3600, "R", "agv-reporter", {"oracle": "O"}
        views = {"is_halted": False, "lastprice": {"price": 10 ** 7, "timestamp": 100}, "pending_price": None,
                 "feed_config": {"max_deviation_bps": 300}}
        k.view = lambda contract, fn, *a: views[fn]
        k.alert = lambda code, msg: k.codes.add(code)

        def call(who, contract, fn, *a, send=True):
            if fn == "set_price":
                raise RuntimeError(err)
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

    def test_refused_rise_does_not_hold(self):
        k = self.pushing(10 ** 7 + 1_000, "Error(Contract, #4016)")
        self.assertIsNone(k.settle_hold())


if __name__ == "__main__":
    unittest.main()
