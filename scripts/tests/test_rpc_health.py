"""Ethereum RPC losses are reported before the quorum breaks: python3 -m unittest discover -s scripts/tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper as kp  # noqa: E402

RPCS = [f"https://rpc{i}.example/x" for i in range(6)]


def keeper():
    k = object.__new__(kp.Keeper)
    k.t = {"rpcs": RPCS, "min_rpcs": 3}
    k.s = {"round": 1}
    k.codes, k.logs = set(), []
    k.log = lambda level, msg: k.logs.append((level, msg))
    return k


def check(k, live, now, round_=None):
    k.s["round"] = round_ if round_ is not None else k.s["round"] + 1
    k.codes = set()
    k.rpc_health(live, now)
    return k.codes, k.logs[-1] if k.logs else None


class RpcHealth(unittest.TestCase):
    def test_all_up_is_silent(self):
        k = keeper()
        self.assertEqual(check(k, RPCS, 1000), (set(), None))

    def test_one_down_is_a_warning_then_an_alert_after_6h(self):
        k = keeper()
        codes, last = check(k, RPCS[1:], 1000)
        self.assertEqual(codes, set())
        self.assertEqual(last[0], "WARN")
        codes, last = check(k, RPCS[1:], 1000 + kp.RPC_DOWN_ALONE)
        self.assertEqual(codes, {"rpc.down"})
        self.assertIn("rpc0.example (360 min)", last[1])

    def test_a_recovered_rpc_restarts_its_clock(self):
        k = keeper()
        check(k, RPCS[1:], 1000)
        check(k, RPCS, 2000)
        codes, _ = check(k, RPCS[1:], 1000 + kp.RPC_DOWN_ALONE)
        self.assertEqual(codes, set())

    def test_two_down_alert_at_once(self):
        codes, last = check(keeper(), RPCS[2:], 1000)
        self.assertEqual(codes, {"rpc.down"})
        self.assertIn("4/6 Ethereum RPCs answer (quorum 3)", last[1])

    def test_at_the_quorum_is_urgent(self):
        self.assertEqual(check(keeper(), RPCS[3:], 1000)[0], {"rpc.low"})
        self.assertEqual(check(keeper(), RPCS[5:], 1000)[0], {"rpc.low"})

    def test_reported_once_per_round(self):
        k = keeper()
        check(k, RPCS[3:], 1000)
        k.codes = set()
        k.rpc_health(RPCS[3:], 1000)  # second pin_block of the same round
        self.assertEqual(k.codes, set())

    def test_codes_are_in_the_catalogue(self):
        import alert
        self.assertEqual(alert.CATALOG["rpc.low"][0], alert.URGENT)
        self.assertEqual(alert.CATALOG["rpc.down"][0], alert.WATCH)


class Disagreement(unittest.TestCase):
    def test_names_the_odd_rpc_and_the_differing_field(self):
        a = {"number": "0xbce314", "hash": "0x86ab12cd34ef", "timestamp": "0x1"}
        b = dict(a, hash="0x1f00e4aa99bb")
        got = {RPCS[0]: a, RPCS[1]: a, RPCS[2]: b}
        self.assertEqual(kp.disagreement(got),
                         "hash 0x86ab12cd34: rpc0.example, rpc1.example; hash 0x1f00e4aa99: rpc2.example")

    def test_pin_block_reads_again_once(self):
        k = keeper()
        calls = []

        def pin():
            calls.append(1)
            if len(calls) == 1:
                raise kp.Disagreement("eth_getBlockByNumber: RPCs disagree")
            return "pinned"
        k._pin_block = pin
        kp.PIN_RETRY_SECS, saved = 0, kp.PIN_RETRY_SECS
        try:
            self.assertEqual(k.pin_block(), "pinned")
        finally:
            kp.PIN_RETRY_SECS = saved
        self.assertEqual(k.logs[-1][0], "WARN")


if __name__ == "__main__":
    unittest.main()
