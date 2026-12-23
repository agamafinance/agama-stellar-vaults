#!/usr/bin/env python3
"""A settlement signed by people: the vault's settler is a native M-of-N Stellar account (docs/GOVERNANCE.md).

The watchdog verifies a proposed valuation, builds the `settle` transaction and sends it as a file on Telegram
(alert `settle.sign`). It holds no signing key. Each signer runs, on their own computer:

    # what it does, checked against the chain; nothing is signed
    python3 scripts/settle_ms.py show settle-1a2b3c4d.xdr --deployment deployments/mainnet.json

    # first signer: writes settle-1a2b3c4d.signed.xdr, to pass on to the next one
    python3 scripts/settle_ms.py sign settle-1a2b3c4d.xdr --deployment deployments/mainnet.json --ledger

    # last signer: signs and sends
    python3 scripts/settle_ms.py sign settle-1a2b3c4d.signed.xdr --deployment deployments/mainnet.json --ledger --send

`sign` refuses a file that is anything else than one `settle`, on the deployment's vault, from its settler account, for
the number proposed on chain right now. The file is not trusted: a stolen watchdog cannot have another call signed.

Without the watchdog (the first deposit of a new vault), `build` prepares the pending proposal, deposits only:

    python3 scripts/settle_ms.py build seed.xdr --deployment deployments/mainnet.json
"""
import argparse
import json
import os
import subprocess
import sys
import time

ONE = 10_000_000
BPS = 10_000
VALID_SECS = 24 * 3600  # a prepared transaction cannot be sent after this; the watchdog then prepares another
INCLUSION_FEE = 1_000_000  # stroops, a maximum: signed hours before it is sent, whatever the fees are then


def sh(args, stdin=None):
    r = subprocess.run([str(a) for a in args], input=stdin, capture_output=True, text=True, timeout=300)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:4]))}: {(r.stderr.strip() or r.stdout.strip())[-600:]}")
    return r.stdout.strip()


def decode(xdr):
    return json.loads(sh(["stellar", "tx", "decode"], stdin=xdr))


def tx_hash(xdr, net):
    return sh(["stellar", "tx", "hash", "--network", net], stdin=xdr)


def sequence(account, net):
    out = json.loads(sh(["stellar", "ledger", "entry", "fetch", "account", "--network", net, "--account", account]))
    return int(out["entries"][0]["val"]["account"]["seq_num"])


def build(net, account, vault, total, mode, picks, now=None):
    """The simulated, unsigned `settle`, valid VALID_SECS: {xdr, hash, seq, expires}."""
    xdr = sh(["stellar", "contract", "invoke", "--network", net, "--source", account, "--build-only",
              "--inclusion-fee", INCLUSION_FEE, "--id", vault, "--", "settle", "--total_assets", total,
              "--mode", json.dumps(mode), "--redeem_picks", json.dumps([[who, str(n)] for who, n in picks])])
    env = decode(sh(["stellar", "tx", "simulate", "--network", net, "--source", account], stdin=xdr))
    expires = int(now or time.time()) + VALID_SECS
    env["tx"]["tx"]["cond"] = {"time": {"min_time": "0", "max_time": str(expires)}}
    xdr = sh(["stellar", "tx", "encode"], stdin=json.dumps(env))
    return {"xdr": xdr, "hash": tx_hash(xdr, net), "seq": int(env["tx"]["tx"]["seq_num"]), "expires": expires}


def inspect(env, vault, account):
    """What a decoded envelope settles; raises ValueError unless it is one plain `settle` on `vault` from `account`."""
    if set(env) != {"tx"}:
        raise ValueError("not an ordinary transaction")
    tx, signatures = env["tx"]["tx"], env["tx"].get("signatures") or []
    if tx["source_account"] != account:
        raise ValueError(f"its source is {tx['source_account']}, not the settler {account}")
    if len(tx["operations"]) != 1:
        raise ValueError(f"it has {len(tx['operations'])} operations, expected 1")
    op = tx["operations"][0]
    if op.get("source_account") not in (None, account) or set(op["body"]) != {"invoke_host_function"}:
        raise ValueError("its operation is not a contract call from the settler")
    call = op["body"]["invoke_host_function"]
    fn = call["host_function"].get("invoke_contract")
    if not fn or fn["contract_address"] != vault or fn["function_name"] != "settle" or len(fn["args"]) != 3:
        raise ValueError(f"it does not call settle on the vault {vault}")
    for a in call.get("auth") or []:
        root = a["root_invocation"]
        if a["credentials"] != "source_account" or root["function"] != {"contract_fn": fn} or root["sub_invocations"]:
            raise ValueError("it authorizes something else than this settle")
    total, mode, picks = fn["args"]
    cond = tx.get("cond")
    return {"total": int(total["i128"]), "mode": mode["vec"][0]["symbol"],
            "picks": [(p["vec"][0]["address"], int(p["vec"][1]["i128"])) for p in picks["vec"] or []],
            "seq": int(tx["seq_num"]), "fee": int(tx["fee"]), "signatures": len(signatures),
            "expires": int(cond["time"]["max_time"]) if isinstance(cond, dict) and "time" in cond else 0}


