"""The settlement without people (auto.py): what makes it stop."""
import json
import os
import sys
import time
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import alert  # noqa: E402
import auto  # noqa: E402
import keeper  # noqa: E402

ONE = auto.ONE


class Position(unittest.TestCase):
    def check(self, quote=604110, price=604110, age=60, **views):
        k = auto.Auto.__new__(auto.Auto)
        k.d, k.c = {"bond": "B"}, {"privateCreditAdapter": "P", "etherfuseAdapter": "E", "oracle": "O", "vault": "V"}
        k.codes, k.log = set(), lambda *a: None
        k.settler, k.s = "s", {}
        chain = {"units": "0", "bonds": "5", "bonds_in_transit": "0",
                 "lastprice": price and {"price": str(price), "timestamp": str(int(time.time()) - age)}, **views}
        k.view = lambda cid, fn, *a: chain[fn]
        said = {"side_effect": quote} if isinstance(quote, Exception) else {"return_value": (quote, 0, 5)}
        with mock.patch.object(keeper, "bond_quote", **said):
            k.position()
        return k

    def test_all_well(self):
        k = self.check()
        self.assertIsNone(k.why)
        self.assertEqual(k.nav["price"], ONE)

    def test_what_stops_it(self):
        for what, over in (("fund shares", {"units": "1"}), ("no price", {"price": None}), ("not Etherfuse's", {"price": 616192}),
                           ("not Etherfuse's", {"price": 597000}), ("old", {"age": 37 * 3600}),
                           ("not be verified", {"quote": keeper.BondQuote("bond.stale", "x")})):
            k = self.check(**over)
            self.assertIn(what, k.why)
            self.assertIsNone(k.nav)
            self.assertEqual((k.settle_hold(), k.watch_hold()), (k.why, k.why))
            self.assertTrue(k.codes <= set(alert.CATALOG))

    def test_no_bond_needs_no_price(self):
        self.assertIsNone(self.check(bonds="0", price=None).why)

    def test_the_settler_does_nothing_in_doubt(self):
        k = self.check(price=616192)
        k.call = mock.Mock()
        k.settle()
        k.call.assert_not_called()

    def test_the_settler_refuses_another_value(self):
        k = self.check()
        k.call, k.tolerance_bps, k.dry = mock.Mock(), 10, False
        k.track_proposal = k.proposed = lambda: 1_002 * ONE
        k.valuation = lambda price: {"total": 1_000 * ONE, "liquid": 0}
        with mock.patch("epochs.time.sleep"):
            k.settle()
        k.call.assert_not_called()
        self.assertEqual(k.codes, {"valuation.mismatch"})

    def test_refused_once_the_partner_is_live(self):
        with mock.patch("builtins.open", mock.mock_open(read_data=json.dumps({"partner": {"status": "live"}}))):
            with self.assertRaises(SystemExit):
                auto.Auto(mock.Mock(role="keeper"))


if __name__ == "__main__":
    unittest.main()
