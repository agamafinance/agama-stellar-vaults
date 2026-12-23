"""Settlements signed by a multisig settler: what the watchdog prepares, what the signers' tool refuses."""
import copy
import os
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, os.path.dirname(__file__))
import alert  # noqa: E402
import epochs  # noqa: E402
import settle_ms  # noqa: E402
import test_alert  # noqa: E402
from test_epochs import ALICE, BOB, DAY, ONE, Base  # noqa: E402

SETTLER, VAULT = "GSETTLER", "CVAULT"


class Prepare(Base):
    def multisig(self, **kw):
        c = self.setup(**kw)
        self.seq, self.built, self.dir = 7, [], tempfile.mkdtemp()

        def build(net, account, vault, total, mode, picks, now):
            self.built.append((total, mode, picks))
            n = len(self.built)
            return {"xdr": f"XDR{n}", "hash": f"{n:08x}" + "0" * 56, "seq": self.seq + 1, "expires": now + DAY}
        for p in (mock.patch.object(settle_ms, "build", side_effect=build),
                  mock.patch.object(settle_ms, "sequence", side_effect=lambda *a: self.seq)):
            p.start()
            self.addCleanup(p.stop)
        self.dog.over = {"settler": None, "settler_account": SETTLER, "sign_dir": self.dir}
        return c

    def test_verified_then_prepared_never_sent(self):
        c = self.multisig(liquid=1000 * ONE)
        c.request("deposit", ALICE, 50 * ONE)
        self.keeper.round()
        k = self.dog.round()
        self.assertIn("settle.sign", k.codes)
        self.assertEqual(c.fns(), ["propose_valuation"])
        self.assertEqual(self.built, [(1000 * ONE, "Deposit", [])])
        with open(os.path.join(self.dir, "settle-00000001.xdr")) as f:
            self.assertEqual(f.read(), "XDR1\n")

    def test_the_same_file_until_it_is_used_or_expires(self):
        c = self.multisig(liquid=1000 * ONE)
        self.keeper.round()
        for _ in range(3):
            self.assertIn("settle.sign", self.dog.round().codes)
        self.assertEqual(len(self.built), 1)
        self.seq += 1  # the account sent something else
        self.dog.round()
        self.assertEqual(len(self.built), 2)
        c.now += DAY
        self.dog.round()
        self.assertEqual(len(self.built), 3)

    def test_a_new_proposal_makes_a_new_file(self):
        c = self.multisig(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        self.dog.round()
        c.proposal = 1000 * ONE + 1
        self.dog.round()
        self.assertEqual([b[0] for b in self.built], [1000 * ONE, 1000 * ONE + 1])

    def test_a_number_it_does_not_find_is_not_offered(self):
        c = self.multisig(liquid=1000 * ONE)
        c.proposal = 1002 * ONE
        k = self.dog.round()
        self.assertEqual((self.built, "settle.sign" in k.codes, "settle.dont_sign" in k.codes), ([], False, False))

    def test_do_not_sign_once_it_stops_matching(self):
        c = self.multisig(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        self.dog.round()
        c.liquid -= 5 * ONE
        k = self.dog.round()
        self.assertIn("settle.dont_sign", k.codes)
        self.assertNotIn("settle.sign", k.codes)
        c.liquid += 5 * ONE
        self.assertIn("settle.dont_sign", self.dog.round(codes={"recon.gap"}).codes)
        self.assertNotIn("settle.dont_sign", self.dog.round(nav=False).codes)  # an RPC outage says nothing of the number

    def test_forgotten_once_settled(self):
        c = self.multisig(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        self.dog.round()
        c.proposal, c.settled_total = None, 1000 * ONE
        self.dog.round()
        self.assertIsNone(self.dog.disk["to_sign"])


class Weekly(Base):
    """PROPOSE_EVERY of 8 days: the NAV sets the rhythm."""

    def weekly(self, **kw):
        c = self.setup(**kw)
        self.keeper.over = {"propose_every": 8 * DAY, "exits_every": DAY}
        self.settled()
        return c

    def test_deposits_wait_for_the_nav(self):
        c = self.weekly(liquid=100 * ONE)
        c.request("deposit", ALICE, 50 * ONE)
        c.now += 5 * DAY
        self.keeper.round()
        self.assertIsNone(c.proposal)
        c.nav_ts = c.now - 60
        self.keeper.round()
        self.assertIsNotNone(c.proposal)

    def test_an_exit_whose_money_is_here_does_not(self):
        c = self.weekly(liquid=100 * ONE)
        c.request("redeem", BOB, 60 * ONE)
        self.keeper.round()
        self.assertIsNone(c.proposal)
        c.now += DAY + 1
        self.keeper.round()
        self.assertIsNotNone(c.proposal)

    def test_a_deposit_does_not_enter_with_an_exit_at_the_old_nav(self):
        c = self.weekly(liquid=100 * ONE)
        self.dog.over = {"propose_every": 8 * DAY, "exits_every": DAY}
        c.request("redeem", BOB, 60 * ONE)
        c.now += DAY + 1
        c.request("deposit", ALICE, 50 * ONE)
        self.keeper.round()
        self.dog.round()
        self.assertEqual(c.sent[-1][2]["mode"], '"Redeem"')
        self.assertEqual(c.claimable["deposit"], {})
        c.now += 3600
        c.nav_ts = c.now - 60
        self.keeper.round()
        self.dog.round()
        self.assertIn(ALICE, c.claimable["deposit"])

    def test_a_deposit_does_not_pay_an_exit_between_two_navs(self):
        c = self.weekly(liquid=20 * ONE, units=1000 * 10 ** 6)
        c.request("redeem", BOB, 60 * ONE)
        c.request("deposit", ALICE, 500 * ONE)
        c.now += 2 * DAY
        self.keeper.round()
        self.assertIsNone(c.proposal)

    def test_an_exit_whose_money_is_not_here_waits(self):
        c = self.weekly(liquid=20 * ONE, units=1000 * 10 ** 6)
        c.request("redeem", BOB, 60 * ONE)
        c.now += 2 * DAY
        self.keeper.round()
        self.assertIsNone(c.proposal)

    def test_a_week_without_a_nav_does_not_block(self):
        c = self.weekly(liquid=100 * ONE)
        c.request("deposit", ALICE, 50 * ONE)
        c.now += 8 * DAY + 1
        self.keeper.round()
        self.assertIsNotNone(c.proposal)


def envelope(total=1000, **tx):
    fn = {"contract_address": VAULT, "function_name": "settle", "args": [
        {"i128": str(total)}, {"vec": [{"symbol": "Both"}]}, {"vec": [{"vec": [{"address": BOB}, {"i128": "7"}]}]}]}
    auth = {"credentials": "source_account", "root_invocation": {"function": {"contract_fn": copy.deepcopy(fn)},
                                                                 "sub_invocations": []}}
    call = {"host_function": {"invoke_contract": fn}, "auth": [auth]}
    return {"tx": {"tx": {"source_account": SETTLER, "fee": 100, "seq_num": "8", "memo": "none",
                          "cond": {"time": {"min_time": "0", "max_time": "2000000000"}},
                          "operations": [{"source_account": None, "body": {"invoke_host_function": call}}], **tx},
                   "signatures": []}}


class Inspect(unittest.TestCase):
    def refused(self, env):
        with self.assertRaises(ValueError):
            settle_ms.inspect(env, VAULT, SETTLER)

    def test_a_settle_is_read(self):
        t = settle_ms.inspect(envelope(), VAULT, SETTLER)
        self.assertEqual((t["total"], t["mode"], t["picks"], t["seq"]), (1000, "Both", [(BOB, 7)], 8))

    def test_anything_else_is_refused(self):
        op = envelope()["tx"]["tx"]["operations"][0]
        self.refused(envelope(source_account="GOTHER"))
        self.refused(envelope(operations=[op, op]))
        self.refused(envelope(operations=[{"source_account": None, "body": {"set_options": {}}}]))
        self.refused(envelope(operations=[{**op, "source_account": "GOTHER"}]))
        for k, v in (("contract_address", "COTHER"), ("function_name", "close")):
            e = envelope()
            e["tx"]["tx"]["operations"][0]["body"]["invoke_host_function"]["host_function"]["invoke_contract"][k] = v
            self.refused(e)
        e = envelope()
        call = e["tx"]["tx"]["operations"][0]["body"]["invoke_host_function"]
        call["auth"][0]["root_invocation"]["sub_invocations"] = [{}]
        self.refused(e)
        self.refused({"tx_fee_bump": {}})

    def test_verify_reads_the_chain(self):
        d = {"network": "testnet", "settler": SETTLER, "contracts": {"vault": VAULT}}
        chain = {"settler": SETTLER, "proposed_valuation": "1000", "live_valuation": "1000", "total_supply": "900"}

        def run(seq=7, now=1_999_990_000, **over):
            with mock.patch.object(settle_ms, "decode", return_value=envelope()), \
                    mock.patch.object(settle_ms, "view", side_effect=lambda n, a, v, fn: {**chain, **over}[fn]), \
                    mock.patch.object(settle_ms, "sequence", return_value=seq), \
                    mock.patch.object(settle_ms.time, "time", return_value=now):
                return settle_ms.verify("x", d)
        self.assertEqual(run()["live"], 1000)
        for kw in ({"seq": 8}, {"now": 2_000_000_001}, {"now": 1_999_000_000}, {"settler": "GOTHER"}, {"proposed_valuation": None},
                   {"proposed_valuation": "1001"}):
            with self.assertRaises(ValueError, msg=kw):
                run(**kw)


class Footprint(unittest.TestCase):
    def test_the_next_prices_are_declared(self):
        def record(n, asset="FSHARE"):
            return {"contract_data": {"contract": "O", "key": {"vec": [{"symbol": "Record"}, {"vec": [{"symbol": "Other"},
                    {"symbol": asset}]}, {"u32": n}]}, "durability": "persistent"}}
        other = {"contract_data": {"contract": "O", "key": "ledger_key_contract_instance", "durability": "persistent"}}
        tx = {"fee": 1100, "ext": {"v1": {"resource_fee": "1000", "resources": {
            "instructions": 100, "footprint": {"read_only": [other, record(30), {"contract_code": {"hash": "0"}}]}}}}}
        settle_ms.outlive_prices(tx)
        keys = tx["ext"]["v1"]["resources"]["footprint"]["read_only"]
        slots = [k["contract_data"]["key"]["vec"][2]["u32"] for k in keys[1:] if "contract_data" in k]
        self.assertEqual(slots, [30, 31, *range(0, 15)])
        self.assertEqual((tx["fee"], tx["ext"]["v1"]["resource_fee"]), (1350, "1250"))

    def test_a_transaction_without_soroban_data_is_left_alone(self):
        tx = {"fee": 100, "ext": "v0"}
        settle_ms.outlive_prices(tx)
        self.assertEqual(tx, {"fee": 100, "ext": "v0"})


class Telegram(test_alert.Base):
    def test_each_file_is_sent_once_and_with_its_message(self):
        files = []

        def post_file(path, caption):
            files.append(os.path.basename(path))
            return True
        with mock.patch.object(alert, "post_file", side_effect=post_file):
            for f in ("settle-0000000a.xdr", "settle-0000000a.xdr", "settle-0000000b.xdr"):
                self.tee("watch", [f"ALERT [settle.sign] {f}: 1 USDC proposed"])
        self.assertEqual(files, ["settle-0000000a.xdr", "settle-0000000b.xdr"])
        self.assertEqual(len(self.posts), 2)

    def test_a_file_that_did_not_leave_is_tried_again(self):
        with mock.patch.object(alert, "post_file", side_effect=[False, True]):
            for _ in range(2):
                self.tee("watch", ["ALERT [settle.sign] settle-0000000a.xdr: 1 USDC proposed"])
        self.assertEqual(len(self.posts), 1)

    def test_the_file_is_beside_the_alert_state(self):
        self.assertEqual(alert.sign_path("settle-0000000a.xdr: x"), os.path.join(self.dir, "settle-0000000a.xdr"))
        self.assertEqual(alert.sign_path("../../etc/passwd"), os.path.join(self.dir, "settle-unknown.xdr"))


if __name__ == "__main__":
    unittest.main()
