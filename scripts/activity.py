#!/usr/bin/env python3
"""Vault activity on Telegram (docs/ALERTS.md, "Activité"): who asked to deposit or to exit, what was settled, how much.

    activity.py --deployment deployments/testnet-app.json --state /data/activity-state.json [--status /data/status.json]

Each run reads the vault's events since the last run (Soroban RPC getEvents, paged: one request scans at most
10,000 ledgers) and keeps them. It sends:
  - at once, with sound: a deposit request or an exit request of ACTIVITY_BIG_USDC or more (default 1,000);
  - every ACTIVITY_DIGEST_SECS (default 3600), silently: the summary of the period, only if something happened;
  - every ACTIVITY_DAY_SECS (default 86400), silently, even on a quiet day: money in, money out (as settled),
    net, and the vault's value change split into flows and performance.
Claims are left out: they only deliver what a settlement already counted. So are synchronous deposits and exits.
The first run starts at the current ledger (no history replayed). Amounts: USDC and agUSD both have 7 decimals.
Needs the stellar CLI (XDR decoding) and the Telegram variables of scripts/alert.py.
"""
import argparse
import json
import os
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import alert  # noqa: E402

ONE = 10 ** 7
RPC = {"testnet": "https://soroban-testnet.stellar.org", "mainnet": "https://mainnet.sorobanrpc.com"}
EXPLORER = "https://stellar.expert/explorer/{net}/tx/{tx}"
# kind -> the amounts its event carries (USDC `assets`, agUSD `shares`); a settlement is one event for the whole epoch
KINDS = {"deposit_requested": ("assets",), "deposit_cancelled": ("assets",), "deposits_settled": ("assets",),
         "redeem_requested": ("shares",), "redeem_cancelled": ("shares",), "redeems_settled": ("assets", "shares"),
         "burn": ("amount",)}
MAX_PAGES = 40


def log(level, msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)


def rpc(url, method, params):
    req = urllib.request.Request(url, json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode(),
                                 {"Content-Type": "application/json", "User-Agent": "agama-keeper"})
    out = json.load(urllib.request.urlopen(req, timeout=30))
    if "error" in out:
        raise RuntimeError(f"{method}: {out['error'].get('message', out['error'])}")
    return out["result"]


def decode(blobs):
    """Base64 ScVals -> JSON, in one stellar CLI call."""
    if not blobs:
        return []
    out = subprocess.run(["stellar", "xdr", "decode", "--type", "ScVal", "--input", "single-base64", "--output", "json",
                          *blobs], capture_output=True, text=True, check=True, timeout=120).stdout.splitlines()
    if len(out) != len(blobs):
        raise RuntimeError(f"decoded {len(out)} values out of {len(blobs)}")
    return [json.loads(x) for x in out]


def fetch(url, vault, cursor):
    """Raw vault events after `cursor` (or from the current ledger when there is none) and the new cursor."""
    if cursor is None:
        latest = rpc(url, "getLatestLedger", {})["sequence"]
        return [], None, latest
    flt = [{"type": "contract", "contractIds": [vault]}]
    if isinstance(cursor, int):  # a ledger: the first run's starting point
        params = {"startLedger": cursor, "filters": flt, "pagination": {"limit": 100}}
    else:
        params = {"filters": flt, "pagination": {"limit": 100, "cursor": cursor}}
    events = []
    for _ in range(MAX_PAGES):
        res = rpc(url, "getEvents", params)
        events += res["events"]
        cursor = res["cursor"]
        params = {"filters": flt, "pagination": {"limit": 100, "cursor": cursor}}
        if int(cursor.split("-")[0]) >> 32 >= res["latestLedger"]:
            break
    return events, cursor, None


def field(v, name):
    for kv in v.get("map", []):
        if kv["key"].get("symbol") == name:
            return next(iter(kv["val"].values()))
    return None


def simplify(raw, vault=None):
    """Raw events -> [{kind, who, usdc|agusd, tx, t}] for the kinds the digest shows. The vault burning the shares
    it settles is not activity: only holders' burns are kept. An event without its amount is reported, not guessed."""
    blobs = [t for e in raw for t in e["topic"]] + [e["value"] for e in raw]
    vals = decode(blobs)
    nt = sum(len(e["topic"]) for e in raw)
    out, i = [], 0
    for k, e in enumerate(raw):
        topics = vals[i:i + len(e["topic"])]
        i += len(e["topic"])
        kind = topics[0].get("symbol") if topics else None
        if kind not in KINDS:
            continue
        v = vals[nt + k]
        who = next((x["address"] for x in topics[1:] if "address" in x), None) or field(v, "controller")
        if kind == "burn" and who == vault:
            continue
        ev = {"kind": kind, "who": who, "tx": e["txHash"], "t": e["ledgerClosedAt"]}
        amounts = {name: field(v, name) for name in KINDS[kind]}
        if None in amounts.values():
            log("WARN", f"activity: {kind} event without {', '.join(k for k, x in amounts.items() if x is None)}: skipped")
            continue
        for name, x in amounts.items():
            ev["usdc" if name == "assets" else "agusd"] = int(x) / ONE
        out.append(ev)
    return out


