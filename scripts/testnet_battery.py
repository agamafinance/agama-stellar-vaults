#!/usr/bin/env python3
"""End-to-end battery against the contracts deployed on Stellar testnet.

    python3 scripts/testnet_battery.py [--users 12]

Reads deployments/testnet.json: vault, allocation engine, oracle (FSHARE feed)
and the partner private-credit adapter, deployed by scripts/deploy-testnet.sh
without a CCTP bridge (dispatch hands USDC to the operator) and with
RESERVE_BPS=1000. Needs the stellar-cli keys used there: `agama` (owner),
`agv-curator`, `agv-operator`, `agv-reporter`, `agv-keeper` (the vault's valuation
manager), `agv-settler` (its settler) and `agv-issuer` (issuer of the test USDC,
admin of its SAC). No keeper or watchdog may run against this deployment meanwhile. Test users are generated and funded with
friendbot.

The fund share price pushed to the oracle is read live from the partner's Sepolia
staging Master Vault (`convertToAssets(1e6)`), the value the production
reporter will relay. The operator's side of the partner cycle (bridging,
subscribing, redeeming on Ethereum) is stood in by test USDC.

Deposits and exits are requests served at settlements (docs/ASYNC_VAULT.md), which
the battery proposes and settles itself. Settlements here are minutes apart, and the
guardrails are annual rates: past the first one the owner proposes
(`owner_propose_valuation`), which skips them and not the cross-check.

The FSHARE feed releases price rises over `unlock_secs` (deploy default 7
days, env FSHARE_UNLOCK_SECS to check another value): the yield phase checks
the rise is not in the share price at once, then the owner sets the unlock to
0 so the rest of the battery reads settled prices, and restores it at the end.

Every phase ends with the protocol invariants (docs/SECURITY.md). Expected
failures (access control, caps, floor, deviation, staleness, pause,
write-offs while unpaused) are asserted to fail, with the contract error
code where one applies. Exit code 0 means every check passed.
"""

import argparse
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

import epochs

NET = "testnet"
USDC = 10_000_000  # 7 dp
ONE = 10_000_000  # oracle 7 dp
D = json.load(open("deployments/testnet.json"))
SEPOLIA_RPCS = D["partner"]["rpcs"]
PARTNER_MASTER_VAULT = D["partner"]["masterVault"]
C = D["contracts"]
VAULT, ENGINE, ORACLE = C["vault"], C["allocationEngine"], C["oracle"]
PARTNER = C["privateCreditAdapter"]
FSHARE = json.dumps({"Other": D.get("partner", {}).get("feedSymbol", "FSHARE")}, separators=(",", ":"))
UNLOCK_SECS = int(os.environ.get("FSHARE_UNLOCK_SECS", 7 * 86400))

ALONE = tempfile.mkdtemp(prefix="battery-")  # one keystore per caller of a refused call
checks = {"pass": 0, "fail": 0}
log_lines = []


def log(msg):
    line = time.strftime("%H:%M:%S ") + msg
    print(line, flush=True)
    log_lines.append(line)


def check(cond, what):
    if cond:
        checks["pass"] += 1
        log(f"  ok   {what}")
    else:
        checks["fail"] += 1
        log(f"  FAIL {what}")


def sh(args, retries=4):
    last = None
    for attempt in range(retries):
        p = subprocess.run(args, capture_output=True, text=True)
        if p.returncode == 0:
            return p.stdout.strip()
        last = p.stderr.strip()
        # only network flakiness is retried
        if not any(s in last for s in ("timeout", "Timeout", "502", "503", "connection", "TRY_AGAIN")):
            break
        time.sleep(4 * (attempt + 1))
    raise RuntimeError(last)


def addr(key):
    return sh(["stellar", "keys", "address", key])


def alone(key):
    """A stellar-cli configuration with this one key. The CLI signs for any address whose key it finds, so a refusal
    tried from the shared keystore would be signed by the very user it is tried against."""
    home = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    d = os.path.join(ALONE, key)
    if not os.path.isdir(d):
        os.makedirs(os.path.join(d, "identity"), mode=0o700)
        shutil.copy(os.path.join(home, "stellar", "identity", f"{key}.toml"), os.path.join(d, "identity"))
    return d


def invoke(source, contract, fn, *args, send=True, config=None):
    # not --quiet: it hides the error, which the retry filter and `fails` read
    cmd = ["stellar", "contract", "invoke", "--network", NET, "--source", source, "--id", contract]
    if config:
        cmd += ["--config-dir", config]
    if not send:
        cmd += ["--send", "no"]
    cmd += ["--", fn, *[str(a) for a in args]]
    out = sh(cmd)
    if out == "":
        return None
    try:
        return json.loads(out)
    except json.JSONDecodeError:
        return out


def view(contract, fn, *args):
    v = invoke("agama", contract, fn, *args, send=False)
    if isinstance(v, str) and v.lstrip("-").isdigit():
        return int(v)
    return v


CLI_MISUSE = ("unexpected argument", "Usage:", "required arguments were not provided",
              "invalid value", "not found in contract spec")


