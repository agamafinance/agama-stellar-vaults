#!/usr/bin/env python3
"""Go / no-go for opening mainnet (docs/MAINNET.md). Reads only: it signs and sends nothing. While the vault is closed
and the partner not in production it says NO-GO, as it should; scripts/monitor.py checks the closed system.

    python3 scripts/mainnet_preflight.py prepare   # before the deployment: what is still missing
    python3 scripts/mainnet_preflight.py deployed  # after it: roles, owners, caps and settings read on chain

Exit code 0 only when every check passes. ETH_RPCS (comma-separated) replaces the public Ethereum RPCs.
"""
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

import stellar_ms

DEP, EXAMPLE = "deployments/mainnet.json", "deployments/mainnet.example.json"
ETH = ["https://ethereum-rpc.publicnode.com", "https://eth.drpc.org", "https://ethereum-public.nodies.app",
       "https://1rpc.io/eth"]
ONE = 10_000_000
ROLES = ("curator", "operator", "reporter", "guardian", "valuationManager")  # hot keys, one account each
MIN_XLM = {"owner": 10, "settler": 10}
PARTNER_KEYS = ("masterVault", "oracle", "matchingEngine", "registry", "kyc")
FIXED = ("usdc", "usdcIssuer", "bond")  # checked values of the template, which nobody should have edited
G = re.compile(r"^G[A-Z2-7]{55}$")


class Report:
    def __init__(self):
        self.bad = 0

    def __call__(self, ok, what, detail=""):
        self.bad += not ok
        print(f"{'  ok  ' if ok else ' MISS '} {what}{': ' + str(detail) if detail and not ok else ''}")
        return ok


def todos(x, path=""):
    if isinstance(x, dict):
        return [t for k, v in x.items() if k != "_comment" for t in todos(v, f"{path}.{k}" if path else k)]
    if isinstance(x, list):
        return [t for i, v in enumerate(x) for t in todos(v, f"{path}[{i}]")]
    return [path] if isinstance(x, str) and "TODO" in x else []


def eth(method, params, tries=4):
    """The answer two RPCs agree on."""
    urls = [u for u in os.environ.get("ETH_RPCS", "").split(",") if u] or ETH
    seen = []
    for u in urls:
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        try:
            r = json.load(urllib.request.urlopen(urllib.request.Request(
                u, body, {"Content-Type": "application/json", "User-Agent": "agama-preflight"}), timeout=20))["result"]
        except Exception:
            continue
        if r in seen:
            return r
        seen.append(r)
    if tries:  # public RPCs refuse bursts
        time.sleep(4)
        return eth(method, params, tries - 1)
    raise RuntimeError(f"{method}: no two Ethereum RPCs agree")


def words(to, data):
    r = eth("eth_call", [{"to": to, "data": data}, "latest"])[2:]
    return [int(r[i:i + 64], 16) for i in range(0, len(r), 64)]


def multisig(check, d, role):
    acc, signers, m = d.get(role), d.get(f"{role}Signers") or [], d.get(f"{role}Threshold")
    if not check(bool(acc and G.match(acc)), f"{role}: account given", acc):
        return
    try:
        s = stellar_ms.show(acc, "mainnet")
    except Exception as e:
        check(False, f"{role}: account exists", type(e).__name__)
        return
    live = {k: w for k, w in s["signers"].items() if w}
    check(m == 2 and len(signers) == 3 and live == {k: 1 for k in signers} and set(s["thresholds"]) == {m},
          f"{role}: 2 of 3, its own key disabled", s)


def balances(check, d):
    for role in (*ROLES, "owner", "settler"):
        acc = d.get(role)
        if not acc or not G.match(acc):
            continue
        try:
            b = next(float(x["balance"]) for x in stellar_ms.account(acc, "mainnet")["balances"]
                     if x["asset_type"] == "native")
        except Exception as e:
            check(False, f"{role}: account funded", type(e).__name__)
            continue
        check(b >= MIN_XLM.get(role, 50), f"{role}: {b:,.0f} XLM", f"at least {MIN_XLM.get(role, 50)}")


def ethereum(check, d):
    p, t = d["partner"], d["treasury"]
    check(int(eth("eth_chainId", []), 16) == 1, "Ethereum RPCs are on chain 1")
    pending = [k for k in PARTNER_KEYS if not p.get(k)]
    check(not pending, "the partner's production addresses are given", ", ".join(pending))
    for name, a in [*((k, p[k]) for k in (*PARTNER_KEYS, "asset") if p.get(k)),
                    *((f"swap.{k}", p["swap"][k]) for k in ("pool", "router", "quoter")),
                    *((k, t[k]) for k in ("safe", "roles", "swapCondition", "burnCondition"))]:
        ok = re.match(r"^0x[0-9a-fA-F]{40}$", a or "")
        check(bool(ok) and len(eth("eth_getCode", [a, "latest"])) > 2, f"{name} is a contract on Ethereum", a)
    if re.match(r"^0x[0-9a-fA-F]{40}$", p.get("masterVault") or ""):
        nav = words(p["masterVault"], "0x07a2d13a" + f"{10 ** 6:064x}")[0]  # convertToAssets(1e6)
        check(900_000 < nav < 2_000_000, f"fund NAV readable: {nav / 1e6:.6f}")
    if re.match(r"^0x[0-9a-fA-F]{40}$", t["safe"]):
        owners = words(t["safe"], "0xa0e67e2b")  # getOwners()
        want = {int(o, 16) for o in t["owners"]}
        check(len(want) == 3 and set(owners[2:]) == want, "Safe owners are the three listed")
        check(words(t["safe"], "0xe75235b8")[0] == 2, "Safe threshold is 2")  # getThreshold()


