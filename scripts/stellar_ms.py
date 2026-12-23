#!/usr/bin/env python3
"""The Stellar owner as a native multisig account.

The contracts' owner is a classic Stellar account whose master key is
disabled and whose thresholds need M of N signers. Soroban checks the owner's
`require_auth` against the transaction's signatures when the owner is the
transaction source, so an owner call is a transaction built for the account,
simulated, then signed by M signers and sent.

    # once: N signers of weight 1, all thresholds M, master key weight 0
    python3 scripts/stellar_ms.py setup --account agv-owner --signers agv-ms1,agv-ms2,agv-ms3 --threshold 2

    # an owner call, signed by two of them
    python3 scripts/stellar_ms.py invoke --account agv-owner --sign agv-ms1,agv-ms2 \\
        --id <contract> -- force_price --asset '{"Other":"FSHARE"}' --price 10000000 --timestamp 1765000000

    # who signs, and with which weights and thresholds
    python3 scripts/stellar_ms.py show --account agv-owner

Accounts and signers are stellar-cli identities (or G... addresses for the
account). With hardware wallets (mainnet, before it opens): build with `invoke
--build-only`, sign the XDR on each device (`stellar tx sign
--sign-with-ledger`, or Stellar Lab), then `stellar tx send`.
"""
import argparse
import json
import subprocess
import sys
import urllib.request

NET = "testnet"
HORIZON = {"testnet": "https://horizon-testnet.stellar.org", "mainnet": "https://horizon.stellar.org"}


def sh(args, stdin=None):
    r = subprocess.run([str(a) for a in args], input=stdin, capture_output=True, text=True)
    if r.returncode:
        err = (r.stderr.strip() or r.stdout.strip())[-800:]
        raise RuntimeError(f"{' '.join(map(str, args[:6]))}: {err}")
    return r.stdout.strip()


def addr(k):
    return k if k.startswith("G") and len(k) == 56 else sh(["stellar", "keys", "address", k])


def account(a, net=NET):
    with urllib.request.urlopen(f"{HORIZON[net]}/accounts/{addr(a)}", timeout=20) as r:
        return json.load(r)


def show(a, net=NET):
    acc = account(a, net)
    th = acc["thresholds"]
    return {"account": acc["account_id"],
            "thresholds": [th["low_threshold"], th["med_threshold"], th["high_threshold"]],
            "signers": {s["key"]: s["weight"] for s in acc["signers"]}}


def setup(a, signers, m, net=NET):
    """Adds the signers (weight 1), then sets every threshold to m and the
    master weight to 0 in one last operation signed by the master key."""
    me = addr(a)
    cur = show(a, net)
    if cur["signers"].get(me, 1) == 0:
        want = {addr(s): 1 for s in signers}
        if all(cur["signers"].get(k) == w for k, w in want.items()) and set(cur["thresholds"]) == {m}:
            return cur
        raise SystemExit(f"{me} is already a multisig with another layout: {cur}")
    if m > len(signers) or m < 1:
        raise SystemExit("threshold must be between 1 and the number of signers")
    for s in signers:
        if cur["signers"].get(addr(s)) != 1:
            sh(["stellar", "tx", "new", "set-options", "--network", net, "--source", a,
                "--signer", addr(s), "--signer-weight", 1, "--quiet"])
    sh(["stellar", "tx", "new", "set-options", "--network", net, "--source", a, "--quiet",
        "--low-threshold", m, "--med-threshold", m, "--high-threshold", m, "--master-weight", 0])
    return show(a, net)


def invoke(a, sign, cid, fn_args, net=NET, build_only=False):
    """Builds the call with the multisig account as source, simulates it,
    signs it with each of `sign`, sends it; returns the call's result."""
    tx = sh(["stellar", "contract", "invoke", "--network", net, "--source", addr(a), "--build-only",
             "--id", cid, "--", *fn_args])
    tx = sh(["stellar", "tx", "simulate", "--network", net, "--source", addr(a)], stdin=tx)
    if build_only:
        return tx
    for s in sign:
        tx = sh(["stellar", "tx", "sign", "--network", net, "--sign-with-key", s], stdin=tx)
    try:
        out = sh(["stellar", "tx", "send", "--network", net], stdin=tx)
    except RuntimeError as e:  # e.g. TxBadAuth: fewer signatures than the threshold
        raise RuntimeError(str(e).splitlines()[-1]) from None
    try:
        res = json.loads(out)
        return f"{res.get('status')} {res.get('tx_hash')}"
    except json.JSONDecodeError:
        return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["setup", "invoke", "show"])
    ap.add_argument("--account", required=True)
    ap.add_argument("--network", default=NET)
    ap.add_argument("--signers", help="setup: comma-separated signers")
    ap.add_argument("--threshold", type=int, default=2)
    ap.add_argument("--sign", help="invoke: comma-separated signers to sign with")
    ap.add_argument("--id", help="invoke: contract id")
    ap.add_argument("--build-only", action="store_true", help="invoke: print the simulated, unsigned XDR")
    a, rest = ap.parse_known_args()
    if rest and rest[0] == "--":
        rest = rest[1:]
    if a.cmd == "show":
        print(json.dumps(show(a.account, a.network), indent=1))
    elif a.cmd == "setup":
        print(json.dumps(setup(a.account, a.signers.split(","), a.threshold, a.network), indent=1))
    else:
        if not a.id or not rest:
            raise SystemExit("invoke needs --id and -- <fn> <args>")
        print(invoke(a.account, (a.sign or "").split(",") if a.sign else [], a.id, rest, a.network,
                     a.build_only))


if __name__ == "__main__":
    sys.exit(main())
