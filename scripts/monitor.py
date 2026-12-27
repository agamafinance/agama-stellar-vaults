#!/usr/bin/env python3
"""Watches the mainnet system while it is closed (docs/MAINNET.md, "Closed launch"): no fund, no key.

    python3 scripts/monitor.py --deployment deployments/mainnet.json | python3 scripts/alert.py tee monitor

One round compares with the deployment file: owners, roles, every setting, the code of each contract, the bridge's
recipient, the oracle's feeds (the fund share's is closed), the two Stellar multisigs, and on Ethereum the Safe's owners,
threshold, modules, guard and nonce. It checks that the deposit cap is the recorded one, that the vault's free USDC and its Stablebonds
make up its value, that the bond price is fresh and that nobody waits for an exit. Against its previous round, it checks that the
share price did not jump and that no key the automatic system leaves alone has signed. It also checks that no contract is
about to expire and that the app answers. The keeper and the watchdog replace it once the partner is in production.
"""
import argparse
import json
import re
import sys
import time
import urllib.request

import stellar_ms

ONE = 10_000_000
BOND_LATE = 36 * 3600  # the price is pushed once a day, the adapter refuses it after 3 days
BOND_NOISE = 100_000  # 0.01 USDC: a price pushed between two reads
REQUEST_LATE = 3600  # auto.py settles within half an hour
SHARE_JUMP_BPS = 50  # between two rounds; the bonds are capped at 15%, so a 3% day of theirs is under it
TTL_LOW = 20 * 17_280  # ledgers, about 20 days: the keeper extends well before
IDLE = ("owner", "guardian", "curator", "operator")  # no machine signs with them while the vault is settled by auto.py
APP = "https://app.agama.finance/stellar/agUSD"
BLIND = 3  # exit code: something could not be read, so this round vouches for nothing
ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--deployment", required=True)
ap.add_argument("--status", help="JSON file for the daily report")
ap.add_argument("--record", action="store_true", help="write what is on chain now into the deployment file")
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


# Every setting read on chain and compared with `settings` in the deployment file (recorded with --record).
VIEWS = {
    "vault": ("settler", "valuation_manager", "engine", "guardian", "fee_receiver", "fee_rates", "sync_mode", "state",
              "total_assets_lifespan", "guardrails", "guardrails_active", "max_nav_gap_bps", "min_deposit", "min_redeem",
              "redeem_cherry_pick", "paused", "get_owner"),
    "allocationEngine": ("curator", "guardian", "adapters", "reserve_floor_bps", "paused", "get_owner"),
    "oracle": ("guardian", "confirmer", "get_owner"),
    "privateCreditAdapter": ("config", "bridge", "transmitter", "loss_budget_bps", "units", "in_transit", "get_owner"),
    "etherfuseAdapter": ("config", "max_transit", "loss_budget_bps", "bonds", "usdc_in_transit", "bonds_in_transit",
                         "get_owner"),
}
SAFE_GUARD = "0x4a204f620c8c5ccdca3fd54d003badd85ba500436a431f0cbda4f558c93c34c8"  # keccak("guard_manager.guard.address")


def judge(d, seen):
    """What is wrong in what was read: [(code, message)]. No reading here, so it can be tested. A side that could not be
    read is absent from `seen`: main reports it, and the other side is judged all the same."""
    out = []

    def changed(what, got, want):
        if got != want:
            out.append(("closed.changed", f"{what}: {json.dumps(got)}, expected {json.dumps(want)}"))
    if "settings" in seen:
        for what in sorted({*seen["settings"], *d["settings"]}):
            changed(what, seen["settings"].get(what), d["settings"].get(what))
        for name, h in seen["wasm"].items():
            changed(f"{name} code", h, d["wasm"][name])
        if seen["max_cap"] != d.get("maxCap", 0):
            out.append(("closed.open", f"max_cap is {seen['max_cap'] / ONE:,.2f} USDC, expected {d.get('maxCap', 0) / ONE:,.2f}"))
        # live is None when the adapter's price is too old: said below, and nothing to compare with
        if seen["live"] is not None and min(seen["usdc"], seen["liquid"]) + seen["invested"] + BOND_NOISE < seen["live"]:
            out.append(("closed.short", f"the vault holds {seen['usdc'] / ONE:,.7f} USDC ({seen['liquid'] / ONE:,.7f} free) and "
                                        f"{seen['invested'] / ONE:,.7f} of bonds for {seen['live'] / ONE:,.7f} of value"))
        if d["settings"]["etherfuseAdapter bonds"] not in (None, "0"):
            if seen["bond_price"] is None:
                out.append(("bond.halted", "the bond feed gives no price: the vault cannot be valued"))
            elif seen["now"] - int(seen["bond_price"]["timestamp"]) > BOND_LATE:
                out.append(("bond.late", f"the bond price is {(seen['now'] - int(seen['bond_price']['timestamp'])) // 3600} h "
                                         "old, refused after 72 h: scripts/bond_price.py does not publish it"))
        if seen.get("deposits") and seen["now"] - seen["deposits_since"] > REQUEST_LATE:
            out.append(("closed.deposit", f"{seen['deposits'] / ONE:,.2f} USDC of deposits wait for over an hour"))
        if seen["pending"] and seen["now"] - seen["pending_since"] > REQUEST_LATE:
            out.append(("closed.request", f"{seen['pending'] / ONE:,.2f} agUSD of redemptions wait for over an hour"))
        for role, s in seen["multisig"].items():
            live = {k: w for k, w in s["signers"].items() if w}
            changed(f"{role} signers", live, {k: 1 for k in d[f"{role}Signers"]})
            changed(f"{role} thresholds", sorted(set(s["thresholds"])), [d[f"{role}Threshold"]])
        low = [f"{r} {b:,.1f}" for r, b in seen["xlm"].items() if b < seen["min_xlm"]]
        if low:
            out.append(("xlm.low", f"spendable XLM: {', '.join(low)}"))
        old = seen.get("before") or {}
        if old.get("supply") and old.get("assets") and seen["supply"]:
            was, now = old["assets"] / old["supply"], seen["assets"] / seen["supply"]
            if abs(now / was - 1) * 10_000 > SHARE_JUMP_BPS:
                out.append(("share.moved", f"agUSD: {was:.6f} -> {now:.6f} USDC ({(now / was - 1) * 10_000:+.0f} bps) since the last round"))
        for role, n in (old.get("sequence") or {}).items():
            if seen["sequence"].get(role, n) != n:
                out.append(("key.used", f"{role}: {seen['sequence'][role] - n} transaction(s) since the last round"))
        short = [f"{n} {left / 17_280:.0f} days" for n, left in seen["ttl"].items() if left < TTL_LOW]
        if short:
            out.append(("ttl.low", f"live for: {', '.join(short)}"))
    if seen.get("app"):
        out.append(("app.down", seen["app"]))
    for what, got in seen.get("ethereum", {}).items():
        changed(what, got, d["treasury"]["watched"].get(what))
    return out


