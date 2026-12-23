"""The closed launch's monitoring: what each change raises."""
import copy
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import alert  # noqa: E402
import monitor  # noqa: E402

ONE = monitor.ONE
D = {"contracts": {"vault": "V", "oracle": "O"}, "owner": "GO", "ownerSigners": ["A", "B", "C"], "ownerThreshold": 2,
     "settlerSigners": ["A", "B", "C"], "settlerThreshold": 2, "treasury": {"threshold": 2}}
MS = {"signers": {"A": 1, "B": 1, "C": 1, "GO": 0}, "thresholds": [2, 2, 2]}
OK = {"owner": {"vault": "GO", "oracle": "GO"}, "paused": {"vault": False}, "wasm": {"vault": "1", "oracle": "2"},
      "wasm_ref": {"vault": "1", "oracle": "2"}, "roles": {"vault settler": ("S", "S")}, "max_cap": 0, "usdc": 160 * ONE,
      "live": 160 * ONE, "pending": 0, "multisig": {"owner": MS, "settler": MS}, "safe": ({1, 2, 3}, 2, {1, 2, 3}),
      "xlm": {"owner": 5.0}, "min_xlm": 1.5}


class Judge(unittest.TestCase):
    def codes(self, **over):
        return [c for c, _ in monitor.judge(D, {**copy.deepcopy(OK), **over})]

    def test_all_well(self):
        self.assertEqual(self.codes(), [])

    def test_each_change_is_named(self):
        weak = {**MS, "thresholds": [1, 1, 1]}
        extra = {**MS, "signers": {**MS["signers"], "D": 1}}
        for code, over in (("closed.changed", {"owner": {"vault": "GO", "oracle": "GX"}}),
                           ("closed.changed", {"wasm": {"vault": "9", "oracle": "2"}}),
                           ("closed.changed", {"roles": {"vault settler": ("X", "S")}}),
                           ("closed.changed", {"multisig": {"owner": weak, "settler": MS}}),
                           ("closed.changed", {"multisig": {"owner": MS, "settler": extra}}),
                           ("closed.changed", {"safe": ({1, 2, 3}, 1, {1, 2, 3})}),
                           ("closed.changed", {"safe": ({1, 2, 4}, 2, {1, 2, 3})}),
                           ("closed.paused", {"paused": {"vault": True}}), ("closed.open", {"max_cap": 1}),
                           ("closed.short", {"usdc": 159 * ONE}), ("closed.request", {"pending": ONE}),
                           ("xlm.low", {"xlm": {"owner": 1.0}})):
            self.assertEqual(self.codes(**over), [code], over)
            self.assertIn(code, alert.CATALOG)


if __name__ == "__main__":
    unittest.main()
