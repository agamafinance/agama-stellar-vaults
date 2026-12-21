"""Provider keys never reach the logs or Telegram, and one provider counts once:
python3 -m unittest discover -s scripts/tests"""
import io
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import alert  # noqa: E402
import cctp_relay  # noqa: E402
import keeper  # noqa: E402
import partner_cycle as pc  # noqa: E402

KEY = "k3yS3cr3tABCDEF0123"


class Redact(unittest.TestCase):
    def test_path_query_and_user_info_are_dropped(self):
        for url in (f"https://eth-mainnet.g.alchemy.com/v2/{KEY}", f"https://rpc.example.org/?apikey={KEY}",
                    f"https://user:{KEY}@rpc.example.org/x", f"wss://mainnet.infura.io/ws/v3/{KEY}"):
            out = alert.redact(f"error sending request for url ({url}): connection refused")
            self.assertNotIn(KEY, out)
            self.assertIn("://", out)

    def test_host_is_kept(self):
        self.assertEqual(alert.redact(f"POST https://eth-mainnet.g.alchemy.com/v2/{KEY} failed"),
                         "POST https://eth-mainnet.g.alchemy.com/… failed")
        self.assertEqual(alert.redact("see https://sepolia.drpc.org"), "see https://sepolia.drpc.org")

    def test_cast_errors_are_redacted(self):
        done = mock.Mock(returncode=1, stderr=f"error sending request for url (https://x.io/v2/{KEY})", stdout="")
        with mock.patch.object(pc.subprocess, "run", return_value=done):
            with self.assertRaises(RuntimeError) as ctx:
                pc.run("cast", "call")
        self.assertNotIn(KEY, str(ctx.exception))
        with mock.patch.object(cctp_relay.subprocess, "run", return_value=done):
            with self.assertRaises(RuntimeError) as ctx:
                cctp_relay.cast("call")
        self.assertNotIn(KEY, str(ctx.exception))

    def test_tee_redacts_what_it_prints_and_sends(self):
        sent = []
        line = f"2026-12-21 ALERT [partner.redeem] partner/redeem: url (https://x.io/v2/{KEY}) refused\n"
        out = io.StringIO()
        with mock.patch.object(alert.sys, "stdin", io.StringIO(line)), mock.patch.object(alert.sys, "stdout", out), \
                mock.patch.object(alert, "load", return_value={}), mock.patch.object(alert, "save"), \
                mock.patch.object(alert, "alert", side_effect=lambda m, **k: sent.append(m) or "sent"):
            alert.tee("keeper")
        self.assertNotIn(KEY, out.getvalue())
        self.assertNotIn(KEY, sent[0])


class OnePerHost(unittest.TestCase):
    def test_duplicates_dropped(self):
        urls = [f"https://a.io/v2/{KEY}", "https://b.io", "https://A.io/v2/other", "https://u:p@b.io/x", "https://c.io"]
        self.assertEqual(pc.one_per_host(urls), [f"https://a.io/v2/{KEY}", "https://b.io", "https://c.io"])

    def test_keeper_quorum_counts_providers(self):
        d = {"partner": {"evmChainId": 11155111, "masterVault": "0x" + "11" * 20, "oracle": "0x" + "22" * 20,
                         "rpcs": ["https://a.io/1", "https://a.io/2", "https://b.io", "https://c.io"]}}
        self.assertEqual(keeper.load_partner(d)["rpcs"], ["https://a.io/1", "https://b.io", "https://c.io"])
        d["partner"]["rpcs"] = ["https://a.io/1", "https://a.io/2", "https://b.io"]
        with self.assertRaises(SystemExit):
            keeper.load_partner(d)


class RelayErrors(unittest.TestCase):
    def test_unexpected_error_is_one_coded_alert(self):
        out = io.StringIO()
        with mock.patch.object(cctp_relay, "relay", side_effect=KeyError("messages")), \
                mock.patch.object(cctp_relay.sys, "stdout", out):
            self.assertEqual(cctp_relay.main(), 1)
        self.assertIn("ALERT [cctp.failed]", out.getvalue())


if __name__ == "__main__":
    unittest.main()