def viewer(d):
    def view(cid, fn, *args):
        out = retry(stellar_ms.sh, ["stellar", "contract", "invoke", "--network", d["network"], "--source",
                                    d["valuationManager"], "--send", "no", "--id", cid, "--", fn, *args])
        return json.loads(out) if out else None
    return view


def settings(d, view):
    c = d["contracts"]
    s = {f"{n} {fn}": view(c[n], fn) for n, fns in VIEWS.items() for fn in fns}
    for a in ("privateCreditAdapter", "etherfuseAdapter"):
        s[f"{a} cap"] = view(c["allocationEngine"], "adapter_info", "--adapter", c[a])
    s["oracle reporter"] = view(c["oracle"], "is_reporter", "--reporter", d["reporter"])
    for feed in ({"Other": d["partner"].get("feedSymbol", "FSHARE")}, {"Stellar": d["bond"]}):
        name = "fund share" if "Other" in feed else "bond"
        s[f"oracle {name} feed"] = view(c["oracle"], "feed_config", "--asset", json.dumps(feed))
        s[f"oracle {name} guard"] = view(c["oracle"], "guard", "--asset", json.dumps(feed))
        if name == "fund share":  # closed; the bond's moves every day (read_stellar)
            s[f"oracle {name} price"] = view(c["oracle"], "lastprice", "--asset", json.dumps(feed))
    return s


def read_stellar(a, d):
    net, c, view = d["network"], d["contracts"], viewer(d)
    v = c["vault"]
    price = view(c["oracle"], "lastprice", "--asset", json.dumps({"Stellar": d["bond"]}))

    def value(cid, fn):  # fails when the bond price is missing or too old: judge says so, any other failure is a blind round
        try:
            return int(view(cid, fn))
        except Exception:
            if price and time.time() - int(price["timestamp"]) < BOND_LATE:
                raise
            return None
    s = {"settings": settings(d, view), "max_cap": int(view(v, "max_cap")), "live": value(v, "live_valuation"),
         "invested": value(c["etherfuseAdapter"], "total_value") or 0, "bond_price": price, "now": int(time.time()),
         "liquid": int(view(v, "liquid_assets")), "usdc": int(view(d["usdc"], "balance", "--id", v)), "min_xlm": a.min_xlm,
         "supply": int(view(v, "total_supply")), "pending": int(view(v, "pending_shares")),
         "deposits": int(view(v, "pending_assets")),
         "assets": int(view(v, "total_assets")), "wasm": {}, "ttl": {}, "multisig": {}, "xlm": {}, "sequence": {}}
    for n, cid in c.items():
        s["wasm"][n], s["ttl"][n] = retry(instance, net, cid)
    for h in set(s["wasm"].values()):
        s["ttl"][f"code {h[:8]}"] = retry(ttl_left, ["contract-code", "--network", net, "--wasm-hash", h])[1]
    for side, n in (("deposit", "deposits"), ("redeem", "pending")):
        s[f"{n}_since"] = oldest(view, v, side) if s[n] else 0
    for role in ("owner", "settler", "valuationManager", "reporter", "guardian", "curator", "operator"):
        acc = retry(stellar_ms.account, d[role], net)
        bal = next(float(b["balance"]) for b in acc["balances"] if b["asset_type"] == "native")
        s["xlm"][role] = bal - (2 + acc["subentry_count"]) * 0.5  # less the account's locked reserve
        if role in IDLE:
            s["sequence"][role] = int(acc["sequence"])
        if d.get(f"{role}Threshold"):
            s["multisig"][role] = retry(stellar_ms.show, d[role], net)
    return s


