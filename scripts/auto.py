#!/usr/bin/env python3
"""Settles the vault without people while the partner is not in production (docs/MAINNET.md, "Settled automatically").

    python3 scripts/auto.py keeper  --deployment D --key <valuation manager> --state keeper.json   # one machine
    python3 scripts/auto.py settler --deployment D --key <settler> --state settler.json            # another one

The keeper's and the watchdog's own steps (epochs.py), without the partner's: the keeper proposes the vault's value when a
request has waited --propose-every, then delivers what was settled; the settler computes the value again and settles it
only if both agree. Each machine holds one key and reads the chain itself.

Before anything, both check that no money is in the partner's fund, whose price they could not verify, and that the
Stablebond's price on chain is the one Etherfuse publishes. Otherwise nothing is proposed nor settled.
"""
import argparse
import json
import os
import sys
import time

import keeper
from epochs import MAX_PICKS

ONE, BPS = keeper.ONE, keeper.BPS
BOND_GAP_BPS = 100  # the price is pushed once a day, or when it moved by 50 bps
BOND_MAX_AGE = 36 * 3600


def not_sent(e):
    """stellar-cli says "Signing transaction" before it sends anything."""
    return "`429`" in str(e) and not any(s in str(e) for s in ("Signing", "Sending", "submitted"))


class Auto(keeper.Keeper):
    def __init__(self, a):
        self.d = d = json.load(open(a.deployment))
        if d["partner"].get("status") != "pending":
            sys.exit("the partner is in production: run keeper.py, which reads its fund")
        self.log = keeper.Alerts(None, os.path.basename(a.deployment))
        self.net, self.c, self.dry = d["network"], d["contracts"], a.dry_run
        self.watch = a.role == "settler"
        role = "settler" if self.watch else "valuationManager"
        self.caller, me = a.key, keeper.sh(["stellar", "keys", "address", a.key])
        if me != d[role]:
            sys.exit(f"{a.key} is not the vault's {role}")
        self.settler = a.key if self.watch else None
        self.curator = self.operator = self.guardian = self.treasury = self.reporter = None
        self.codes, self.failed = set(), set()
        self.status, self.status_file, self.state_file = {}, a.status, a.state
        self.propose_every, self.settle_delay, self.repropose_every = a.propose_every, 3600, 900
        self.redeem_wait_days, self.tolerance_bps, self.max_picks = 1, a.tolerance_bps, MAX_PICKS
        self.allow_stale_nav, self.min_xlm, self.accounts, self._rent = False, a.min_xlm, {role: me}, None
        self.share_dec = 6  # of the partner's shares: none is held
        self.s = {"round": 0, "last_ttl": 0}
        if a.state and os.path.exists(a.state):
            self.s.update(json.load(open(a.state)))
        self.why = "not checked"

    def call(self, source, contract, fn, *args, send=True, once=False):
        """A transaction the RPC refused (429) before it was signed was not sent: it is tried again on another provider."""
        net = self.net
        try:
            for n in range(5):
                try:
                    return super().call(source, contract, fn, *args, send=send, once=once)
                except RuntimeError as e:
                    if not once or n == 4 or not not_sent(e):
                        raise
                    self.log("INFO", f"{fn}: refused by the RPC before it was signed (429), tried again elsewhere")
                    self.net = keeper.elsewhere(["--network", self.net])[1]
                    time.sleep(4 * (n + 1))
        finally:
            self.net = net

    def send_proposal(self, total, why, old=None):
        """A proposal that never left is forgotten: the next round proposes again instead of waiting for it to land."""
        before = dict(old) if old else None
        try:
            super().send_proposal(total, why, old)
        except RuntimeError as e:
            if not_sent(e):
                self.s["proposal"] = before
            raise

    def position(self):
        """Whether every price in the vault's value can be verified here. Sets `nav`, which the steps wait for."""
        self.nav, self.why = None, None
        a, bonds = self.c["privateCreditAdapter"], self.c["etherfuseAdapter"]
        if int(self.view(a, "units")):
            self.why = "the vault holds fund shares, which only keeper.py can price"
            self.alert("valuation.held", f"position: {self.why}")
            return
        if int(self.view(bonds, "bonds")) or int(self.view(bonds, "bonds_in_transit")):
            self.why = self.bond_doubt()
            if self.why:
                return
        self.nav = {"price": ONE, "ts": 0, "stale": False}

    def bond_doubt(self):
        p = self.view(self.c["oracle"], "lastprice", "--asset", json.dumps({"Stellar": self.d["bond"]}))
        if not p:
            return "the bond has no price"  # reported by monitor.py
        try:
            quote = keeper.bond_quote(self.d.get("bondSymbol") or "CETES")[0]
        except keeper.BondQuote as e:
            return f"the bond's price could not be verified ({e})"
        gap = (int(p["price"]) - quote) * BPS / quote
        if abs(gap) > BOND_GAP_BPS:
            self.alert("bond.gap", f"bond: {int(p['price']) / ONE:.7f} on chain, {quote / ONE:.7f} at Etherfuse ({gap:+.0f} bps)")
            return "the bond's price on chain is not Etherfuse's"
        if time.time() - int(p["timestamp"]) > BOND_MAX_AGE:
            return "the bond's price is old"
        self.log("INFO", f"bond: {int(p['price']) / ONE:.7f} on chain, {gap:+.1f} bps from Etherfuse")
        return None

    def settle_hold(self):
        return self.why

    def watch_hold(self):
        return self.why

    def settle(self):
        """A doubt that lasts is reported by the keeper (`valuation.pending`, `valuation.held`), not at each round."""
        if self.why:
            self.log("WARN", f"settle: {self.why}: nothing is settled this round")
            return
        super().settle()

    def round(self):
        self.s["round"] += 1
        self.nav = self.req = self.owed = None
        self.proposal_open = True
        self.why = "not checked"
        steps = (self.position, self.settle, self.check_xlm) if self.watch else (
            self.position, self.epochs, self.claims, self.propose, self.check_valuation, self.check_xlm, self.ttl)
        for step in steps:
            try:
                step()
            except Exception as e:
                self.alert("step.error", f"{step.__name__}: {str(e).strip()[-300:]}")
                if step == self.position:
                    self.why = "the position could not be read"
        self.save()


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("role", choices=["keeper", "settler"])
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--key", required=True, help="stellar-cli identity of the role")
    ap.add_argument("--state", help="JSON file kept between rounds")
    ap.add_argument("--status", help="JSON file for the daily report")
    ap.add_argument("--propose-every", type=int, default=300, help="seconds a request waits, and between two settlements")
    ap.add_argument("--tolerance-bps", type=float, default=10)
    ap.add_argument("--min-xlm", type=float, default=5)
    ap.add_argument("--dry-run", action="store_true")
    Auto(ap.parse_args()).round()


if __name__ == "__main__":
    main()
