"""The partner cycle never sends a Stellar booking twice, and books whole fills only:
python3 -m unittest discover -s scripts/tests"""
import hashlib
import json
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import partner_cycle as pc  # noqa: E402

HASH = "0x" + "ab" * 32
OTHER = "0x" + "cd" * 32


def fill_log(bid, ask, assets, shares, tx="0xt"):
    words = [bid[2:], ask[2:], f"{assets:064x}", f"{shares:064x}", f"{10_000:064x}"]
    return {"topics": [pc.ORDER_FILLED], "data": "0x" + "".join(words), "transactionHash": tx}


def cycle(events=None, events_error=None, booked=False):
    """A Cycle with the Stellar calls recorded and the adapter's events given. `booked`: the adapter's
    `order_booked` view."""
    c = object.__new__(pc.Cycle)
    c.sent, c.args, c.saves = [], [], 0

    def stellar(fn, *args, send=True):
        if fn == "order_booked":
            return "true" if booked else "false"
        c.sent.append((fn, send))
        c.args.append(args)
        return ""

    def adapter_events(kind, start):
        if events_error:
            raise events_error
        return [v for k, v in (events or []) if k == kind]

    def save():
        c.saves += 1
    c.stellar, c.adapter_events, c.save = stellar, adapter_events, save
    c.ledger = lambda: 1234
    return c


class Fills(unittest.TestCase):
    def test_partial_fills_add_up(self):
        logs = [fill_log(HASH, OTHER, 60, 59, "0x1"), fill_log(OTHER, OTHER, 5, 5), fill_log(HASH, OTHER, 40, 39, "0x2")]
        self.assertEqual(pc.fill_sum(logs, HASH, pc.BID), (100, 98, "0x2"))
        self.assertEqual(pc.fill_sum(logs, HASH, pc.ASK), (0, 0, None))

    def find(self, logs, o, side):
        c = object.__new__(pc.Cycle)
        c.p, c.rpc, c.save = {"matchingEngine": "0xengine"}, "rpc", lambda: None

        def run(*a, **k):
            return "100" if a[1] == "block-number" else json.dumps(logs)
        with mock.patch.object(pc, "run", side_effect=run):
            return c.find_fill(side, o)

    def test_whole_order_is_booked(self):
        o = {"hash": HASH, "postBlock": 90, "ausd": 100}
        self.assertEqual(self.find([fill_log(HASH, OTHER, 60, 59), fill_log(HASH, OTHER, 40, 39, "0x9")], o, pc.BID),
                         (100, 98))
        self.assertEqual(o["fillTx"], "0x9")

    def test_short_fill_is_not_booked(self):
        o = {"hash": HASH, "postBlock": 90, "units": 50}
        with self.assertRaisesRegex(RuntimeError, "add up to 30, the order is 50"):
            self.find([fill_log(OTHER, HASH, 30, 30)], o, pc.ASK)
        self.assertNotIn("fillTx", o)