def short(addr):
    return f"{addr[:4]}…{addr[-4:]}" if addr and len(addr) > 10 else str(addr)


def usd(x):
    return f"{alert.fnum(x)} USDC"


def value(ev, price):
    """An event's size in USDC (agUSD valued at the vault's share price when known)."""
    if "usdc" in ev:
        return ev["usdc"]
    return ev.get("agusd", 0) * (price or 1)


def big_message(ev, price, net, prefix):
    link = EXPLORER.format(net=net, tx=ev["tx"])
    if ev["kind"] == "deposit_requested":
        return f"💰 Demande de dépôt · {prefix}\n{usd(ev['usdc'])} par {short(ev['who'])}\n{DEPOSIT_NEXT}\n{link}"
    return (f"📤 Demande de rachat · {prefix}\n{alert.fnum(ev['agusd'])} agUSD (≈ {usd(value(ev, price))}) "
            f"par {short(ev['who'])}\n{REDEEM_NEXT}\n{link}")


DEPOSIT_NEXT = "Les agUSD seront remis au prochain règlement (testnet : environ 1 h ; mainnet : à la prochaine NAV du fonds, une fois par semaine)."
REDEEM_NEXT = ("Payée aux prochains règlements, les plus anciennes d'abord, avec les USDC disponibles ; le reste au retour "
               "des USDC du fonds.")


LABEL = {"deposit_requested": "Demandes de dépôt", "deposit_cancelled": "Dépôts annulés",
         "deposits_settled": "Dépôts réglés", "redeem_requested": "Demandes de rachat",
         "redeem_cancelled": "Rachats annulés", "redeems_settled": "Rachats réglés", "burn": "agUSD brûlés"}
TOP = ("deposit_requested", "redeem_requested", "burn")  # listed by address; the others by their total


def waiting(status):
    if not status.get("queue_shares") and not status.get("pending_deposits"):
        return []
    return [f"En attente de règlement : {usd(status.get('pending_deposits') or 0)} de dépôts, "
            f"{alert.fnum(status.get('queue_shares') or 0)} agUSD de rachats"]


def digest(events, since, now, price, status, prefix):
    lines = [f"📊 Activité · {prefix}", f"Période : {alert.duration(now - since)}", ""]
    for kind in KINDS:
        evs = [e for e in events if e["kind"] == kind]
        if not evs:
            continue
        in_usdc = "usdc" in evs[0]
        total = usd(sum(e["usdc"] for e in evs)) if in_usdc else f"{alert.fnum(sum(e['agusd'] for e in evs))} agUSD"
        lines.append(f"{LABEL[kind]} : {len(evs)}, total {total}")
        if kind not in TOP:
            continue
        top = sorted(evs, key=lambda e: -value(e, price))
        for e in top[:5]:
            lines.append(f"  • {short(e['who'])} : " + (usd(e["usdc"]) if in_usdc else f"{alert.fnum(e['agusd'])} agUSD"))
        if len(top) > 5:
            lines.append(f"  • … et {len(top) - 5} autres")
    dep = sum(e["usdc"] for e in events if e["kind"] == "deposit_requested")
    out = sum(value(e, price) for e in events if e["kind"] == "redeem_requested")
    lines += ["", f"Demandes d'entrée {usd(dep)}, de sortie ≈ {usd(out)}"]
    if status.get("total") is not None:
        lines.append(f"Valeur du vault maintenant : {usd(status['total'])}")
    return "\n".join(lines + waiting(status))


def new_day(now, status):
    price = status["total"] / status["supply"] if status.get("supply") else None
    return {"since": now, "dep": 0.0, "dep_n": 0, "who": [], "req": 0.0, "req_n": 0, "paid": 0.0, "paid_n": 0,
            "start_total": status.get("total"), "start_price": price}


def add_day(day, events, price):
    """Money counts when it is settled: only then does it enter or leave the vault's value."""
    for e in events:
        if e["kind"] == "deposits_settled":
            day["dep"] += e["usdc"]
        elif e["kind"] == "deposit_requested":
            day["dep_n"] += 1
            if e["who"] not in day["who"]:
                day["who"].append(e["who"])
        elif e["kind"] == "redeem_requested":
            day["req"] += value(e, price)
            day["req_n"] += 1
        elif e["kind"] == "redeems_settled":
            day["paid"] += e["usdc"]
            day["paid_n"] += 1