def fails(source, contract, fn, *args, code=None):
    """True if the call is refused on-chain (and with contract error `code`, if
    given). A malformed CLI call raises instead of counting as a refusal."""
    try:
        invoke(source, contract, fn, *args, config=alone(source))
        return False
    except RuntimeError as e:
        err = str(e)
        if any(s in err for s in CLI_MISUSE):
            raise RuntimeError(f"CLI misuse, not a contract refusal: {fn}: {err[-400:]}")
        if code is not None and f"#{code})" not in err:
            log(f"   (refused with another error than #{code}: {err.splitlines()[-1][:160] if err else ''})")
            return False
        return True


def num(v):
    return int(v) if v is not None else 0


# ---------------------------------------------------------------- the partner

def partner_share_price():
    """fund share price in USD with 7 dp: convertToAssets(1e6) (AUSD 6 dp) * 10."""
    data = "0x07a2d13a" + (1_000_000).to_bytes(32, "big").hex()
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_call",
                       "params": [{"to": PARTNER_MASTER_VAULT, "data": data}, "latest"]}).encode()
    got = set()
    for rpc in SEPOLIA_RPCS:
        try:
            req = urllib.request.Request(rpc, body, {"Content-Type": "application/json",
                                                     "User-Agent": "agama-battery"})
            got.add(json.load(urllib.request.urlopen(req, timeout=20))["result"])
        except Exception:
            continue
    if len(got) != 1:
        raise RuntimeError(f"The partner RPCs disagree or none answered: {sorted(got)}")
    return int(got.pop(), 16) * 10


def tk_price_now():
    """Raw last price: what fills are checked against."""
    return int(view(ORACLE, "lastprice", "--asset", FSHARE)["price"])


def tk_unlocked_now():
    """Unlocked price: what the adapter values its units at."""
    return int(view(ORACLE, "unlocked_price", "--asset", FSHARE)["price"])


def units_value(units, price):
    """value_of(units 6 dp, price 7 dp) in USDC 7 dp, floored like the adapter."""
    return units * price // 10**6


# ---------------------------------------------------------------- setup

def new_user(i):
    name = f"agv-user-{i}"
    p = subprocess.run(["stellar", "keys", "address", name], capture_output=True, text=True)
    if p.returncode != 0:
        sh(["stellar", "keys", "generate", name, "--network", NET, "--fund"])
    return name


def trust(key, issuer, code="USDC"):
    try:
        sh(["stellar", "tx", "new", "change-trust", "--quiet", "--network", NET, "--source", key,
            "--line", f"{code}:{issuer}"])
    except RuntimeError as e:
        if "already" not in str(e).lower():
            raise


def mint(to, amount):
    invoke("agv-issuer", D["usdc"], "mint", "--to", to, "--amount", amount)


def usdc_balance(a):
    return num(view(D["usdc"], "balance", "--id", a))


def as_user(fn, u, *args):
    """`fn` on the vault for `u`'s own request: controller and owner are the user."""
    who = addr(u)
    return invoke(u, VAULT, fn, *args, "--controller", who, "--owner", who)


def claim(u, side, by=None, to=None):
    """Claims all `u` can, `by` another account when given, paid `to` the controller unless told otherwise."""
    who = addr(u)
    n = num(view(VAULT, f"claimable_{side}_request", "--controller", who))
    fn, amount, holder = ("deposit", "--assets", "--from") if side == "deposit" else ("redeem", "--shares", "--owner")
    return invoke(by or u, VAULT, fn, amount, n, "--receiver", to or who, holder, who, "--operator", addr(by or u))


def live():
    return num(view(VAULT, "live_valuation"))


def propose(source="agama", fn="owner_propose_valuation"):
    """Proposes the live valuation; returns it."""
    total = live()
    invoke(source, VAULT, fn, "--total_assets", total)
    check(num(view(VAULT, "proposed_valuation")) == total, f"valuation proposed: {total / USDC:,.4f} USDC")
    return total


def settle_args(total, mode, picks=()):
    return ("--total_assets", total, "--mode", json.dumps(mode),
            "--redeem_picks", json.dumps([[who, str(n)] for who, n in picks]))


def settle(total, mode, picks=()):
    invoke("agv-settler", VAULT, "settle", *settle_args(total, mode, picks))
    check(view(VAULT, "proposed_valuation") is None, f"settled ({mode}, {len(picks)} redemptions)")