def view(net, account, vault, fn):
    out = sh(["stellar", "contract", "invoke", "--quiet", "--network", net, "--source", account, "--send", "no",
              "--id", vault, "--", fn])
    return json.loads(out) if out else None


def verify(xdr, d):
    """The settlement in `xdr` if it can be signed now; raises ValueError with the reason not to."""
    net, vault, account = d["network"], d["contracts"]["vault"], d["settler"]
    t = inspect(decode(xdr), vault, account)
    if view(net, account, vault, "settler") != account:
        raise ValueError("the vault has another settler than the deployment file")
    proposed = view(net, account, vault, "proposed_valuation")
    if proposed is None:
        raise ValueError("no valuation is proposed: it was settled already")
    if int(proposed) != t["total"]:
        raise ValueError(f"it settles {t['total'] / ONE:,.7f} USDC but {int(proposed) / ONE:,.7f} is proposed: it was "
                         "replaced, wait for the new file")
    if t["expires"] and t["expires"] <= time.time():
        raise ValueError("it has expired: wait for the new file")
    if t["seq"] != sequence(account, net) + 1:
        raise ValueError("the settler account sent another transaction since: wait for the new file")
    t["live"] = int(view(net, account, vault, "live_valuation"))
    t["supply"] = int(view(net, account, vault, "total_supply"))
    return t


def describe(t, d, digest):
    gap = (t["total"] - t["live"]) * BPS / t["live"] if t["live"] else 0
    lines = [f"Settlement on {d['network']}, vault {d['contracts']['vault']}",
             f"  value of the vault  {t['total'] / ONE:,.7f} USDC ({gap:+.1f} bps from the vault's own live valuation)",
             f"  price of one agUSD  {t['total'] / t['supply']:.7f} USDC" if t["supply"] else "  no agUSD exists yet",
             f"  serves              {t['mode']}; {len(t['picks'])} redemptions, "
             f"{sum(n for _, n in t['picks']) / ONE:,.2f} agUSD",
             *[f"    {n / ONE:>16,.7f} agUSD  {who}" for who, n in t["picks"]],
             f"  signatures          {t['signatures']} of {d.get('settlerThreshold', '?')}",
             f"  at most             {t['fee'] / ONE:.4f} XLM of fees",
             f"  hash                {digest}",
             "Compare the hash with the one on the hardware wallet."]
    return "\n".join(lines)


def signed_name(path):
    return path if path.endswith(".signed.xdr") else (path[:-4] if path.endswith(".xdr") else path) + ".signed.xdr"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("cmd", choices=["build", "show", "sign"])
    ap.add_argument("file")
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--ledger", action="store_true", help="sign with a Ledger")
    ap.add_argument("--lab", action="store_true", help="sign in lab.stellar.org (other wallets)")
    ap.add_argument("--key", help="sign with a stellar-cli identity (testnet)")
    ap.add_argument("--send", action="store_true", help="send it once signed: the last signer")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    if a.cmd == "build":
        total = view(d["network"], d["settler"], d["contracts"]["vault"], "proposed_valuation")
        if total is None:
            raise SystemExit("no valuation is proposed")
        t = build(d["network"], d["settler"], d["contracts"]["vault"], int(total), "Deposit", [])
        with open(a.file, "w") as f:
            f.write(t["xdr"] + "\n")
    xdr = open(a.file).read().strip()
    try:
        t = verify(xdr, d)
    except ValueError as e:
        raise SystemExit(f"DO NOT SIGN: {e}")
    print(describe(t, d, tx_hash(xdr, d["network"])))
    if a.cmd != "sign":
        return 0
    how = [["--sign-with-ledger"]] * a.ledger + [["--sign-with-lab"]] * a.lab + [["--sign-with-key", a.key]] * bool(a.key)
    if len(how) != 1:
        raise SystemExit("sign needs exactly one of --ledger, --lab, --key")
    if a.key and d["network"] != "testnet" and not d.get("softwareSigners"):
        raise SystemExit("--key is for testnet, or a closed vault (softwareSigners): the signers are hardware wallets")
    xdr = sh(["stellar", "tx", "sign", "--network", d["network"], *how[0]], stdin=xdr)
    out = signed_name(a.file)
    with open(out + ".tmp", "w") as f:
        f.write(xdr + "\n")
    os.replace(out + ".tmp", out)
    n, need = len(decode(xdr)["tx"]["signatures"]), int(d["settlerThreshold"])
    print(f"signed ({n} of {need}): {out}")
    if a.send and n < need:
        raise SystemExit(f"not sent: {need - n} signature(s) missing")
    if a.send:
        res = json.loads(sh(["stellar", "tx", "send", "--network", d["network"]], stdin=xdr))
        print(f"sent: {res.get('status')} {res.get('tx_hash')}")
        return 0 if res.get("status") == "SUCCESS" else 1
    print("pass it on to the next signer" if n < need else "enough signatures: send it with sign --send, or stellar tx send")
    return 0


if __name__ == "__main__":
    sys.exit(main())
