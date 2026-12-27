import io
import json
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import keeper  # noqa: E402

NOW = 1_800_000_000


def quote(*ages):
    body = {"sources": {str(i): {"token_cost_in_usd": "0.06042", "updated_at": NOW - a} for i, a in enumerate(ages)}}
    with mock.patch.object(keeper.urllib.request, "urlopen", return_value=io.StringIO(json.dumps(body))), \
            mock.patch.object(keeper.time, "time", return_value=NOW):
        return keeper.bond_quote("CETES")


class BondQuoteTime(unittest.TestCase):
    def test_a_fresh_source_is_dated_behind_the_last_ledger(self):
        # the oracle refuses a time after the last ledger's close, which trails our clock by several seconds
        self.assertEqual(quote(0, 3), (604_200, NOW - keeper.BOND_CLOCK_MARGIN, 2))
        self.assertGreaterEqual(keeper.BOND_CLOCK_MARGIN, 30)

    def test_an_older_source_keeps_its_own_time(self):
        self.assertEqual(quote(300, 400)[1], NOW - 300)

    def test_a_stale_source_is_refused(self):
        with self.assertRaises(keeper.BondQuote):
            quote(keeper.BOND_SOURCE_MAX_AGE + 1, keeper.BOND_SOURCE_MAX_AGE + 2)


if __name__ == "__main__":
    unittest.main()
