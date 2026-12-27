"""The closed launch's monitoring: what each change raises, and what a round that could not read does."""
import copy
import io
import json
import os
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, os.path.dirname(__file__))
import alert  # noqa: E402
import monitor  # noqa: E402
import test_alert  # noqa: E402

ONE = monitor.ONE
D = {"network": "mainnet", "owner": "GO", "ownerSigners": ["A", "B", "C"], "ownerThreshold": 2,
     "settlerSigners": ["A", "B", "C"], "settlerThreshold": 2, "wasm": {"vault": "1"},
     "settings": {"vault get_owner": "GO", "vault paused": False, "etherfuseAdapter bonds": "100", "privateCreditAdapter bridge": {"mint_recipient": "safe"}},
     "treasury": {"watched": {"Safe threshold": 2, "Safe nonce": 0}}}
MS = {"signers": {"A": 1, "B": 1, "C": 1, "GO": 0}, "thresholds": [2, 2, 2]}
OK = {"settings": copy.deepcopy(D["settings"]), "wasm": {"vault": "1"}, "max_cap": 0, "usdc": 160 * ONE, "liquid": 160 * ONE,
      "live": 175 * ONE, "invested": 15 * ONE, "bond_price": {"timestamp": 1000}, "now": 2000, "supply": 160 * ONE, "assets": 160 * ONE, "ttl": {"vault": 2_000_000}, "sequence": {"owner": 7}, "pending": 0, "multisig": {"owner": MS, "settler": MS}, "xlm": {"owner": 5.0},
      "min_xlm": 1.5, "ethereum": {"Safe threshold": 2, "Safe nonce": 0}}


