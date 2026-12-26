#!/usr/bin/env python3
"""Settles by hand what waits in the vault, while no keeper runs on mainnet (docs/MAINNET.md, "Private mainnet").

    python3 scripts/settle_now.py --deployment deployments/mainnet.json                       # what waits
    python3 scripts/settle_now.py --deployment deployments/mainnet.json --manager agm-keeper --sign agm-ms1,agm-ms2

The valuation manager proposes the vault's own live valuation, then two settlers sign the settlement `settle_ms.verify`
accepts: deposits first, then the redemptions the free USDC can pay, oldest first. Each holder claims in the app. With
hardware wallets, use scripts/settle_ms.py instead of --sign.
"""
import argparse
import json
import time

import settle_ms
import stellar_ms

ONE = 10_000_000
ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--deployment", required=True)
ap.add_argument("--manager", help="identity of the valuation manager")
ap.add_argument("--sign", help="identities of two settlement signers")


def main():
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    net, vault, settler = d["network"], d["contracts"]["vault"], d["settler"]

    def view(fn):
        for n in range(4):
            try:
                return settle_ms.view(net, settler, vault, fn)
            except RuntimeError:
                if n == 3:
                    raise
                time.sleep(4 * (n + 1))

    def left():
        return int(view("pending_assets")), int(view("pending_shares"))
    deposits, exits = left()
    print(f"waiting: {deposits / ONE:,.2f} USDC to deposit, {exits / ONE:,.2f} agUSD to redeem")
    if not (a.manager and a.sign):
        return
    if stellar_ms.addr(a.manager) != d["valuationManager"]:
        raise SystemExit(f"{a.manager} is not the vault's valuation manager")
    for mode, waits in (("Deposit", deposits), ("Redeem", exits)):
        if not waits:
            continue
        if view("proposed_valuation") is None:
            settle_ms.sh(["stellar", "contract", "invoke", "--quiet", "--network", net, "--source", a.manager, "--send", "yes",
                          "--id", vault, "--", "propose_valuation", "--total_assets", str(view("live_valuation"))])
            time.sleep(12)
        picks = settle_ms.waiting(d) if mode == "Redeem" else []
        t = settle_ms.build(net, settler, vault, int(view("proposed_valuation")), mode, sorted(picks, key=settle_ms._order))
        print(settle_ms.describe(settle_ms.verify(t["xdr"], d), d, t["hash"]))
        xdr = t["xdr"]
        for k in a.sign.split(","):
            xdr = settle_ms.sh(["stellar", "tx", "sign", "--network", net, "--sign-with-key", k], stdin=xdr)
        res = json.loads(settle_ms.sh(["stellar", "tx", "send", "--network", net], stdin=xdr))
        if res.get("status") != "SUCCESS":
            raise SystemExit(f"{mode}: {res}")
        print(f"{mode}: settled, {t['hash']}")
        time.sleep(12)
    print("still waiting: {:,.2f} USDC, {:,.2f} agUSD".format(*(x / ONE for x in left())))


if __name__ == "__main__":
    main()