def invariants(users, tag):
    everyone = [addr(u) for u in [*users, "agama"]]
    liquid = num(view(VAULT, "liquid_assets"))
    deployed = num(view(ENGINE, "total_value"))
    total = live()
    check(total == liquid + deployed, f"[{tag}] live valuation {total} = liquid {liquid} + deployed {deployed}")
    # one adapter: the engine's value is the partner's, and the partner's is its three buckets
    tv = num(view(PARTNER, "total_value"))
    check(deployed == tv, f"[{tag}] engine value {deployed} = private-credit adapter value {tv}")
    idle = usdc_balance(PARTNER)
    transit = num(view(PARTNER, "in_transit"))
    units = num(view(PARTNER, "units"))
    uv = units_value(units, tk_unlocked_now()) if units else 0
    check(tv == idle + transit + uv,
          f"[{tag}] the partner value = idle {idle} + in transit {transit} + {units} units x unlocked price ({uv})")

    def total_of(fn, arg):
        with ThreadPoolExecutor(6) as ex:
            return sum(ex.map(lambda a: num(view(VAULT, fn, arg, a)), everyone))
    # USDC: free, pending deposits, and what settled redemptions can still withdraw (rounded down per holder)
    pending, owed = total_of("pending_deposit_request", "--controller"), total_of("max_withdraw", "--owner")
    vault_usdc = usdc_balance(VAULT)
    check(0 <= vault_usdc - liquid - pending - owed <= len(everyone) * 100,
          f"[{tag}] vault USDC {vault_usdc} = liquid + pending deposits {pending} + settled redemptions {owed}")
    # shares: pending redemptions and unclaimed deposits are in the vault's custody
    custody = num(view(VAULT, "balance", "--account", VAULT))
    waiting, minted = total_of("pending_redeem_request", "--controller"), total_of("max_mint", "--receiver")
    check(0 <= custody - waiting - minted <= len(everyone) * 100,
          f"[{tag}] vault custody {custody} = pending redemptions {waiting} + unclaimed shares {minted}")
    supply = num(view(VAULT, "total_supply"))
    holders = total_of("balance", "--account") + custody
    check(supply == holders, f"[{tag}] supply {supply} = sum of balances {holders}")


# ---------------------------------------------------------------- battery

def snapshot():
    """Settings the battery changes, read before it starts."""
    return {"max_age": int(view(PARTNER, "config")["max_age"]),
            "max_slippage_bps": int(view(PARTNER, "config")["max_slippage_bps"]),
            "unlock_secs": int(view(ORACLE, "feed_config", "--asset", FSHARE).get("unlock_secs", 0)),
            "cap_bps": int(view(ENGINE, "adapter_info", "--adapter", PARTNER)["cap_bps"]),
            "guard": view(ORACLE, "guard", "--asset", FSHARE),
            "paused": view(VAULT, "paused") is True}


def set_guard(**over):
    g = {**{k: int(v) if not isinstance(v, bool) else v for k, v in view(ORACLE, "guard", "--asset", FSHARE).items()}, **over}
    invoke("agama", ORACLE, "set_guard", "--asset", FSHARE, "--guard", json.dumps(g))


def restore(orig):
    """Puts back every setting a phase changes, whatever stopped the battery:
    unpause, adapter max_age, feed unlock_secs, adapter cap. Each is checked
    first and restored on its own, so one failure does not skip the rest."""
    owner = addr("agama")
    steps = [
        ("unpause", lambda: view(VAULT, "paused") is True and not orig["paused"],
         lambda: invoke("agama", VAULT, "unpause", "--caller", owner)),
        ("max_age", lambda: int(view(PARTNER, "config")["max_age"]) != orig["max_age"],
         lambda: invoke("agama", PARTNER, "set_limits", "--max_age", orig["max_age"],
                        "--max_slippage_bps", orig["max_slippage_bps"])),
        ("unlock_secs", lambda: int(view(ORACLE, "feed_config", "--asset", FSHARE).get("unlock_secs", 0))
         != orig["unlock_secs"],
         lambda: invoke("agama", ORACLE, "set_unlock_secs", "--asset", FSHARE, "--unlock_secs", orig["unlock_secs"])),
        ("feed guard", lambda: view(ORACLE, "guard", "--asset", FSHARE) != orig["guard"],
         lambda: set_guard(min_interval=int(orig["guard"]["min_interval"]), confirm=orig["guard"]["confirm"])),
        ("adapter cap", lambda: int(view(ENGINE, "adapter_info", "--adapter", PARTNER)["cap_bps"]) != orig["cap_bps"],
         lambda: invoke("agama", ENGINE, "set_adapter_cap", "--adapter", PARTNER, "--cap_bps", orig["cap_bps"])),
    ]
    for name, changed, put_back in steps:
        try:
            if changed():
                put_back()
                log(f"   restored {name}")
        except Exception as e:
            log(f"   COULD NOT RESTORE {name}: {str(e)[-200:]}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--users", type=int, default=12)
    ap.add_argument("--seed", type=int, default=7)
    a = ap.parse_args()
    orig = snapshot()
    try:
        return battery(a)
    finally:
        # An abort mid-phase must not leave the deployment paused, with a 1 s
        # max_age, a zero unlock or a lowered cap.
        restore(orig)
        shutil.rmtree(ALONE, ignore_errors=True)
        with open("deployments/testnet-battery.log", "w") as f:
            f.write("\n".join(log_lines) + "\n")


