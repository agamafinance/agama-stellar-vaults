#!/usr/bin/env python3
"""Hands the owner multisig (and the settler's, if it is one) to new signers, e.g. three hardware wallets (docs/GOVERNANCE.md).

    D=deployments/mainnet.json
    python3 scripts/change_signers.py add    --deployment $D --new G1,G2,G3 --sign agm-ms1,agm-ms2 --i-mean-mainnet
    python3 scripts/change_signers.py remove --deployment $D --new G1,G2,G3           # writes owner.xdr, settler.xdr
    stellar tx sign --network mainnet --sign-with-ledger "$(cat owner.xdr)" > owner1.xdr   # a first device, then a second
    stellar tx send --network mainnet "$(cat owner2.xdr)"
    python3 scripts/change_signers.py check  --deployment $D --new G1,G2,G3           # then records the new signers

The accounts, their addresses and the contracts do not change, only who signs. The new signers are added next to the old
ones by the old ones; the old ones are removed by a transaction the new devices sign. So a device that cannot sign shows
before the old keys go, and the accounts are never without 2 working signers. Between them, the owner's and the
settler's transactions must be signed by all three devices.

`replace` does both in one transaction of the old signers: only for addresses known to be able to sign, since nothing
proves it before the old keys go.
"""
import argparse
import json

import stellar_ms

ROLES = ("owner", "settler")
ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("cmd", choices=["add", "remove", "replace", "check"])
ap.add_argument("--deployment", required=True)
ap.add_argument("--new", required=True, help="the new signers' addresses, comma-separated")
ap.add_argument("--sign", help="add, replace: identities of two of the current signers")
ap.add_argument("--out", default=".", help="remove: directory for the transactions to sign")
ap.add_argument("--i-mean-mainnet", action="store_true")


def options(net, account, weights):
    """One unsigned transaction: a set-options per signer. All of them apply, or none."""
    tx = None
    for signer, w in weights:
        args = ["set-options", "--network", net, "--source", account, "--signer", signer, "--signer-weight", w]
        if tx is None:
            tx = stellar_ms.sh(["stellar", "tx", "new", *args, "--build-only", "--fee", 100_000])
        else:
            tx = stellar_ms.sh(["stellar", "tx", "operation", "add", *args], stdin=tx)
    return tx


def main():
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    net, new = d["network"], [x.strip() for x in a.new.split(",")]
    known = {d[k] for k in d if isinstance(d[k], str)}
    if len(set(new)) != 3 or any(len(x) != 56 or x[0] != "G" for x in new) or known & set(new):
        raise SystemExit("three different G... addresses, none already used by the system")
    if net == "mainnet" and a.cmd in ("add", "replace") and not a.i_mean_mainnet:
        raise SystemExit("mainnet: add --i-mean-mainnet")
    for role in (r for r in ROLES if d.get(f"{r}Threshold")):  # a settler that is one key has no signers
        acc, old = d[role], [s for s in d[f"{role}Signers"] if s not in new]
        now = stellar_ms.show(acc, net)
        live = {k for k, w in now["signers"].items() if w}
        if a.cmd in ("add", "replace"):
            change = [(s, 1) for s in new if s not in live]
            if a.cmd == "replace":
                change += [(s, 0) for s in old if s in live]
            if not change:
                print(f"{role}: nothing to do")
                continue
            tx = options(net, acc, change)
            for k in a.sign.split(","):
                tx = stellar_ms.sh(["stellar", "tx", "sign", "--network", net, "--sign-with-key", k], stdin=tx)
            res = json.loads(stellar_ms.sh(["stellar", "tx", "send", "--network", net], stdin=tx))
            print(f"{role}: {len(change)} changes, {res.get('status')} {res.get('tx_hash')}")
        elif a.cmd == "remove":
            if not set(new) <= live:
                raise SystemExit(f"{role}: add the new signers first")
            gone = [s for s in old if s in live]
            if not gone:
                print(f"{role}: nothing to remove")
                continue
            with open(f"{a.out}/{role}.xdr", "w") as f:
                f.write(options(net, acc, [(s, 0) for s in gone]) + "\n")
            print(f"{role}: {a.out}/{role}.xdr removes {', '.join(gone)}: two of the new signers sign it")
        else:
            if live != set(new) or set(now["thresholds"]) != {2}:
                raise SystemExit(f"{role} is not 2 of 3 on the new signers alone: {now}")
            print(f"{role}: 2 of 3, new signers only")
            d[f"{role}Signers"] = new
    if a.cmd == "check":
        d["softwareSigners"] = False
        with open(a.deployment, "w") as f:
            json.dump(d, f, indent=2)
            f.write("\n")


if __name__ == "__main__":
    main()
