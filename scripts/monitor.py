#!/usr/bin/env python3
"""Watches the mainnet system while it is closed (docs/MAINNET.md, "Closed launch"): no fund, nothing invested, no key.

    python3 scripts/monitor.py --deployment deployments/mainnet.json | python3 scripts/alert.py tee monitor

One round: every contract still belongs to the multisig, roles, wiring and Wasm are the deployed ones, nothing is
paused, deposits are closed, the vault's USDC covers what it owes, nothing left for the fund, the two Stellar multisigs
and the Safe keep their signers and thresholds, fees are funded. The keeper and the watchdog replace it once the
partner is in production.
"""
import argparse
import json
import os
import re
import sys
import time

import stellar_ms

ONE = 10_000_000
ETH = ["https://ethereum-rpc.publicnode.com", "https://eth.drpc.org", "https://eth.llamarpc.com"]
ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--deployment", required=True)
ap.add_argument("--status", help="JSON file for the daily report")
ap.add_argument("--state", help="JSON file: the Wasm hashes seen at the first round")
ap.add_argument("--min-xlm", type=float, default=1.5, help="spendable XLM under which an account is reported")


def say(level, msg):
    print(f"{time.strftime('%FT%T', time.gmtime())} {level} {msg}", flush=True)


def retry(f, *a):
    for n in range(4):
        try:
            return f(*a)
        except Exception:
            if n == 3:
                raise
            time.sleep(3 * (n + 1))


def judge(d, seen):
    """What is wrong in what was read: [(code, message)]. No reading here, so it can be tested."""
    out = []
    c, own = d["contracts"], d["owner"]
    for name in c:
        if seen["owner"][name] != own:
            out.append(("closed.changed", f"{name} belongs to {seen['owner'][name]}, not to the multisig"))
        if seen["paused"].get(name):
            out.append(("closed.paused", f"{name} is paused"))
        if seen["wasm"][name] != seen["wasm_ref"][name]:
            out.append(("closed.changed", f"{name} runs another Wasm: {seen['wasm'][name]}"))
    for what, (got, want) in seen["roles"].items():
        if got != want:
            out.append(("closed.changed", f"{what} is {got}, expected {want}"))
    if seen["max_cap"] != 0:
        out.append(("closed.open", f"max_cap is {seen['max_cap'] / ONE:,.2f} USDC: the vault takes deposits"))
    if seen["usdc"] + 10 < seen["live"]:
        out.append(("closed.short", f"the vault holds {seen['usdc'] / ONE:,.7f} USDC for {seen['live'] / ONE:,.7f} of value"))
    if seen["pending"]:
        out.append(("closed.request", f"{seen['pending'] / ONE:,.2f} agUSD of redemptions wait: propose, sign, claim"))
    for role, s in seen["multisig"].items():
        live = {k: w for k, w in s["signers"].items() if w}
        if live != {k: 1 for k in d[f"{role}Signers"]} or set(s["thresholds"]) != {d[f"{role}Threshold"]}:
            out.append(("closed.changed", f"the {role} multisig changed: {json.dumps(s)}"))
    owners, threshold, want = seen["safe"]
    if owners != want or threshold != d["treasury"]["threshold"]:
        out.append(("closed.changed", f"the Safe has {len(owners)} owners, threshold {threshold}"))
    low = [f"{r} {b:,.1f}" for r, b in seen["xlm"].items() if b < seen["min_xlm"]]
    if low:
        out.append(("xlm.low", f"spendable XLM: {', '.join(low)}"))
    return out