class Subscription(unittest.TestCase):
    def order(self, **kw):
        return {"hash": HASH, "usdc7": 1_000_0000000, "shares": 998_000000, "confirmed": False, **kw}

    def test_first_send_saves_the_ledger_before_sending(self):
        c, o = cycle(), self.order()
        with mock.patch.object(pc, "log"):
            c.book_subscription(o)
        self.assertEqual(c.sent, [("confirm_subscription", False), ("confirm_subscription", True)])
        self.assertEqual(o["confirmFrom"], 1234)
        self.assertTrue(o["confirmed"])
        self.assertGreaterEqual(c.saves, 1)
        # the order hash is the adapter's replay key
        self.assertEqual(c.args[-1][-2:], ("--order", HASH.removeprefix("0x")))

    def test_booked_order_is_not_sent_again(self):
        c, o = cycle(booked=True), self.order()
        with mock.patch.object(pc, "log"):
            c.book_subscription(o)
        self.assertEqual(c.sent, [])
        self.assertTrue(o["confirmed"])

    def test_landed_unrecorded_is_not_sent_again(self):
        o = self.order(confirmFrom=1000)
        c = cycle(events=[("subscription_confirmed", {"usdc": str(o["usdc7"]), "units": str(o["shares"])})])
        with mock.patch.object(pc, "log"):
            c.book_subscription(o)
        self.assertEqual(c.sent, [])
        self.assertTrue(o["confirmed"])

    def test_other_booking_does_not_count(self):
        o = self.order(confirmFrom=1000)
        c = cycle(events=[("subscription_confirmed", {"usdc": str(o["usdc7"]), "units": "1"})])
        with mock.patch.object(pc, "log"):
            c.book_subscription(o)
        self.assertEqual(c.sent[-1], ("confirm_subscription", True))

    def test_unknown_stops_with_its_own_code(self):
        c, o = cycle(events_error=RuntimeError("startLedger must be between")), self.order(confirmFrom=1000)
        with self.assertRaises(pc.Coded) as ctx:
            c.book_subscription(o)
        self.assertEqual(ctx.exception.code, "partner.booking")
        self.assertEqual(c.sent, [])
        self.assertFalse(o["confirmed"])


class Redemption(unittest.TestCase):
    MSG = {"message": "0x" + "11" * 40, "attestation": "0x" + "22" * 65}

    def digest(self):
        return hashlib.sha256(bytes.fromhex(self.MSG["message"][2:])).hexdigest()

    def test_landed_unrecorded_is_not_sent_again(self):
        r = {"units": 5, "burnTx": "0xburn", "receiveFrom": 1000}
        c = cycle(events=[("redemption_received", {"message_hash": self.digest()})])
        with mock.patch.object(pc, "log"):
            c.receive(r, self.MSG)
        self.assertEqual(c.sent, [])

    def test_state_without_marker_recovers_from_a_used_nonce(self):
        r = {"units": 5, "burnTx": "0xburn"}
        c = cycle(events=[("redemption_received", {"message_hash": self.digest()})])
        sent = c.stellar

        def refuse(fn, *a, send=True):
            sent(fn, *a, send=send)
            raise RuntimeError("Error(Contract, #...) nonce already used")
        c.stellar = refuse
        with mock.patch.object(pc, "log"):
            c.receive(r, self.MSG)
        self.assertEqual(c.sent, [("receive_redemption", False)])

    def test_a_real_refusal_is_raised(self):
        c = cycle(events=[])
        c.stellar = mock.Mock(side_effect=RuntimeError("ExceedsUnits"))
        with self.assertRaisesRegex(RuntimeError, "ExceedsUnits"):
            c.receive({"units": 5, "burnTx": "0xburn"}, self.MSG)

    def test_first_send_saves_the_ledger(self):
        r = {"units": 5, "burnTx": "0xburn"}
        c = cycle()
        c.receive(r, self.MSG)
        self.assertEqual(r["receiveFrom"], 1234)
        self.assertEqual(c.sent, [("receive_redemption", False), ("receive_redemption", True)])


class Events(unittest.TestCase):
    def test_fields_of_the_named_kind(self):
        raw = [{"topic": ["t1"], "value": "v1"}, {"topic": ["t2"], "value": "v2"}]
        decoded = [{"symbol": "dispatched"}, {"symbol": "subscription_confirmed"},
                   {"map": [{"key": {"symbol": "amount"}, "val": {"i128": "5"}}]},
                   {"map": [{"key": {"symbol": "units"}, "val": {"i128": "7"}},
                            {"key": {"symbol": "usdc"}, "val": {"i128": "70"}}]}]
        with mock.patch.object(pc.activity, "decode", return_value=decoded):
            self.assertEqual(pc.event_fields(raw, "subscription_confirmed"), [{"units": "7", "usdc": "70"}])


if __name__ == "__main__":
    unittest.main()
