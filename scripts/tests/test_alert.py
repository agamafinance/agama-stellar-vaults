"""Tests for scripts/alert.py: python3 -m unittest discover -s scripts/tests"""
import io
import os
import re
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import alert  # noqa: E402

SCRIPTS = os.path.join(os.path.dirname(__file__), "..")
NOW = 1_800_000_000


class Base(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.env = mock.patch.dict(os.environ, {"ALERT_STATE": os.path.join(self.dir, "s.json"),
                                                "ALERT_PREFIX": "Agama test", "ALERT_TELEGRAM_TOKEN": "t",
                                                "ALERT_TELEGRAM_CHAT": "c"})
        self.env.start()
        self.posts = []
        self.ok = True
        self.post = mock.patch.object(alert, "post", side_effect=self._post)
        self.post.start()

    def _post(self, text, silent=False):
        if self.ok:
            self.posts.append((text, silent))
        return self.ok

    def tearDown(self):
        self.post.stop()
        self.env.stop()

    def tee(self, source, lines):
        out = io.StringIO()
        with mock.patch.object(sys, "stdin", io.StringIO("".join(l + "\n" for l in lines))), \
                mock.patch.object(sys, "stdout", out):
            alert.tee(source)
        return out.getvalue()


class Catalog(Base):
    def test_every_code_in_the_scripts_is_in_the_catalogue(self):
        used = set()
        for name in ("keeper.py", "epochs.py", "partner_cycle.py", "cctp_relay.py", "../deploy/fly/run.sh",
                     "../deploy/fly/watch.sh", "auto.py", "beat.py"):
            src = open(os.path.join(SCRIPTS, name)).read()
            used |= set(re.findall(r'self\.alert\("([a-z_.]+)"', src))
            used |= set(re.findall(r'ALERT[" ]+f?"?\[([a-z_.]+)\]', src))
        used.discard("code")
        self.assertGreater(len(used), 35)
        self.assertEqual(used - set(alert.CATALOG), set())

    def test_every_alert_line_in_the_scripts_has_a_code(self):
        for name in ("keeper.py", "epochs.py", "partner_cycle.py", "cctp_relay.py"):
            for i, line in enumerate(open(os.path.join(SCRIPTS, name)), 1):
                if re.search(r'log\("ALERT"', line) and "[" not in line:
                    self.fail(f"{name}:{i} ALERT without a code: {line.strip()}")

    def test_entries_are_complete(self):
        for code, (level, title, what, todo, lasting) in alert.CATALOG.items():
            self.assertIn(level, alert.LEVEL, code)
            self.assertTrue(title and what and todo, code)
            self.assertIsInstance(lasting, bool, code)

    def test_docs_list_every_code(self):
        doc = open(os.path.join(SCRIPTS, "..", "docs", "ALERTS.md")).read()
        for code in alert.CATALOG:
            self.assertIn(f"`{code}`", doc)


class Render(Base):
    def test_coded_alert_is_explained(self):
        self.assertEqual(alert.alert("[recon.gap] reconcile: Safe 1 vs adapter 2", now=NOW), "sent")
        text, silent = self.posts[0]
        self.assertFalse(silent)
        self.assertTrue(text.startswith("🔴 URGENT · Agama test\nLe Safe et l'adaptateur ne concordent pas"))
        self.assertIn("À faire : ", text)
        self.assertIn("Détail : reconcile: Safe 1 vs adapter 2", text)

    def test_uncoded_alert_still_goes_out(self):
        alert.alert("something new broke", now=NOW)
        self.assertIn("Alerte non classée", self.posts[0][0])
        self.assertIn("something new broke", self.posts[0][0])

    def test_info_is_silent_and_never_remembered(self):
        alert.alert("[price.held] fund share: fall", now=NOW)
        alert.alert("[price.held] fund share: fall", now=NOW + 1)
        self.assertEqual(len(self.posts), 2)
        self.assertTrue(all(silent for _, silent in self.posts))
        self.assertEqual(alert.load().get("active", {}).get("-", {}), {})


class Repeat(Base):
    def test_urgent_reminded_hourly_with_its_age(self):
        self.assertEqual(alert.alert("[keeper.down] 3.1 h", now=NOW), "sent")
        self.assertEqual(alert.alert("[keeper.down] 3.2 h", now=NOW + 1800), "repeat")
        self.assertEqual(alert.alert("[keeper.down] 4.1 h", now=NOW + 3600), "sent")
        self.assertIn("(depuis 1 h 00)", self.posts[1][0])

    def test_watch_reminded_every_six_hours(self):
        alert.alert("[xlm.low] 40 XLM", now=NOW)
        self.assertEqual(alert.alert("[xlm.low] 39 XLM", now=NOW + 5 * 3600), "repeat")
        self.assertEqual(alert.alert("[xlm.low] 38 XLM", now=NOW + 6 * 3600), "sent")

    def test_unsent_is_retried(self):
        self.ok = False
        self.assertEqual(alert.alert("[keeper.down] x", now=NOW), "unsent")
        self.ok = True
        self.assertEqual(alert.alert("[keeper.down] x", now=NOW + 300), "sent")

    def test_transient_waits_for_a_second_sighting(self):
        msg = "[step.error] partner: 429 Too Many Requests"
        self.assertEqual(alert.alert(msg, now=NOW), "pending")
        self.assertEqual(alert.alert(msg, now=NOW + 900), "sent")

    def test_transient_once_is_forgotten(self):
        msg = "[step.error] rpc timed out"
        alert.alert(msg, now=NOW)
        self.assertEqual(alert.alert(msg, now=NOW + 2 * 3600), "pending")
        self.assertEqual(self.posts, [])

    def test_urgent_never_waits(self):
        self.assertEqual(alert.alert("[freeze.failed] rpc timed out", now=NOW), "sent")

    def test_numbers_alone_do_not_split_an_amount(self):
        self.assertIsNone(alert.TRANSIENT.search("adapter holds 1,503.00 USDC"))
        self.assertIsNotNone(alert.TRANSIENT.search("HTTP 503 from rpc"))


class Tee(Base):
    def test_lines_are_echoed(self):
        out = self.tee("keeper", ["INFO ok", "ALERT [xlm.low] 3 XLM"])
        self.assertIn("INFO ok", out)
        self.assertEqual(len(self.posts), 1)

    def test_resolved_after_two_clean_runs(self):
        self.tee("keeper", ["x ALERT [xlm.low] 3 XLM"])
        self.tee("keeper", ["INFO reporter balance 100 XLM"])
        self.assertEqual(len(self.posts), 1)
        self.tee("keeper", ["INFO reporter balance 100 XLM"])
        self.assertEqual(len(self.posts), 2)
        self.assertTrue(self.posts[1][0].startswith("✅ Résolu · Agama test\nUn compte de service manque de XLM"))
        self.tee("keeper", ["x ALERT [xlm.low] 3 XLM"])  # comes back: announced again at once
        self.assertEqual(len(self.posts), 3)

    def test_one_shot_alerts_are_not_resolved(self):
        self.tee("keeper", ["x ALERT [ttl.failed] boom"])
        self.tee("keeper", [])
        self.tee("keeper", [])
        self.assertEqual(len(self.posts), 1)

    def test_other_sources_do_not_resolve(self):
        self.tee("watch", ["x ALERT [keeper.down] 4 h"])
        self.tee("keeper", [])
        self.tee("keeper", [])
        self.assertEqual(len(self.posts), 1)

    def test_a_crashed_run_resolves_nothing(self):
        self.tee("keeper", ["x ALERT [xlm.low] 3 XLM"])
        for _ in range(3):
            self.tee("keeper", ["Traceback", "ALERT [step.exit] keeper round exited 1"])
        self.assertFalse(any("Résolu" in t for t, _ in self.posts))

    def test_exit_after_an_alert_is_not_sent(self):
        self.tee("partner", ["x ALERT [partner.redeem] reverted", "ALERT [step.exit] partner cycle exited 1"])
        self.assertEqual(len(self.posts), 1)
        self.assertIn("Le rachat chez le partenaire a échoué", self.posts[0][0])

    def test_bare_exit_carries_the_last_lines(self):
        self.tee("cctp", ["Traceback (most recent call last):", "KeyError: 'x'", "ALERT [step.exit] cctp relay exited 1"])
        self.assertIn("KeyError: 'x'", self.posts[0][0])
        self.assertIn("Une étape s'est arrêtée en erreur", self.posts[0][0])

    def test_exit_after_a_held_transient_is_held_too(self):
        self.tee("partner", ["x ALERT [partner.subscribe] 429 rate limit", "ALERT [step.exit] partner cycle exited 1"])
        self.assertEqual(self.posts, [])

    def test_the_same_code_twice_in_a_run_is_sent_once(self):
        self.tee("keeper", ["x ALERT [feed.halted] a", "x ALERT [feed.halted] b"])
        self.assertEqual(len(self.posts), 1)


class Summary(Base):
    def status(self, **kw):
        p = os.path.join(self.dir, "status.json")
        import json
        st = dict(total=1000.0, liquid=10.0, supply=990.0, price=1.0123, price_age=600, safe_shares=5.0,
                  adapter_units=5.0, in_flight=0.0, queue_shares=20.0, pending_deposits=5.0, xlm={"reporter": 900.0, "settler": 800.0}, time=NOW - 60)
        st.update(kw)
        with open(p, "w") as f:
            json.dump(st, f)
        return p

    def test_all_good(self):
        self.assertEqual(alert.summary(self.status(), now=NOW), "sent")
        text = self.posts[0][0]
        self.assertTrue(text.startswith("✅ Rapport quotidien · Agama test\nAucun problème en cours."))
        self.assertIn("Valeur du vault : 1 000.00 USDC (dont 10.00 en caisse)", text)
        self.assertIn("concordent", text)
        self.assertIn("Demandes en attente : 5.00 USDC de dépôts, 20.00 agUSD de rachats", text)
        self.assertTrue(self.posts[0][1])

    def test_once_a_day(self):
        p = self.status()
        alert.summary(p, now=NOW)
        self.assertEqual(alert.summary(p, now=NOW + 3600), "skipped")
        self.assertEqual(alert.summary(p, now=NOW + 86400), "sent")

    def test_lists_what_is_going_on(self):
        alert.alert("[xlm.low] 3 XLM", now=NOW - 7200, source="keeper")
        alert.summary(self.status(adapter_units=6.0), now=NOW)
        text = self.posts[-1][0]
        self.assertIn("🟠 Rapport quotidien", text)
        self.assertIn("• Un compte de service manque de XLM (depuis 2 h 00)", text)
        self.assertIn("écart de 1.000000", text)

    def test_stale_or_missing_figures(self):
        alert.summary(self.status(time=NOW - 5 * 3600), now=NOW)
        self.assertIn("chiffres vieux de 5 h 00", self.posts[-1][0])
        alert.summary(os.path.join(self.dir, "none.json"), now=NOW + 86400)
        self.assertIn("Chiffres indisponibles", self.posts[-1][0])


if __name__ == "__main__":
    unittest.main()
