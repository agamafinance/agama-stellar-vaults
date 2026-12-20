"""Tests for scripts/activity.py: python3 -m unittest discover -s scripts/tests"""
import json
import os
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import activity  # noqa: E402
import alert  # noqa: E402

VAULT = "CVAULT" + "A" * 50
ALICE = "GALICE" + "B" * 50
BOB = "GBOB" + "C" * 52


def sym(s):
    return {"symbol": s}


def addr(a):
    return {"address": a}


def m(**kw):
    return {"map": [{"key": sym(k), "val": {"i128" if k != "id" else "u64": str(v)}} for k, v in kw.items()]}


def raw(topics, value, tx="ab" * 32):
    """A fake RPC event whose base64 blobs are the JSON itself (decode is mocked to parse them back)."""
    return {"topic": [json.dumps(t) for t in topics], "value": json.dumps(value), "txHash": tx,
            "ledgerClosedAt": "2026-12-20T14:00:00Z"}


def fake_decode(blobs):
    return [json.loads(b) for b in blobs]


E = 10 ** 7
EVENTS = [
    raw([sym("deposit"), addr(ALICE), addr(ALICE), addr(ALICE)], m(assets=50_000 * E, shares=49_900 * E)),
    raw([sym("mint"), addr(ALICE)], m(amount=49_900 * E)),
    raw([sym("deposit"), addr(BOB), addr(BOB), addr(BOB)], m(assets=200 * E, shares=199 * E)),
    raw([sym("redeem_requested"), addr(BOB)], m(id=0, shares=150 * E)),
    raw([sym("redeem_processed"), addr(BOB)], m(assets=151 * E, id=0, shares=150 * E)),
    raw([sym("burn"), addr(VAULT)], m(amount=150 * E)),
    raw([sym("claimed"), addr(BOB)], m(assets=151 * E)),
]


class Activity(unittest.TestCase):
    def setUp(self):
        p = mock.patch.object(activity, "decode", side_effect=fake_decode)
        p.start()
        self.addCleanup(p.stop)

    def test_simplify(self):
        evs = activity.simplify(EVENTS, VAULT)
        self.assertEqual([e["kind"] for e in evs],
                         ["deposit", "deposit", "redeem_requested", "redeem_processed", "claimed"])
        self.assertEqual(evs[0], {"kind": "deposit", "who": ALICE, "tx": "ab" * 32, "t": "2026-12-20T14:00:00Z",
                                  "usdc": 50_000.0, "agusd": 49_900.0})
        self.assertEqual(evs[3]["usdc"], 151.0)

    def test_holder_burn_is_kept(self):
        evs = activity.simplify([raw([sym("burn"), addr(BOB)], m(amount=5 * E))], VAULT)
        self.assertEqual(evs[0]["agusd"], 5.0)

    def test_big_deposit_message(self):
        ev = activity.simplify(EVENTS[:1], VAULT)[0]
        text = activity.big_message(ev, 1.002, "testnet", "Agama testnet")
        self.assertTrue(text.startswith("💰 Dépôt · Agama testnet\n50 000.00 USDC déposés par GALI…BBBB"))
        self.assertIn("stellar.expert/explorer/testnet/tx/" + "ab" * 32, text)

    def test_big_exit_request_is_valued_at_the_share_price(self):
        ev = {"kind": "redeem_requested", "who": BOB, "agusd": 20_000.0, "tx": "x"}
        self.assertEqual(activity.value(ev, 1.01), 20_200.0)
        self.assertIn("≈ 20 200.00 USDC", activity.big_message(ev, 1.01, "testnet", "Agama testnet"))

    def test_exit_request_says_whether_it_is_already_paid(self):
        req = {"kind": "redeem_requested", "who": BOB, "agusd": 1_200.0, "tx": "x"}
        done = {"kind": "redeem_processed", "who": BOB, "agusd": 1_200.0, "usdc": 1_199.68, "tx": "y"}
        other = {"kind": "redeem_processed", "who": ALICE, "agusd": 1_200.0, "usdc": 1_199.68, "tx": "z"}
        self.assertTrue(activity.paid_later(req, [req, done]))
        self.assertFalse(activity.paid_later(req, [req, other]))
        self.assertIn(activity.PAID, activity.big_message(req, 1.0, "testnet", "Agama testnet", True))
        waiting = activity.big_message(req, 1.0, "testnet", "Agama testnet")
        self.assertIn("dès qu'il y a assez d'USDC en caisse", waiting)
        self.assertNotIn("reviendront", waiting)

    def test_digest(self):
        evs = activity.simplify(EVENTS, VAULT)
        text = activity.digest(evs, 0, 3600, 1.0, {"total": 50_100.0, "queue_shares": 0}, "Agama testnet")
        self.assertIn("Période : 1 h 00", text)
        self.assertIn("Dépôts : 2, total 50 200.00 USDC", text)
        self.assertIn("  • GALI…BBBB : 50 000.00 USDC", text)
        self.assertIn("Demandes de rachat : 1, total 150.00 agUSD", text)
        self.assertIn("Rachats traités : 1, total 151.00 USDC", text)
        self.assertIn("Entrées 50 200.00 USDC, demandes de sortie ≈ 150.00 USDC", text)
        self.assertIn("Valeur du vault maintenant : 50 100.00 USDC", text)
        self.assertNotIn("brûlés", text)


    def test_daily_recap(self):
        day = activity.new_day(0, {"total": 1000.0, "supply": 1000.0})
        activity.add_day(day, activity.simplify(EVENTS, VAULT), 1.0)
        text = activity.daily(day, 86400, {"total": 51_060.0, "supply": 50_900.0, "queue_shares": 0}, "Agama testnet")
        self.assertTrue(text.startswith("🗓️ Récap 1 j 0 h · Agama testnet"))
        self.assertIn("Entré : 50 200.00 USDC (2 dépôts, 2 déposants)", text)
        self.assertIn("Sorti : 151.00 USDC (1 rachat payé)", text)
        self.assertIn("Solde net : +50 049.00 USDC", text)
        self.assertIn("Valeur du vault : 1 000.00 USDC → 51 060.00 USDC (+50 060.00 USDC)", text)
        self.assertIn("dont flux +50 049.00 USDC, rendement +11.00 USDC", text)