def oldest(view, vault, side):
    """When the first request still listed was made; now if it is gone meanwhile."""
    first, end = (int(x) for x in view(vault, f"{side}_request_bounds"))
    for seq in range(first, end):
        r = view(vault, f"{side}_request_at", "--seq", str(seq))
        if r:
            return int(r["requested_at"])
    return int(time.time())


def read_ethereum(d):
    """The Safe and its Roles module, two RPCs agreeing. The Safe's nonce moves with every transaction of its owners, so
    a change of policy shows there too: Roles belongs to the Safe."""
    import mainnet_preflight as pf
    t = d["treasury"]

    def addresses(to, data):  # address[] first, whatever follows
        w = pf.words(to, data)
        i = w[0] // 32
        return sorted(f"0x{x:040x}" for x in w[i + 1:i + 1 + w[i]])
    page = "0xcc2f8452" + f"{1:064x}" + f"{20:064x}"  # getModulesPaginated(0x1, 20)
    return {"Safe owners": addresses(t["safe"], "0xa0e67e2b"), "Safe threshold": pf.words(t["safe"], "0xe75235b8")[0],
            "Safe nonce": pf.words(t["safe"], "0xaffed0e0")[0], "Safe modules": addresses(t["safe"], page),
            "Safe guard": pf.eth("eth_getStorageAt", [t["safe"], SAFE_GUARD, "latest"]),
            "Safe singleton": pf.eth("eth_getStorageAt", [t["safe"], "0x0", "latest"]),
            "Roles owner": f"0x{pf.words(t['roles'], '0x8da5cb5b')[0]:040x}", "Roles members": addresses(t["roles"], page)}


def ttl_left(args):
    """A ledger entry as the CLI prints it, and the ledgers left before it is archived."""
    out = stellar_ms.sh(["stellar", "ledger", "entry", "fetch", *args])
    r = json.loads(out)
    return out, r["entries"][0]["liveUntilLedgerSeq"] - r["latestLedger"]


def instance(net, cid):
    out, left = ttl_left(["contract-data", "--network", net, "--contract", cid, "--instance"])
    return re.search(r'"wasm":\s*"([0-9a-f]{64})"', out).group(1), left


def app_down(url=APP):
    """Why the vault's page does not open, or None. Three tries, 20 s apart."""
    for n in range(3):
        if n:
            time.sleep(20)
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "agama-monitor"}), timeout=20) as r:
                if b"agUSD" in r.read():
                    return None
                why = "opens without its content"
        except Exception as e:
            why = f"{type(e).__name__} {getattr(e, 'code', '')}".rstrip()
    return f"{url}: {why}"


def previous(path):
    try:
        with open(path) as f:
            return json.load(f).get("raw")
    except (OSError, TypeError, ValueError):
        return None


def main():
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    if a.record:  # after a deployment or a change made on purpose: read it, then check the diff of the file
        d["settings"] = settings(d, viewer(d))
        d["treasury"]["watched"] = read_ethereum(d)
        with open(a.deployment, "w") as f:
            json.dump(d, f, indent=2)
            f.write("\n")
        return 0
    s, blind = {}, 0
    for side, read in (("Stellar", lambda: s.update(read_stellar(a, d))),
                       ("Ethereum", lambda: s.update(ethereum=read_ethereum(d)))):
        if side == "Ethereum" and d["network"] != "mainnet":
            continue
        try:
            read()
        except Exception as e:
            blind += 1
            say("ALERT", f"[health.error] monitor, {side} not read: "
                         f"{(str(e).strip().splitlines() or [type(e).__name__])[-1][-300:]}")
    s["before"] = previous(a.status)
    if d["network"] == "mainnet":
        s["app"] = app_down()
    bad = judge(d, s)
    for code, msg in bad:
        say("ALERT", f"[{code}] {msg}")
    if "settings" in s:
        say("INFO", f"monitor: {len(bad)} problem(s); {s['usdc'] / ONE:,.2f} USDC in the vault, "
                    f"{s['invested'] / ONE:,.2f} in bonds, {s['supply'] / ONE:,.2f} agUSD, "
                    f"deposits {'closed' if not s['max_cap'] else 'open'}, cap {s['max_cap'] / ONE:,.0f} USDC, {len(s['settings'])} settings and the Safe checked, "
                    f"lowest XLM {min(s['xlm'].values()):,.1f}")
        if a.status:
            with open(a.status, "w") as f:
                json.dump({"time": int(time.time()), "total": (s["live"] or s["usdc"]) / ONE, "liquid": s["usdc"] / ONE,
                           "supply": s["supply"] / ONE, "xlm": s["xlm"],
                           "raw": {k: s[k] for k in ("assets", "supply", "sequence")}}, f)
    return BLIND if blind else 0


if __name__ == "__main__":
    sys.exit(main())