def prepare(check, d):
    missing = todos(d)
    for m in missing:
        check(False, m, "to fill in")
    template = json.load(open(EXAMPLE))
    for k in FIXED:
        check(d.get(k) == template[k], f"{k} is the checked address", d.get(k))
    for k in ("cctpTokenMessenger", "messageTransmitter", "domain"):
        check(d["partnerBridge"].get(k) == template["partnerBridge"][k], f"partnerBridge.{k} is the checked value")
    roles = {r: d.get(r) for r in ROLES}
    for r, a in roles.items():
        check(bool(a and G.match(a)), f"{r}: account given", a)
    given = [a for a in (*roles.values(), d.get("owner"), d.get("settler")) if a]
    check(len(set(given)) == len(given), "every role has its own account")
    test = json.load(open("deployments/testnet-app.json"))
    old = {v for v in (*(test.get(r) for r in (*ROLES, "owner", "settler")), *test["ownerSigners"]) if v}
    people = [k for r in ("owner", "settler") for k in d.get(f"{r}Signers") or []]
    check(not old & {*given, *people}, "no testnet key is reused", old & {*given, *people})
    check(not set(people) & set(given), "no hot key is a multisig signer")
    multisig(check, d, "owner")
    multisig(check, d, "settler")
    check(not d.get("softwareSigners"), "the signers are hardware wallets held by three people", "software keys (closed launch)")
    balances(check, d)
    if not missing:
        ethereum(check, d)
        check(d["partnerBridge"]["recipient"].lower() == d["treasury"]["safe"].lower(), "CCTP mints to the Safe")
    git = subprocess.run(["git", "status", "--porcelain", "contracts", "Cargo.lock"], capture_output=True, text=True)
    check(git.returncode == 0 and not git.stdout.strip(), "contracts are committed", git.stdout.strip()[:200])


def deployed(check, d):
    c, me = d["contracts"], d["valuationManager"]

    def view(cid, fn, *a):
        for n in range(5):  # not --quiet: it hides the error; public RPCs refuse bursts
            try:
                out = stellar_ms.sh(["stellar", "contract", "invoke", "--network", "mainnet", "--source", me, "--send", "no",
                                     "--id", cid, "--", fn, *a])
                return json.loads(out) if out else None
            except RuntimeError as e:
                if n == 4 or "Error(Contract" in str(e) or "Invalid URL" in str(e):
                    raise
                time.sleep(3 * (n + 1))

    def is_(cid, fn, want, *a, name=None):
        try:
            got = view(cid, fn, *a)
        except RuntimeError as e:
            check(False, name or fn, "could not be read: " + str(e).splitlines()[-1][:200])
            return
        check(str(got) == str(want), f"{name or fn} = {want}", f"read {got}")
    check("deployStatus" not in d, "the deployment script ran to its end")
    for name, cid in c.items():
        is_(cid, "get_owner", d["owner"], name=f"{name}: owner")
    v, e, o, a = c["vault"], c["allocationEngine"], c["oracle"], c["privateCreditAdapter"]
    for fn, want in (("settler", d["settler"]), ("valuation_manager", me), ("engine", e), ("fee_receiver", d["feeReceiver"]),
                     ("sync_mode", "None"), ("total_assets_lifespan", 0), ("max_nav_gap_bps", 50),
                     ("guardrails_active", True), ("paused", False)):
        is_(v, fn, want, name=f"vault: {fn}")
    for name, cid in (("vault", v), ("engine", e), ("oracle", o)):
        is_(cid, "guardian", d["guardian"], name=f"{name}: guardian")
    is_(o, "confirmer", d["guardian"], name="oracle: confirmer")
    is_(o, "is_reporter", True, "--reporter", d["reporter"], name="oracle: reporter allowed")
    check(not d.get("softwareSigners"), "the signers are hardware wallets held by three people", "software keys (closed launch)")
    seed = int(view(v, "total_supply") or 0)
    check(seed >= 100 * ONE, f"the vault is seeded ({seed / ONE:,.2f} agUSD)", "100 USDC first")
    price = view(o, "lastprice", "--asset", json.dumps({"Other": d["partner"].get("feedSymbol", "FSHARE")}))
    check(bool(price) and time.time() - int(price["timestamp"]) < 3 * 86400, "the fund price is open and recent", price)
    if "etherfuseAdapter" in c:
        info = view(e, "adapter_info", "--adapter", c["etherfuseAdapter"])
        check(info["cap_bps"] == 0, "Etherfuse is at 0%", info)
    ethereum(check, d)
    check(int(eth("eth_getBalance", [d["treasury"]["bot"], "latest"]), 16) >= 10 ** 16, "the bot has 0.01 ETH")


def main():
    stage = sys.argv[1] if len(sys.argv) > 1 else ""
    if stage not in ("prepare", "deployed"):
        raise SystemExit(__doc__)
    path = DEP if os.path.exists(DEP) else EXAMPLE
    print(f"{stage}: {path}")
    check = Report()
    {"prepare": prepare, "deployed": deployed}[stage](check, json.load(open(path)))
    print(f"\n{'GO' if not check.bad else f'NO-GO: {check.bad} point(s) to settle'}")
    return 1 if check.bad else 0


if __name__ == "__main__":
    sys.exit(main())