class Main(unittest.TestCase):
    """One run end to end with the RPC and Telegram mocked."""

    def run_main(self, events, st, big="10000", now=10_000):
        d = tempfile.mkdtemp()
        dep, state = os.path.join(d, "dep.json"), os.path.join(d, "st.json")
        json.dump({"network": "testnet", "contracts": {"vault": VAULT}}, open(dep, "w"))
        json.dump(st, open(state, "w"))
        posts = []

        def rpc(url, method, params):
            if method == "getLatestLedger":
                return {"sequence": 500}
            return {"events": events, "cursor": f"{(600 << 32)}-1", "latestLedger": 600}

        with mock.patch.object(activity, "rpc", side_effect=rpc), \
                mock.patch.object(activity, "decode", side_effect=fake_decode), \
                mock.patch.object(alert, "post", side_effect=lambda t, silent=False: posts.append((t, silent)) or True), \
                mock.patch.object(activity.time, "time", return_value=now), \
                mock.patch.dict(os.environ, {"ACTIVITY_BIG_USDC": big}), \
                mock.patch.object(sys, "argv", ["activity.py", "--deployment", dep, "--state", state]):
            activity.main()
        return posts, json.load(open(state))

    def test_first_run_starts_now(self):
        posts, st = self.run_main(EVENTS, {})
        self.assertEqual((posts, st["cursor"], st["events"]), ([], 500, []))

    def test_big_deposit_at_once_and_digest_after_the_hour(self):
        st = {"vault": VAULT, "cursor": 400, "events": [], "since": 9_000, "day": activity.new_day(9_000, {})}
        posts, st = self.run_main(EVENTS, st)
        self.assertEqual(len(posts), 1)
        self.assertFalse(posts[0][1])  # with sound
        self.assertEqual(len(st["events"]), 5)
        posts, st = self.run_main([], st, now=12_700)
        self.assertEqual(len(posts), 1)
        self.assertTrue(posts[0][1])  # the digest is silent
        self.assertEqual(st["events"], [])

    def test_daily_recap_is_sent_even_on_a_quiet_day(self):
        st = {"vault": VAULT, "cursor": 400, "events": [], "since": 9_000,
              "day": activity.new_day(0, {})}
        posts, st = self.run_main([], st, now=90_000)
        self.assertEqual(len(posts), 1)
        self.assertIn("Entré : 0.00 USDC (0 dépôt, 0 déposant)", posts[0][0])
        self.assertEqual(st["day"]["since"], 90_000)

    def test_quiet_hour_sends_nothing(self):
        posts, st = self.run_main([], {"vault": VAULT, "cursor": 400, "events": [], "since": 0,
                                       "day": activity.new_day(0, {})})
        self.assertEqual(posts, [])
        self.assertEqual(st["since"], 10_000)

    def test_redeployed_vault_starts_over(self):
        posts, st = self.run_main(EVENTS, {"vault": "COLD", "cursor": 1, "events": [{"kind": "deposit"}], "since": 0})
        self.assertEqual((posts, st["events"], st["cursor"]), ([], [], 500))


if __name__ == "__main__":
    unittest.main()
