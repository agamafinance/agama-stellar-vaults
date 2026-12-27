"""The machines watching each other."""
import io
import os
import sys
import tempfile
import threading
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import beat  # noqa: E402

PEERS = [("keeper", "k", 900), ("prix", "p", 7500)]


class Check(unittest.TestCase):
    def test_silent_or_stuck_past_the_grace(self):
        ages, state = {"k": 60, "p": 3000}, {}

        def ask(host):
            if ages[host] == "gone":
                raise OSError
            return ages[host]
        self.assertEqual(beat.check(PEERS, state, 1200, 0, ask), [])
        ages["k"] = "gone"
        self.assertEqual(beat.check(PEERS, state, 1200, 900, ask), [])  # a deployment
        self.assertEqual([n for n, _ in beat.check(PEERS, state, 1200, 1300, ask)], ["keeper"])
        ages["k"] = 5000  # back, but stuck
        self.assertIn("83 min old", beat.check(PEERS, state, 1200, 1400, ask)[0][1])
        ages["k"] = None  # restarted on an empty volume, no round yet
        self.assertEqual(len(beat.check(PEERS, state, 1200, 1500, ask)), 1)
        ages["k"] = 10
        self.assertEqual(beat.check(PEERS, state, 1200, 1600, ask), [])

    def test_a_machine_never_seen_is_reported_after_the_grace(self):
        def ask(host):
            raise OSError
        state = {}
        self.assertEqual(beat.check(PEERS, state, 1200, 0, ask), [])
        self.assertEqual(len(beat.check(PEERS, state, 1200, 1200, ask)), 2)

    def test_the_duration_is_that_of_the_stop(self):
        stopped, state = 1000, {}

        def ask(host):
            if now >= stopped:
                raise OSError
            return 60
        for now in range(0, 10_000, 60):  # as the monitor does, every minute
            down = beat.check(PEERS[:1], state, 600, now, ask)
            if down:
                break
        self.assertLessEqual(now - stopped, 660)
        self.assertLessEqual(abs((now - state["keeper"]) - (now - stopped)), 60)

    def test_the_command_as_the_scripts_write_it(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(beat, "ask", side_effect=OSError), \
                mock.patch.object(sys, "stdout", io.StringIO()) as out:
            for _ in range(2):
                with mock.patch.object(sys, "argv", ["beat.py", "check", "--state", os.path.join(tmp, "s.json"), "--quiet",
                                                     "--grace", "0", "keeper=[::1]:900", "prix=[::1]:7500"]):
                    self.assertEqual(beat.main(), 0)
            self.assertIn("[machine.down] keeper", out.getvalue())
            self.assertIn("[machine.down] prix", out.getvalue())

    def test_the_server_answers_the_age(self):
        with mock.patch.object(beat, "PORT", 0), mock.patch.object(beat, "age", return_value=42):
            s = beat.Server(("::1", 0), beat.Handler)
            threading.Thread(target=s.serve_forever, daemon=True).start()
            with mock.patch.object(beat, "PORT", s.server_address[1]):
                self.assertEqual(beat.ask("[::1]"), 42)
            s.shutdown()
            s.server_close()


if __name__ == "__main__":
    unittest.main()