def signed(x):
    return ("+" if x >= 0 else "−") + usd(abs(x))


def daily(day, now, status, prefix):
    """The day's money in and out, and how the vault's value moved (flows vs performance)."""
    net = day["dep"] - day["paid"]
    lines = [f"🗓️ Récap {alert.duration(now - day['since'])} · {prefix}", "",
             f"Entré : {usd(day['dep'])} ({day['dep_n']} demande{'s' if day['dep_n'] > 1 else ''}, "
             f"{len(day['who'])} déposant{'s' if len(day['who']) > 1 else ''})",
             f"Sorti : {usd(day['paid'])} ({day['paid_n']} règlement{'s' if day['paid_n'] > 1 else ''})",
             f"Solde net : {signed(net)}",
             f"Demandes de rachat : {day['req_n']}, ≈ {usd(day['req'])}"]
    lines += waiting(status)
    end = status.get("total")
    if end is not None and day.get("start_total") is not None:
        change = end - day["start_total"]
        lines += ["", f"Valeur du vault : {usd(day['start_total'])} → {usd(end)} ({signed(change)})",
                  f"  dont flux {signed(net)}, rendement {signed(change - net)}"]
    elif end is not None:
        lines += ["", f"Valeur du vault : {usd(end)}"]
    price = end / status["supply"] if end is not None and status.get("supply") else None
    if price and day.get("start_price"):
        bps = (price / day["start_price"] - 1) * 10_000
        lines.append(f"Prix de l'agUSD : {day['start_price']:.6f} → {price:.6f} ({bps:+.1f} bp)")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--state", required=True)
    ap.add_argument("--status", help="the keeper's status file (vault value, share price)")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    net, vault = d["network"], d["contracts"]["vault"]
    url = os.environ.get("ACTIVITY_RPC") or RPC[net]
    big = float(os.environ.get("ACTIVITY_BIG_USDC", "1000"))
    day_secs = int(os.environ.get("ACTIVITY_DAY_SECS", "86400"))
    every = int(os.environ.get("ACTIVITY_DIGEST_SECS", "3600"))
    prefix = f"Agama {net}"
    try:
        st = json.load(open(a.state))
    except (OSError, ValueError):
        st = {}
    st["events"] = [e for e in st.get("events", []) if e["kind"] in KINDS]  # kinds of an earlier version
    if st.get("vault") != vault:  # first run, or a redeployed vault: start from now
        st = {"vault": vault, "cursor": None, "events": [], "since": time.time()}
    try:
        status = json.load(open(a.status)) if a.status else {}
    except (OSError, ValueError):
        status = {}
    price = status["total"] / status["supply"] if status.get("supply") else None

    try:
        raw, cursor, start = fetch(url, vault, st["cursor"])
    except Exception as e:
        if st["cursor"] is not None and "startLedger" not in str(e) and "cursor" not in str(e).lower():
            raise
        # the cursor fell out of the RPC's retention (machine stopped for days): restart from now
        log("WARN", f"activity: events lost past the RPC's retention ({str(e)[:120]}); restarting from now")
        raw, cursor, start = fetch(url, vault, None)
    st["cursor"] = start if start is not None else cursor
    new = simplify(raw, vault)
    st["events"] += new
    if "day" not in st:
        st["day"] = new_day(time.time(), status)
    add_day(st["day"], new, price)
    log("INFO", f"activity: {len(new)} new vault events, {len(st['events'])} waiting for the summary")

    for ev in new:
        if ev["kind"] in ("deposit_requested", "redeem_requested") and value(ev, price) >= big:
            alert.post(big_message(ev, price, net, prefix))
            log("INFO", f"activity: large {ev['kind']} {value(ev, price):,.2f} USDC by {ev['who']} sent")

    now = time.time()
    if now - st["since"] >= every:
        if st["events"]:
            if alert.post(digest(st["events"], st["since"], now, price, status, prefix), silent=True):
                st["events"], st["since"] = [], now
        else:
            st["since"] = now
    if now - st["day"]["since"] >= day_secs:
        if alert.post(daily(st["day"], now, status, prefix), silent=True):
            st["day"] = new_day(now, status)
    tmp = a.state + ".tmp"
    with open(tmp, "w") as f:
        json.dump(st, f)
    os.replace(tmp, a.state)
    return 0


if __name__ == "__main__":
    sys.exit(main())