class Judge(unittest.TestCase):
    def found(self, **over):
        return monitor.judge(D, {**copy.deepcopy(OK), **over})

    def test_all_well(self):
        self.assertEqual(self.found(), [])

    def test_each_change_is_named(self):
        weak, extra = {**MS, "thresholds": [1, 1, 1]}, {**MS, "signers": {**MS["signers"], "D": 1}}
        for code, what, over in (
                ("closed.changed", "vault get_owner", {"settings": {**D["settings"], "vault get_owner": "GX"}}),
                ("closed.changed", "privateCreditAdapter bridge",
                 {"settings": {**D["settings"], "privateCreditAdapter bridge": {"mint_recipient": "thief"}}}),
                ("closed.changed", "vault paused", {"settings": {k: v for k, v in D["settings"].items() if k != "vault paused"}}),
                ("closed.changed", "vault code", {"wasm": {"vault": "9"}}),
                ("closed.changed", "owner thresholds", {"multisig": {"owner": weak, "settler": MS}}),
                ("closed.changed", "settler signers", {"multisig": {"owner": MS, "settler": extra}}),
                ("closed.changed", "Safe nonce", {"ethereum": {"Safe threshold": 2, "Safe nonce": 1}}),
                ("closed.open", "max_cap", {"max_cap": 1}), ("closed.short", "the vault holds", {"usdc": 159 * ONE}),
                ("closed.short", "the vault holds", {"liquid": 0}),
                ("closed.short", "the vault holds", {"invested": 14 * ONE}),
                ("bond.late", "the bond price", {"now": 1001 + monitor.BOND_LATE}),
                ("bond.late", "the bond price", {"now": 1001 + 3 * monitor.BOND_LATE, "live": None, "invested": 0}),
                ("bond.halted", "the bond feed", {"bond_price": None, "live": None, "invested": 0}), ("closed.request", "", {"pending": ONE, "pending_since": 2000 - 3601}),
                ("closed.deposit", "", {"deposits": ONE, "deposits_since": 2000 - 3601}),
                ("xlm.low", "", {"xlm": {"owner": 1.0}})):
            got = self.found(**over)
            self.assertEqual([c for c, _ in got], [code], over)
            self.assertTrue(got[0][1].startswith(what), got)
            self.assertIn(code, alert.CATALOG)

    def test_against_the_round_before(self):
        before = {"assets": 160 * ONE, "supply": 160 * ONE, "sequence": {"owner": 7}}
        self.assertEqual(self.found(before=before), [])
        self.assertEqual(self.found(before=None), [])
        self.assertEqual(self.found(before=before, assets=1603 * ONE // 10), [])  # +19 bps
        for assets in (159 * ONE, 161 * ONE):
            self.assertEqual([c for c, _ in self.found(before=before, assets=assets)], ["share.moved"])
        # money in at the same price is not a move
        self.assertEqual(self.found(before=before, assets=320 * ONE, supply=320 * ONE), [])
        got = self.found(before=before, sequence={"owner": 9})
        self.assertEqual(got, [("key.used", "owner: 2 transaction(s) since the last round")])

    def test_expiry_and_app(self):
        self.assertEqual([c for c, _ in self.found(ttl={"vault": monitor.TTL_LOW - 1})], ["ttl.low"])
        self.assertEqual([c for c, _ in self.found(app="x: HTTPError 500")], ["app.down"])
        for c in ("ttl.low", "app.down", "share.moved", "key.used", "machine.down"):
            self.assertIn(c, alert.CATALOG)

    def test_a_recent_request_is_not_an_alert(self):
        self.assertEqual(self.found(pending=ONE, pending_since=1990, deposits=ONE, deposits_since=1990), [])

    def test_one_side_unread_does_not_hide_the_other(self):
        only = {k: v for k, v in OK.items() if k == "ethereum"}
        self.assertEqual(monitor.judge(D, only), [])
        self.assertEqual(len(monitor.judge(D, {"ethereum": {"Safe threshold": 1, "Safe nonce": 0}})), 1)

    def test_the_mainnet_file_expects_every_setting_read(self):
        with open(os.path.join(os.path.dirname(__file__), "../../deployments/mainnet.json")) as f:
            d = json.load(f)
        self.assertEqual(set(monitor.settings(d, lambda *a: None)), set(d["settings"]))
        self.assertIsNone(d["settings"]["oracle fund share price"])


class Round(unittest.TestCase):
    def run_main(self, stellar, ethereum):
        f = tempfile.NamedTemporaryFile("w", suffix=".json", delete=False)
        json.dump(D, f)
        f.close()
        out = io.StringIO()
        with mock.patch.object(monitor, "read_stellar", side_effect=stellar), \
                mock.patch.object(monitor, "read_ethereum", side_effect=ethereum), \
                mock.patch.object(monitor, "app_down", return_value=None), \
                mock.patch.object(sys, "argv", ["monitor.py", "--deployment", f.name]), mock.patch.object(sys, "stdout", out):
            return monitor.main(), out.getvalue()

    def test_exit_codes(self):
        fine = {k: v for k, v in OK.items() if k != "ethereum"}
        self.assertEqual(self.run_main([copy.deepcopy(fine)], [OK["ethereum"]])[0], 0)
        code, out = self.run_main([{**copy.deepcopy(fine), "max_cap": 1}], RuntimeError("525"))
        self.assertEqual(code, monitor.BLIND)
        self.assertIn("Ethereum not read", out)
        self.assertIn("[closed.open]", out)


class Alerts(test_alert.Base):
    def test_a_second_change_is_not_a_reminder_of_the_first(self):
        first = 'ALERT [closed.changed] vault guardian: "X", expected "G"'
        self.tee("monitor", [first])
        self.tee("monitor", [first, "ALERT [closed.changed] owner thresholds: [1], expected [2]"])
        self.assertEqual(len(self.posts), 2)
        self.assertIn("owner thresholds", self.posts[1][0])

    def test_a_blind_round_resolves_nothing(self):
        self.tee("monitor", ['ALERT [closed.changed] vault guardian: "X", expected "G"'])
        for _ in range(3):
            self.tee("monitor", ["ALERT [health.error] monitor, Stellar not read: timeout"])
        self.assertFalse([p for p in self.posts if "Résolu" in p[0]])
        for _ in range(2):
            self.tee("monitor", ["INFO monitor: 0 problem(s)"])
        self.assertTrue([p for p in self.posts if "Résolu" in p[0]])

    def test_an_unverified_round_does_not_close_a_signature_request(self):
        with mock.patch.object(alert, "post_file", return_value=True):
            self.tee("watch", ["ALERT [settle.sign] settle-0000000a.xdr: 1 USDC proposed"])
            for _ in range(3):
                self.tee("watch", ["ALERT [settle.failed] settle: 1 USDC proposed: not verified"])
        self.assertFalse([p for p in self.posts if "attend vos signatures" in p[0] and "Résolu" in p[0]])


if __name__ == "__main__":
    unittest.main()
