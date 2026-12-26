#!/usr/bin/env python3
"""The first allocation through an adapter: a small part of the team's own deposit into CETES (docs/MAINNET.md).

    python3 scripts/first_allocation.py --deployment /tmp/launch-testnet.json --prefix agr          # rehearsal
    python3 scripts/first_allocation.py --deployment deployments/mainnet.json --prefix agm --i-mean-mainnet

The owner multisig opens the bond's price and sets three limits (the adapter's cap, what the operator may hold, the
week's loss budget). Then the curator allocates, the operator buys on the Stellar exchange and delivers the bonds to the
adapter, sells a part back, and the curator returns that USDC to the vault. Every fill is checked by the adapter against
the oracle. Each step reads the chain first, so a run that stopped is run again as is.
"""
import argparse
import json
import os
import re
import subprocess
import time

import bond_price
import stellar_ms

ONE = 10_000_000
os.environ.setdefault("STELLAR_INCLUSION_FEE", "1000000")  # a maximum, 0.1 XLM
ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--deployment", required=True)
ap.add_argument("--prefix", required=True)
ap.add_argument("--amount", type=float, default=20, help="USDC to invest")
ap.add_argument("--sell", type=float, default=0.25, help="part of the bonds sold back")
ap.add_argument("--cap-bps", type=int, default=1500)
ap.add_argument("--transit", type=float, default=25, help="most the operator may hold, USDC")
ap.add_argument("--loss-bps", type=int, default=50, help="loss budget over 7 days, of the adapter's value")
ap.add_argument("--slippage-bps", type=int, default=30, help="worst price accepted on the exchange, against the oracle")
ap.add_argument("--i-mean-mainnet", action="store_true")
A = ap.parse_args()
D = json.load(open(A.deployment))
NET, MAIN = D["network"], D["network"] == "mainnet"
if MAIN and not A.i_mean_mainnet:
    raise SystemExit("mainnet: add --i-mean-mainnet")
C = D["contracts"]
V, ENGINE, ORACLE, BONDS = C["vault"], C["allocationEngine"], C["oracle"], C["etherfuseAdapter"]
FEED = json.dumps({"Stellar": D["bond"]})
AMOUNT = round(A.amount * ONE)


def key(role):
    return f"{A.prefix}-{role}"


def sh(args):
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:10]))}: {(r.stderr.strip() or r.stdout.strip())[-900:]}")
    return r.stdout.strip(), r.stderr


def log(what, tx=""):
    line = f"{time.strftime('%F %T')} {what}{' ' + tx if tx else ''}"
    print(line, flush=True)
    with open(A.deployment + ".allocation.log", "a") as f:
        f.write(line + "\n")


def land(err=""):
    """Public RPCs can answer from the ledger before the transaction: wait, so the next step reads what this one did."""
    time.sleep(12 if MAIN else 6)
    tx = re.findall(r"\b[0-9a-f]{64}\b", err)
    return tx[-1] if tx else ""


def view(cid, fn, *args):
    for n in range(4):  # a read: safe to ask again
        try:
            out, _ = sh(["stellar", "contract", "invoke", "--quiet", "--network", NET, "--source", key("deployer"),
                         "--send", "no", "--id", cid, "--", fn, *args])
            return json.loads(out) if out else None
        except RuntimeError:
            if n == 3:
                raise
            time.sleep(4 * (n + 1))


def invoke(who, cid, fn, *args):
    _, err = sh(["stellar", "contract", "invoke", "--network", NET, "--source", key(who), "--send", "yes",
                 "--id", cid, "--", fn, *args])
    log(f"{fn} ({who})", land(err))


def by_owner(cid, *call):
    log(f"{call[0]} (owner, 2 of 3)", stellar_ms.invoke(key("owner"), [key("ms1"), key("ms2")], cid, list(call), NET))
    land()


def classic(who, what, *args):
    _, err = sh(["stellar", "tx", "new", *args, "--network", NET, "--source", key(who)])
    log(f"{what} ({who})", land(err))


def held(token):
    return int(view(token, "balance", "--id", OPERATOR))


def price():
    p = view(ORACLE, "lastprice", "--asset", FEED)
    return (int(p["price"]), int(p["timestamp"])) if p else (0, 0)


def swap(sell, buy, amount, least):
    """On the exchange, the operator to itself, refused under `least`."""
    classic("operator", f"exchange {amount / ONE:,.7f} {sell[0]} for {buy[0]}", "path-payment-strict-send",
            "--send-asset", ":".join(sell), "--send-amount", amount, "--destination", OPERATOR,
            "--dest-asset", ":".join(buy), "--dest-min", least)


OPERATOR = stellar_ms.addr(key("operator"))
assert OPERATOR == D["bondOperator"], "the operator's key is not the adapter's operator"
USDC = ("USDC", D["usdcIssuer"])
BOND = tuple(view(D["bond"], "name").split(":"))
progress = D.get("firstAllocation", {})


