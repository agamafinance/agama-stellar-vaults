"""XLM: balances of every signing account, the network's rent rate, extensions put off while it is out of proportion.
python3 -m unittest discover -s scripts/tests"""
import json
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper as kp  # noqa: E402

TARGET = 3_000_000_000


def settings(fill):
    return {"updated_entry": [
        {"contract_ledger_cost_v0": {"rent_fee1_kb_soroban_state_size_low": "-17000",
                                     "rent_fee1_kb_soroban_state_size_high": "10000",
                                     "soroban_state_rent_fee_growth_factor": 5000,
                                     "soroban_state_target_size_bytes": str(TARGET)}},
        {"live_soroban_state_size_window": [str(int(TARGET * fill))] * 30}]}


def keeper(net="mainnet"):
    k = object.__new__(kp.Keeper)
    k.net, k.dry, k.caller, k.reporter, k.min_xlm = net, False, "agv-keeper", "GREPORTER", 50.0
    k.accounts = {"reporter": "GREPORTER", "valuationManager": "GVM", "settler": "GSETTLER"}
    k.c, k.s, k.status, k._rent = {"vault": "CVAULT"}, {"last_ttl": 0}, {}, None
    k.alerts, k.logs = [], []
    k.alert = lambda code, msg: k.alerts.append((code, msg))
    k.log = lambda level, msg: k.logs.append((level, msg))
    return k


class Rate(unittest.TestCase):
    def test_curve(self):
        self.assertEqual(kp.rent_rate(settings(0.55))[0], 1000)
        self.assertAlmostEqual(kp.rent_rate(settings(0.9))[0], 7300, delta=1)
        self.assertAlmostEqual(kp.rent_rate(settings(1.0))[0], 10_000, delta=1)
        self.assertAlmostEqual(kp.rent_rate(settings(1.02))[0], 2_710_000, delta=100)


class Checks(unittest.TestCase):
    def run_rent(self, k, fill):
        with mock.patch.object(kp, "sh", return_value=json.dumps(settings(fill))):
            k.check_rent()

    def test_rent_alert(self):
        for net, fill, codes in (("mainnet", 0.55, []), ("mainnet", 0.91, ["network.rent"]), ("testnet", 1.02, [])):
            k = keeper(net)
            self.run_rent(k, fill)
            self.assertEqual([c for c, _ in k.alerts], codes)

    def test_a_dry_settler_alerts(self):
        bal = {"GREPORTER": 900, "GVM": 800, "GSETTLER": 12}
        k = keeper()
        fetch = lambda cmd, **kw: json.dumps(  # noqa: E731
            {"entries": [{"val": {"account": {"balance": str(bal[cmd[-1]] * kp.ONE)}}}]})
        with mock.patch.object(kp, "sh", side_effect=fetch):
            k.check_xlm()
        self.assertEqual(len(k.alerts), 1)
        self.assertEqual(k.alerts[0][0], "xlm.low")
        self.assertIn("settler 12.00", k.alerts[0][1])
        self.assertNotIn("reporter", k.alerts[0][1])


class Extensions(unittest.TestCase):
    def extended(self, fill, days):
        k = keeper()
        k.s["last_ttl"] = kp.time.time() - days * 86_400
        sent = []

        def sh(cmd, **kw):
            if cmd[1] == "network":
                if fill is None:
                    raise RuntimeError("down")
                return json.dumps(settings(fill))
            if cmd[1] == "ledger":
                return json.dumps({"entries": [{"val": {"contract_data": {"val": {"contract_instance": {
                    "executable": {"wasm": "ab" * 32}}}}}}]})
            sent.append(cmd)
            return ""

        with mock.patch.object(kp, "sh", side_effect=sh):
            k.ttl()
        return len(sent)

    def test_put_off_only_while_dear_and_with_margin(self):
        self.assertEqual(self.extended(1.02, 0.5), 0)  # done today
        self.assertEqual(self.extended(0.55, 2), 2)    # instance and Wasm
        self.assertEqual(self.extended(1.02, 2), 0)    # dear, 58 days left
        self.assertEqual(self.extended(1.02, 31), 2)   # dear, but under 30 days left
        self.assertEqual(self.extended(None, 2), 2)    # rate unknown: extend


if __name__ == "__main__":
    unittest.main()
