#!/usr/bin/env python3
"""Publishes the Stablebond price while the keeper does not run on mainnet (docs/MAINNET.md, "Closed launch").

    python3 scripts/bond_price.py --deployment deployments/mainnet.json --reporter agm-reporter

One round of the keeper's own bond relay (Keeper.bond_relay: the median of Etherfuse's FX providers), nothing else. It
holds the reporter key only: the oracle bounds each push, and the fund share's feed stays closed until the owner opens
it. The adapter refuses a price older than 3 days, so the price is pushed once a day, or when it moved by --move-bps.
"""
import argparse
import json
import os

import keeper

ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--deployment", required=True)
ap.add_argument("--reporter", required=True, help="stellar-cli identity of the oracle's reporter")
ap.add_argument("--refresh", type=int, default=86_400, help="push an unchanged price again after this many seconds")
ap.add_argument("--move-bps", type=int, default=50, help="push sooner when the price moved by this much")
ap.add_argument("--dry-run", action="store_true")


def quote(symbol):
    return keeper.bond_quote(symbol)[:2]


def relay(d, reporter, refresh=86_400, move_bps=50, dry=False, name=""):
    k = keeper.Keeper.__new__(keeper.Keeper)  # without the partner's section: it is not in production
    k.log = keeper.Alerts(None, name)
    k.d, k.c, k.net, k.dry, k.refresh, k.bond_move_bps = d, d["contracts"], d["network"], dry, refresh, move_bps
    k.codes, k.failed = set(), set()
    k.reporter_key, k.reporter = reporter, keeper.sh(["stellar", "keys", "address", reporter])
    k.caller = k.reporter
    try:
        k.bond_relay()
    except Exception as e:
        k.alert("step.error", f"bond_relay: {str(e).strip()[-300:]}")
    return k


if __name__ == "__main__":
    a = ap.parse_args()
    relay(json.load(open(a.deployment)), a.reporter, a.refresh, a.move_bps, a.dry_run, os.path.basename(a.deployment))