def save(**kw):
    progress.update(kw)
    D["firstAllocation"] = progress
    with open(A.deployment + ".tmp", "w") as f:
        json.dump(D, f, indent=2)
        f.write("\n")
    os.replace(A.deployment + ".tmp", A.deployment)


# ---------------------------------------------------------------- 1. the operator's account
acc = stellar_ms.account(OPERATOR, NET)
lines = {(b.get("asset_code"), b.get("asset_issuer")) for b in acc["balances"]}
if not progress.get("funded"):
    for role, xlm in (("operator", 4), ("reporter", 12)):
        classic("deployer", f"{xlm} XLM to the {role}", "payment", "--destination", stellar_ms.addr(key(role)),
                "--amount", xlm * ONE)
    save(funded=True)
for asset in (USDC, BOND):
    if asset not in lines:
        classic("operator", f"{asset[0]} trustline", "change-trust", "--line", ":".join(asset))

# ---------------------------------------------------------------- 2. the owner: price and limits
now_price, now_ts = bond_price.quote(D.get("bondSymbol", "CETES"))
if not price()[0]:
    by_owner(ORACLE, "force_price", "--asset", FEED, "--price", now_price, "--timestamp", now_ts)
if int(view(BONDS, "loss_budget_bps")) != A.loss_bps:
    by_owner(BONDS, "set_loss_budget", "--loss_budget_bps", A.loss_bps)
if int(view(BONDS, "max_transit")) != round(A.transit * ONE):
    by_owner(BONDS, "set_max_transit", "--max_transit", round(A.transit * ONE))
if int(view(ENGINE, "adapter_info", "--adapter", BONDS)["cap_bps"]) != A.cap_bps:
    by_owner(ENGINE, "set_adapter_cap", "--adapter", BONDS, "--cap_bps", A.cap_bps)
if not price()[0]:
    raise SystemExit("the bond has no price")


def fresh():
    """Pushes the price again if it moved or aged, then returns it."""
    bond_price.relay(D, key("reporter"), refresh=1800, move_bps=2)
    land()
    return price()[0]


# ---------------------------------------------------------------- 3. buy
if not progress.get("bought"):
    p = fresh()
    if not (int(view(BONDS, "total_value")) or int(view(BONDS, "usdc_in_transit"))):
        invoke("curator", ENGINE, "allocate", "--adapter", BONDS, "--amount", AMOUNT)
    if not int(view(BONDS, "usdc_in_transit")) and not int(view(BONDS, "bonds")):
        invoke("operator", BONDS, "dispatch", "--usdc", AMOUNT)
    if int(view(BONDS, "usdc_in_transit")):
        if held(D["usdc"]) >= AMOUNT and not held(D["bond"]):
            swap(USDC, BOND, AMOUNT, AMOUNT * ONE * 10_000 // (p * (10_000 + A.slippage_bps)))
        invoke("operator", BONDS, "confirm_purchase", "--usdc", AMOUNT, "--bonds", held(D["bond"]))
    n = int(view(BONDS, "bonds"))
    save(bought=n, usdc=AMOUNT)
    log(f"bought {n / ONE:,.7f} {BOND[0]} for {AMOUNT / ONE:,.2f} USDC: {AMOUNT / n:.7f} each, oracle {p / ONE:.7f}")

# ---------------------------------------------------------------- 4. sell a part, and back to the vault
if not progress.get("sold"):
    p = fresh()
    part = round(progress["bought"] * A.sell)
    if not int(view(BONDS, "bonds_in_transit")) and int(view(BONDS, "bonds")) == progress["bought"]:
        invoke("operator", BONDS, "dispatch_bonds", "--bonds", part)
    if int(view(BONDS, "bonds_in_transit")):
        if held(D["bond"]) >= part:
            swap(BOND, USDC, part, part * p * (10_000 - A.slippage_bps) // (10_000 * ONE))
        got = held(D["usdc"])
        invoke("operator", BONDS, "settle_sale", "--bonds", part, "--usdc", got)
        log(f"sold {part / ONE:,.7f} {BOND[0]} for {got / ONE:,.7f} USDC: {got / part:.7f} each, oracle {p / ONE:.7f}")
    save(sold=part)
idle = int(view(BONDS, "available"))
if idle:
    invoke("curator", ENGINE, "deallocate", "--adapter", BONDS, "--amount", idle)

# ---------------------------------------------------------------- 5. what the chain says
for what, cid, fn in (("adapter value", BONDS, "total_value"), ("bonds", BONDS, "bonds"), ("free in the vault", V, "liquid_assets"),
                      ("vault value", V, "live_valuation"), ("agUSD", V, "total_supply")):
    log(f"{what} {int(view(cid, fn)) / ONE:,.7f}")
assert not held(D["usdc"]) and not held(D["bond"]), "the operator still holds something"
assert not int(view(BONDS, "usdc_in_transit")) and not int(view(BONDS, "bonds_in_transit"))
save(done=int(time.time()))
log("done")