def battery(a):
    rng = random.Random(a.seed)

    issuer = addr("agv-issuer")
    owner, curator, operator, reporter = (addr(k) for k in
                                         ("agama", "agv-curator", "agv-operator", "agv-reporter"))

    log("== phase 0: accounts and deployment")
    check(view(PARTNER, "bridge") is None, "private-credit adapter has no bridge: dispatch pays the operator")
    floor_bps = num(view(ENGINE, "reserve_floor_bps"))
    check(floor_bps == 1000, f"reserve floor {floor_bps} bps (deployed with RESERVE_BPS=1000)")
    check(view(ENGINE, "adapters") == [PARTNER], "The partner is the only registered adapter")
    check(int(view(ENGINE, "adapter_info", "--adapter", PARTNER)["cap_bps"]) == 10_000, "The partner cap 100%")
    unlock = int(view(ORACLE, "feed_config", "--asset", FSHARE)["unlock_secs"])
    check(unlock == UNLOCK_SECS, f"fund share rises released over {unlock} s")
    check(num(view(PARTNER, "loss_budget_bps")) == 10, "The partner fill-loss budget 10 bps a week")
    with ThreadPoolExecutor(6) as ex:
        users = list(ex.map(new_user, range(a.users)))
    with ThreadPoolExecutor(6) as ex:
        list(ex.map(lambda k: trust(k, issuer), users + ["agama", "agv-operator"]))
    for u in users:
        mint(addr(u), rng.randint(50, 2_000) * USDC)
    mint(owner, USDC)
    mint(operator, 10_000 * USDC)  # stands in for USDC bridged back from Ethereum
    log(f"   {len(users)} users funded")

    log("== phase 1: oracle (fund share relayed from the partner Sepolia)")
    tk_price = partner_share_price()
    log(f"   the partner Sepolia convertToAssets(1e6) -> fund share price {tk_price / ONE:.7f}")
    check(tk_price > 0, "The partner Sepolia share price readable")
    now = int(time.time()) - 30
    check(fails("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
                "--price", tk_price, "--timestamp", now - 1), "a reporter cannot open a feed")
    check(fails("agv-curator", ORACLE, "force_price", "--asset", FSHARE, "--price", tk_price,
                "--timestamp", now - 1), "only the owner forces a price")
    # A feed's first price is the owner's; reporters follow within the bound.
    invoke("agama", ORACLE, "force_price", "--asset", FSHARE, "--price", tk_price, "--timestamp", now - 1)
    invoke("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
           "--price", tk_price, "--timestamp", now)
    check(fails("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
                "--price", tk_price, "--timestamp", now + 1, code=4016), "a push less than 5 minutes after the last one is refused")
    # The battery pushes seconds apart and has no confirmer (docs/NAV_PROTECTION.md; both are covered by the unit tests
    # and by the keeper and the watchdog on the app deployment): restored at the end.
    set_guard(min_interval=0, confirm=False)
    now += 1
    lp = view(ORACLE, "lastprice", "--asset", FSHARE)
    check(int(lp["price"]) == tk_price, "SEP-40 lastprice returns the relayed fund share price")
    bound = int(view(ORACLE, "feed_config", "--asset", FSHARE)["max_deviation_bps"])
    check(bound == 30, f"fund share feed bound {bound} bps per window")
    # A move past the bound halts the feed instead of being recorded.
    invoke("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
           "--price", tk_price * 101 // 100, "--timestamp", now + 1)
    check(view(ORACLE, "is_halted", "--asset", FSHARE) is True, "a +1% push (past 30 bps) halts the fund share feed")
    check(view(ORACLE, "lastprice", "--asset", FSHARE) is None, "a halted feed reads no price")
    check(fails("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
                "--price", tk_price, "--timestamp", now + 2), "a reporter cannot resume a halted feed")
    invoke("agama", ORACLE, "force_price", "--asset", FSHARE, "--price", tk_price, "--timestamp", now + 3)
    check(view(ORACLE, "is_halted", "--asset", FSHARE) is False, "the owner resumes it")
    check(tk_price_now() == tk_price, "resumed feed reads the owner's price")
    check(tk_unlocked_now() == tk_price, "a forced price is unlocked at once")
    check(fails("agv-curator", ORACLE, "set_price", "--reporter", curator, "--asset", FSHARE,
                "--price", tk_price, "--timestamp", now + 4), "non-reporter cannot push a price")

    log("== phase 2: deposit requests, first settlement")
    check(view(VAULT, "proposed_valuation") is None, "no valuation is proposed")
    check(view(VAULT, "is_sync_deposit_allowed") is False and view(VAULT, "is_sync_redeem_allowed") is False,
          "synchronous deposits and exits are closed at launch")
    check(fails(users[0], VAULT, "sync_deposit", "--assets", USDC, "--receiver", addr(users[0]),
                "--from", addr(users[0])), "sync_deposit refused")
    check(fails(users[0], VAULT, "preview_deposit", "--assets", USDC), "preview_deposit reverts: no price yet")
    as_user("request_deposit", "agama", "--assets", USDC)
    deposits = {}
    for u in users:
        deposits[u] = rng.randint(20, usdc_balance(addr(u)) // USDC) * USDC
        as_user("request_deposit", u, "--assets", deposits[u])
    first, last = (int(x) for x in view(VAULT, "deposit_request_bounds"))
    listed = [view(VAULT, "deposit_request_at", "--seq", i) for i in range(first, last)]
    check([e["controller"] for e in listed if e] == [owner, *(addr(u) for u in users)],
          f"the vault lists the {len(users) + 1} requests in order")
    check(fails(users[0], VAULT, "request_deposit", "--assets", 10**15, "--controller", addr(users[0]),
                "--owner", addr(users[0])), "request above the balance fails")
    u = users[0]
    check(fails("agv-curator", VAULT, "cancel_request_deposit", "--controller", addr(u)), "only its controller cancels")
    b0 = usdc_balance(addr(u))
    invoke(u, VAULT, "cancel_request_deposit", "--controller", addr(u))
    check(usdc_balance(addr(u)) == b0 + deposits[u], f"{u} cancelled and has the USDC back")
    as_user("request_deposit", u, "--assets", deposits[u])
    check(live() == 0, "pending deposits are not in the valuation")
    check(fails("agv-curator", VAULT, "propose_valuation", "--total_assets", 0), "only the valuation manager proposes")
    check(fails("agv-keeper", VAULT, "propose_valuation", "--total_assets", 1000 * USDC),
          "a valuation the vault does not see is refused")
    total = propose("agv-keeper", "propose_valuation")
    check(fails(u, VAULT, "cancel_request_deposit", "--controller", addr(u)), "a frozen deposit cannot be cancelled")
    check(fails("agv-keeper", VAULT, "settle", *settle_args(total, "Deposit")), "the valuation manager cannot settle")
    check(fails("agv-settler", VAULT, "settle", *settle_args(total + 1, "Deposit")), "another number is refused")
    settle(total, "Deposit")
    total0 = live()
    check(total0 == sum(deposits.values()) + USDC, "valuation = settled deposits + seed")
    check(fails("agv-curator", VAULT, "deposit", "--assets", deposits[u], "--receiver", curator, "--from", addr(u),
                "--operator", curator), "nobody else claims to another address")
    claim(u, "deposit", by="agv-curator")
    check(num(view(VAULT, "balance", "--account", addr(u))) > 0, f"anyone can claim for {u}, to {u}")
    for x in ["agama", *users[1:]]:
        claim(x, "deposit")
    check(all(num(view(VAULT, "claimable_deposit_request", "--controller", addr(x))) == 0 for x in users),
          "every deposit claimed")
    check(fails(u, VAULT, "deposit", "--assets", USDC, "--receiver", addr(u), "--from", addr(u), "--operator", addr(u)),
          "a second claim has nothing to pay")
    invariants(users, "deposits")

    log("== phase 3: allocation (cap, reserve floor)")
    first = total0 * 30 // 100
    second = total0 * 55 // 100
    partner_amt = first + second
    check(fails("agv-operator", ENGINE, "allocate", "--adapter", PARTNER, "--amount", USDC),
          "non-curator cannot allocate")
    check(fails("agv-curator", ENGINE, "set_adapter_cap", "--adapter", PARTNER, "--cap_bps", 5_000),
          "only the owner sets an adapter cap")
    invoke("agama", ENGINE, "set_adapter_cap", "--adapter", PARTNER, "--cap_bps", 5_000)
    check(int(view(ENGINE, "adapter_info", "--adapter", PARTNER)["cap_bps"]) == 5_000,
          "The partner cap lowered to 50%")
    check(fails("agv-curator", ENGINE, "allocate", "--adapter", PARTNER, "--amount", total0 * 51 // 100,
                code=5008), "The partner cap 50% enforced")
    invoke("agv-curator", ENGINE, "allocate", "--adapter", PARTNER, "--amount", first)
    check(fails("agv-curator", ENGINE, "allocate", "--adapter", PARTNER, "--amount", total0 * 21 // 100,
                code=5008), "cap counts what the partner already holds")
    invoke("agama", ENGINE, "set_adapter_cap", "--adapter", PARTNER, "--cap_bps", 10_000)
    check(int(view(ENGINE, "adapter_info", "--adapter", PARTNER)["cap_bps"]) == 10_000,
          "The partner cap restored to 100%")
    check(fails("agv-curator", ENGINE, "allocate", "--adapter", PARTNER,
                "--amount", total0 - first - total0 * 9 // 100, code=5007), "10% reserve floor enforced")
    invoke("agv-curator", ENGINE, "allocate", "--adapter", PARTNER, "--amount", second)
    check(num(view(PARTNER, "total_value")) == partner_amt, f"The partner holds {partner_amt / USDC:.2f} USDC idle")
    check(num(view(VAULT, "liquid_assets")) == total0 - partner_amt, "vault keeps the rest liquid")
    check(fails("agv-curator", VAULT, "release", "--amount", USDC, "--to", curator, "--deployed", 0),
          "vault.release refuses anyone but the engine")
    invariants(users, "allocated")

    log("== phase 4: the partner cycle through the operator")
    check(fails("agv-curator", PARTNER, "dispatch", "--amount", USDC), "non-operator cannot dispatch")
    op0 = usdc_balance(operator)
    invoke("agv-operator", PARTNER, "dispatch", "--amount", partner_amt)
    check(num(view(PARTNER, "in_transit")) == partner_amt, "dispatched USDC is in transit")
    check(usdc_balance(operator) == op0 + partner_amt, "no bridge: the operator received the USDC")
    check(usdc_balance(PARTNER) == 0, "adapter idle is empty")
    check(fails("agv-operator", PARTNER, "dispatch", "--amount", USDC, code=6001),
          "dispatch above idle USDC refused")
    # part of the order cannot be placed: the operator sends it back
    back = total0 * 5 // 100
    check(fails("agv-curator", PARTNER, "cancel_transit", "--amount", back), "non-operator cannot cancel transit")
    check(fails("agv-operator", PARTNER, "cancel_transit", "--amount", partner_amt + 1, code=6002),
          "cancel above in-transit refused")
    invoke("agv-operator", PARTNER, "cancel_transit", "--amount", back)
    check(num(view(PARTNER, "in_transit")) == partner_amt - back, "cancel_transit lowers in-transit")
    check(usdc_balance(PARTNER) == back, "cancelled USDC is idle on the adapter again")
    check(num(view(PARTNER, "total_value")) == partner_amt, "cancel_transit leaves the position value unchanged")
    invoke("agv-operator", PARTNER, "dispatch", "--amount", back)
    # the operator subscribes all but `lost`, which a failed order loses
    lost = 2 * USDC
    sub = partner_amt - lost
    units = sub * ONE // tk_price // 10  # 7dp USDC -> 6dp fund share at price
    check(fails("agv-operator", PARTNER, "confirm_subscription", "--order", os.urandom(32).hex(), "--usdc", sub,
                "--units", units * 90 // 100, code=6006), "fill 10% off the oracle price refused")
    check(fails("agv-curator", PARTNER, "confirm_subscription", "--order", os.urandom(32).hex(), "--usdc", sub, "--units", units),
          "non-operator cannot confirm a subscription")
    check(fails("agv-operator", PARTNER, "confirm_subscription", "--order", os.urandom(32).hex(), "--usdc", partner_amt + USDC,
                "--units", (partner_amt + USDC) * ONE // tk_price // 10, code=6002),
          "subscription above in-transit refused")
    invoke("agv-operator", PARTNER, "confirm_subscription", "--order", os.urandom(32).hex(), "--usdc", sub, "--units", units)
    check(num(view(PARTNER, "units")) == units, f"adapter books {units / 1e6:.2f} fund share")
    check(num(view(PARTNER, "in_transit")) == lost, f"{lost / USDC:.0f} USDC still in transit")
    tv = num(view(PARTNER, "total_value"))
    check(abs(tv - partner_amt) <= partner_amt // 1_000_000 + 10, f"The partner position value {tv} ~ {partner_amt}")
    invariants(users, "partner subscribed")

    log("== phase 5: write-off and engine rewiring (vault paused)")
    check(fails("agama", PARTNER, "write_off_transit", "--amount", lost, code=6012),
          "write-off refused while the vault is not paused")
    check(fails("agama", VAULT, "set_engine", "--engine", ENGINE, code=3009),
          "replacing the engine refused while the vault is not paused")
    invoke("agama", VAULT, "pause", "--caller", owner)
    check(view(VAULT, "paused") is True, "vault paused")
    invoke("agama", VAULT, "set_engine", "--engine", ENGINE)
    check(view(VAULT, "engine") == ENGINE, "paused: the owner can rewire the engine")
    check(fails("agv-operator", PARTNER, "write_off_transit", "--amount", lost), "only the owner writes off")
    check(fails("agama", PARTNER, "write_off_transit", "--amount", lost + 1, code=6002),
          "write-off above in-transit refused")
    ta0 = live()
    invoke("agama", PARTNER, "write_off_transit", "--amount", lost)
    check(num(view(PARTNER, "in_transit")) == 0, "written-off USDC leaves in-transit")
    check(live() == ta0 - lost, f"live valuation down exactly {lost / USDC:.0f} USDC")
    invoke("agama", VAULT, "unpause", "--caller", owner)
    check(view(VAULT, "paused") is False, "vault unpaused")
    invariants(users, "written off")

    log("== phase 6: yield")
    settle(propose(), "None")  # the write-off reaches the settled price
    before = num(view(VAULT, "convert_to_assets", "--shares", USDC))
    ta_before = live()
    units_held = num(view(PARTNER, "units"))
    now = int(time.time()) - 5
    stepped = tk_price * 1002 // 1000  # 20 bps: inside the bound
    invoke("agv-reporter", ORACLE, "set_price", "--reporter", reporter, "--asset", FSHARE,
           "--price", stepped, "--timestamp", now)
    check(tk_price_now() == stepped, "SEP-40 lastprice has the step at once")
    full_step = units_value(units_held, stepped) - units_value(units_held, tk_price)
    if UNLOCK_SECS > 0:
        unlocked = tk_unlocked_now()
        check(tk_price <= unlocked < stepped, f"unlocked price {unlocked} still between {tk_price} and {stepped}")
        ta = live()
        check(ta - ta_before < full_step // 10,
              f"the live valuation took {ta - ta_before} of the {full_step} step at once (< 10%)")
        check(fails("agv-curator", ORACLE, "set_unlock_secs", "--asset", FSHARE, "--unlock_secs", 0),
              "only the owner sets unlock_secs")
        # lowering the setting never speeds up a running release (fuzz F-A)
        u0 = tk_unlocked_now()
        invoke("agama", ORACLE, "set_unlock_secs", "--asset", FSHARE, "--unlock_secs", 0)
        check(tk_unlocked_now() < stepped and tk_unlocked_now() >= u0,
              "unlock_secs 0 does not release the running step at once")
        # settle prices for the later phases: the owner reprices down (a fall
        # applies at once) and back up, which with unlock_secs 0 is immediate
        now = int(time.time()) - 4
        invoke("agama", ORACLE, "force_price", "--asset", FSHARE, "--price", tk_price, "--timestamp", now)
        invoke("agama", ORACLE, "force_price", "--asset", FSHARE, "--price", stepped, "--timestamp", now + 1)
    check(tk_unlocked_now() == stepped, "with unlock_secs 0 a new step is released at once")
    check(live() == ta_before + full_step, f"live valuation up by the full step {full_step}")
    check(num(view(VAULT, "convert_to_assets", "--shares", USDC)) == before, "the settled price waits for a settlement")
    settle(propose(), "None")
    after = num(view(VAULT, "convert_to_assets", "--shares", USDC))
    check(after > before, f"agUSD price rose {before} -> {after}")
    invariants(users, "yield")

    log("== phase 7: no exit without a request")
    small = users[1]
    check(num(view(VAULT, "max_withdraw", "--owner", addr(small))) == 0
          and num(view(VAULT, "max_redeem", "--owner", addr(small))) == 0, "nothing claimable: max_* are 0")
    check(fails(small, VAULT, "redeem", "--shares", USDC, "--receiver", addr(small), "--owner", addr(small),
                "--operator", addr(small)), "redeem without a settled request refused")
    check(fails(small, VAULT, "sync_redeem", "--shares", USDC, "--receiver", addr(small), "--owner", addr(small),
                "--min_assets", 0), "sync_redeem refused")
    # SEP-41 burn: the holder's shares and the supply fall by the same amount
    supply0 = num(view(VAULT, "total_supply"))
    bal0 = num(view(VAULT, "balance", "--account", addr(small)))
    invoke(small, VAULT, "burn", "--from", addr(small), "--amount", 1000)
    check(num(view(VAULT, "total_supply")) == supply0 - 1000
          and num(view(VAULT, "balance", "--account", addr(small))) == bal0 - 1000,
          "burn 1000 stroops: balance and supply down by 1000")
    check(fails(users[2], VAULT, "burn_from", "--spender", addr(users[2]), "--from", addr(small), "--amount", 1),
          "burn_from without an allowance refused")
    invariants(users, "burn")

    log("== phase 8: exit requests, a settlement that pays them in part")
    order = sorted(users, key=lambda u: -num(view(VAULT, "balance", "--account", addr(u))))[:4]
    asked = {}
    for u in order:
        asked[u] = num(view(VAULT, "balance", "--account", addr(u)))
        as_user("request_redeem", u, "--shares", asked[u])
    check(sum(num(view(VAULT, "pending_redeem_request", "--controller", addr(u))) for u in order) == sum(asked.values()),
          "pending redemptions = requested shares")
    last = order[-1]
    invoke(last, VAULT, "cancel_request_redeem", "--controller", addr(last))
    check(num(view(VAULT, "balance", "--account", addr(last))) == asked[last], f"{last} cancelled and has the shares back")
    as_user("request_redeem", last, "--shares", asked[last])

    def redeem_list():
        lo, hi = (int(x) for x in view(VAULT, "redeem_request_bounds"))
        return [(e["controller"], i) for i in range(lo, hi) for e in [view(VAULT, "redeem_request_at", "--seq", i)] if e]
    listed = redeem_list()
    check([c for c, _ in listed] == [addr(u) for u in order], "the vault lists the exits in order")

    def picks(total):
        """What the watchdog would pay now: oldest first, up to the free USDC."""
        waiting = [(c, num(view(VAULT, "pending_redeem_request", "--controller", c)), i) for c, i in redeem_list()]
        return epochs.choose_picks(waiting, num(view(VAULT, "liquid_assets")), total, num(view(VAULT, "total_supply")))
    total = propose()
    check(fails(last, VAULT, "cancel_request_redeem", "--controller", addr(last)), "a frozen exit cannot be cancelled")
    some = picks(total)
    check(0 < sum(n for _, n in some) < sum(asked.values()), f"the free USDC pays {len(some)} exits, the last in part")
    two = sorted([(addr(order[0]), 1), (addr(order[1]), 1)], key=lambda p: epochs.address_key(p[0]))
    check(fails("agv-settler", VAULT, "settle", *settle_args(total, "Redeem", two[::-1])), "picks out of order refused")
    check(fails("agv-settler", VAULT, "settle", *settle_args(total, "Redeem", [(addr(order[0]), asked[order[0]] + 1)])),
          "a pick above the request refused")
    everything = sorted(((addr(u), n) for u, n in asked.items()), key=lambda p: epochs.address_key(p[0]))
    check(fails("agv-settler", VAULT, "settle", *settle_args(total, "Redeem", everything)),
          "exits above the free USDC refused")
    settle(total, "Redeem", some)
    for c, n in some:
        check(num(view(VAULT, "claimable_redeem_request", "--controller", c)) == n, f"{c[:6]} can claim {n / USDC:.4f} agUSD")
    check(num(view(VAULT, "pending_redeem_request", "--controller", addr(last))) == asked[last],
          "the youngest exit keeps waiting")
    invariants(users, "paid in part")

    log("== phase 9: the partner redemption through the operator, then the rest of the exits")
    held = num(view(PARTNER, "units"))
    price_now = tk_price_now()
    redeem_units = held * 9 // 10
    usdc_back = units_value(redeem_units, price_now)
    check(fails("agv-operator", PARTNER, "settle_redemption", "--units", redeem_units,
                "--usdc", usdc_back * 95 // 100, code=6006), "redemption paid 5% short refused")
    check(fails("agv-operator", PARTNER, "settle_redemption", "--units", held + 1,
                "--usdc", units_value(held + 1, price_now), code=6003), "redemption above units held refused")
    check(fails("agv-curator", PARTNER, "settle_redemption", "--units", redeem_units, "--usdc", usdc_back),
          "non-operator cannot settle a redemption")
    op0 = usdc_balance(operator)
    invoke("agv-operator", PARTNER, "settle_redemption", "--units", redeem_units, "--usdc", usdc_back)
    check(num(view(PARTNER, "units")) == held - redeem_units, "redeemed units removed")
    check(usdc_balance(PARTNER) == usdc_back and usdc_balance(operator) == op0 - usdc_back,
          f"operator paid {usdc_back / USDC:.2f} USDC into the adapter")
    check(fails("agv-operator", ENGINE, "deallocate", "--adapter", PARTNER, "--amount", usdc_back),
          "non-curator cannot deallocate")
    lq0 = num(view(VAULT, "liquid_assets"))
    invoke("agv-curator", ENGINE, "deallocate", "--adapter", PARTNER, "--amount", usdc_back)
    check(num(view(VAULT, "liquid_assets")) == lq0 + usdc_back, "deallocate returned the USDC to the vault")
    total = propose()
    settle(total, "Redeem", picks(total))
    check(redeem_list() == [], "exits paid whole leave the list")
    invariants(users, "exits settled")
    for i, u in enumerate(order):
        check(num(view(VAULT, "claimable_redeem_request", "--controller", addr(u))) == asked[u], f"{u} can claim it all")
        b0 = usdc_balance(addr(u))
        claim(u, "redeem", by=None if i else "agv-curator")
        got = usdc_balance(addr(u)) - b0
        check(got > 0, f"{u}: deposited {deposits[u] / USDC:.2f}, got {got / USDC:.4f} USDC")
    check(fails(order[0], VAULT, "redeem", "--shares", 1, "--receiver", addr(order[0]), "--owner", addr(order[0]),
                "--operator", addr(order[0])), "a second claim has nothing to pay")
    invariants(users, "claimed")

    log("== phase 10: pause")
    invoke("agama", VAULT, "pause", "--caller", owner)
    u = next(x for x in users if x not in order)
    mint(addr(u), 3 * USDC)

    def request_refused(what, code=None):
        check(fails(u, VAULT, "request_deposit", "--assets", USDC, "--controller", addr(u), "--owner", addr(u), code=code),
              what)
    request_refused("paused: request_deposit fails", 1000)
    check(fails(u, VAULT, "request_redeem", "--shares", USDC, "--controller", addr(u), "--owner", addr(u), code=1000),
          "paused: request_redeem fails")
    check(fails("agama", VAULT, "owner_propose_valuation", "--total_assets", live()), "paused: no proposal")
    # The adapter refuses dispatch while the vault is paused (#6017); with no
    # idle USDC on the adapter the idle check may refuse it first.
    idle_now = usdc_balance(PARTNER)
    check(fails("agv-operator", PARTNER, "dispatch", "--amount", min(idle_now, USDC) or USDC,
                code=6017 if idle_now >= 10 else None), "paused: dispatch refused")
    check(fails("agv-curator", VAULT, "pause", "--caller", curator), "only owner pauses")
    check(fails("agv-curator", VAULT, "unpause", "--caller", curator), "only owner unpauses")
    invoke("agama", VAULT, "unpause", "--caller", owner)
    as_user("request_deposit", u, "--assets", USDC)
    check(True, "unpaused: a request works")

    log("== phase 11: stale price freezes valuation")
    check(fails("agv-curator", PARTNER, "set_limits", "--max_age", 1, "--max_slippage_bps", 100),
          "only the owner sets adapter limits")
    check(fails("agv-curator", PARTNER, "set_loss_budget", "--loss_budget_bps", 100),
          "only the owner sets the fill-loss budget")
    check(fails("agama", PARTNER, "set_loss_budget", "--loss_budget_bps", 101, code=6008),
          "loss budget above 100 bps refused")
    invoke("agama", PARTNER, "set_limits", "--max_age", 1, "--max_slippage_bps", 100)
    time.sleep(8)
    known = num(view(VAULT, "total_assets"))
    check(fails("agama", VAULT, "owner_propose_valuation", "--total_assets", known, code=6004),
          "stale fund share price: no valuation can be proposed")
    invoke("agama", PARTNER, "set_limits", "--max_age", 14 * 86400, "--max_slippage_bps", 100)
    settle(propose(), "Deposit")
    claim(u, "deposit")
    check(True, "limits restored: the pending deposit settles")
    if UNLOCK_SECS > 0:
        invoke("agama", ORACLE, "set_unlock_secs", "--asset", FSHARE, "--unlock_secs", UNLOCK_SECS)
        check(int(view(ORACLE, "feed_config", "--asset", FSHARE)["unlock_secs"]) == UNLOCK_SECS,
              "unlock_secs restored")
    invariants(users, "final")

    log(f"== done: {checks['pass']} passed, {checks['fail']} failed")
    return 0 if checks["fail"] == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