def read(a, d):
    import mainnet_preflight as pf  # its Ethereum reads: two RPCs must agree
    net, me, c = d["network"], d["valuationManager"], d["contracts"]

    def view(cid, fn, *args):
        out = retry(stellar_ms.sh, ["stellar", "contract", "invoke", "--quiet", "--network", net, "--source", me, "--send",
                                    "no", "--id", cid, "--", fn, *args])
        return json.loads(out) if out else None
    v, e, o, ad = c["vault"], c["allocationEngine"], c["oracle"], c["privateCreditAdapter"]
    s = {"owner": {n: view(cid, "get_owner") for n, cid in c.items()},
         "paused": {n: view(c[n], "paused") for n in ("vault", "allocationEngine")},
         "roles": {"vault settler": (view(v, "settler"), d["settler"]),
                   "vault valuation manager": (view(v, "valuation_manager"), d["valuationManager"]),
                   "vault engine": (view(v, "engine"), e),
                   "vault guardian": (view(v, "guardian"), d["guardian"]),
                   "engine guardian": (view(e, "guardian"), d["guardian"]),
                   "oracle guardian": (view(o, "guardian"), d["guardian"]),
                   "engine adapters": (sorted(view(e, "adapters")), sorted([ad, c["etherfuseAdapter"]]))},
         "max_cap": int(view(v, "max_cap")), "live": int(view(v, "live_valuation")),
         "usdc": int(view(d["usdc"], "balance", "--id", v)), "min_xlm": a.min_xlm,
         "supply": int(view(v, "total_supply")), "total": int(view(v, "total_assets"))}
    s["pending"] = 0
    first, end = view(v, "redeem_request_bounds")
    for who in {r["controller"] for i in range(first, end) if (r := view(v, "redeem_request_at", "--seq", i))}:
        s["pending"] += int(view(v, "pending_redeem_request", "--controller", who))
    s["wasm"] = {n: retry(wasm, net, cid) for n, cid in c.items()}
    s["multisig"], s["xlm"] = {}, {}
    for role in ("owner", "settler", "valuationManager", "reporter", "guardian", "curator", "operator"):
        acc = retry(stellar_ms.account, d[role], net)
        bal = next(float(b["balance"]) for b in acc["balances"] if b["asset_type"] == "native")
        s["xlm"][role] = bal - (2 + acc["subentry_count"]) * 0.5  # less the account's locked reserve
        if role in ("owner", "settler"):
            s["multisig"][role] = retry(stellar_ms.show, d[role], net)
    t = d["treasury"]
    if net == "mainnet":
        words = retry(pf.words, t["safe"], "0xa0e67e2b")
        s["safe"] = (set(words[2:]), retry(pf.words, t["safe"], "0xe75235b8")[0], {int(x, 16) for x in t["owners"]})
    else:
        s["safe"] = (set(), t["threshold"], set())
    return s


def wasm(net, cid):
    out = stellar_ms.sh(["stellar", "ledger", "entry", "fetch", "contract-data", "--network", net, "--contract", cid,
                         "--instance"])
    return re.search(r'"wasm":\s*"([0-9a-f]{64})"', out).group(1)


def main():
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    try:
        s = read(a, d)
    except Exception as e:
        say("ALERT", f"[health.error] monitor: {(str(e).strip().splitlines() or [type(e).__name__])[-1][-300:]}")
        return 0
    ref = d.get("wasm")
    if not ref and a.state and os.path.exists(a.state):
        ref = json.load(open(a.state))["wasm"]
    s["wasm_ref"] = ref or s["wasm"]
    if a.state:
        with open(a.state, "w") as f:
            json.dump({"wasm": s["wasm_ref"]}, f)
    bad = judge(d, s)
    for code, msg in bad:
        say("ALERT", f"[{code}] {msg}")
    say("INFO", f"monitor: {len(bad)} problem(s); {s['usdc'] / ONE:,.2f} USDC in the vault, {s['supply'] / ONE:,.2f} agUSD, "
                f"deposits {'closed' if not s['max_cap'] else 'OPEN'}, lowest XLM {min(s['xlm'].values()):,.1f}")
    if a.status:
        with open(a.status, "w") as f:
            json.dump({"time": int(time.time()), "total": s["live"] / ONE, "liquid": s["usdc"] / ONE,
                       "supply": s["supply"] / ONE, "xlm": s["xlm"]}, f)
    return 0


if __name__ == "__main__":
    sys.exit(main())
