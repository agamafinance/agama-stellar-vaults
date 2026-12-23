#!/usr/bin/env python3
"""Launches the whole system closed to outside money, before the partner is in production (docs/MAINNET.md).

    python3 scripts/launch_closed.py --network testnet --prefix agr --safe 0x…   # rehearsal
    python3 scripts/launch_closed.py --network mainnet --prefix agm --safe 0x… --i-mean-mainnet

Role accounts and the two 2-of-3 multisigs, every contract, a deposit of the team's own USDC settled by two signers, a
small agUSD/USDC pool, a withdrawal, the deposit cap at 0, and ownership to the multisig. The deposit cap is set to
that one deposit before the vault can take any. No fund price is opened: no fund share can be booked.

Each step reads the chain first, so a run that stopped is run again as is. Transactions are listed in <out>.log.
Identities: <prefix>-{deployer,owner,settler,ms1,ms2,ms3,keeper,reporter,guardian,curator,operator}.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import time

import settle_ms
import stellar_ms

ONE = 10_000_000
EXAMPLE = json.load(open("deployments/mainnet.example.json"))
SOROSWAP = "CAG5LRYQ5JVEUI5TEID72EYOVX44TTUJT5BQR2J6J77FH65PCCFAJDDH"  # soroswap/core public/mainnet.contracts.json
XLM = {"owner": 6, "settler": 10, "keeper": 10, "reporter": 3, "guardian": 3, "curator": 3, "operator": 3}
os.environ.setdefault("STELLAR_INCLUSION_FEE", "1000000")  # a maximum, 0.1 XLM

ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--network", choices=["testnet", "mainnet"], required=True)
ap.add_argument("--prefix", required=True)
ap.add_argument("--safe", required=True, help="the treasury Safe: CCTP recipient")
ap.add_argument("--out", help="default deployments/<network>.json, testnet: /tmp/launch-testnet.json")
ap.add_argument("--deposit", type=float, default=170)
ap.add_argument("--pool", type=float, default=50)
ap.add_argument("--withdraw", type=float, default=10)
ap.add_argument("--i-mean-mainnet", action="store_true")
A = ap.parse_args()
NET, MAIN = A.network, A.network == "mainnet"
if MAIN and not A.i_mean_mainnet:
    raise SystemExit("mainnet: add --i-mean-mainnet")
OUT = A.out or ("deployments/mainnet.json" if MAIN else "/tmp/launch-testnet.json")
DEPOSIT, POOL, WITHDRAW = (int(x * ONE) for x in (A.deposit, A.pool, A.withdraw))
TEST = json.load(open("deployments/testnet-app.json"))
SRC = EXAMPLE if MAIN else TEST
USDC, ISSUER, BOND, BRIDGE = SRC["usdc"], SRC["usdcIssuer"], SRC["bond"], SRC["partnerBridge"]
ROUTER = SOROSWAP if MAIN else TEST["soroswap"]["router"]


def key(role):
    return f"{A.prefix}-{role}"


def sh(args, env=None):
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True, env=env)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:10]))}: {(r.stderr.strip() or r.stdout.strip())[-900:]}")
    return r.stdout.strip(), r.stderr


def log(what, tx=""):
    line = f"{time.strftime('%H:%M:%S')} {what}{' ' + tx if tx else ''}"
    print(line, flush=True)
    with open(OUT + ".log", "a") as f:
        f.write(line + "\n")


def land():
    """Public RPCs sit behind a load balancer: right after a transaction one of them can still answer from the ledger
    before it, and the next step would act on that."""
    time.sleep(12 if MAIN else 1)


def view(cid, fn, *args):
    out, _ = sh(["stellar", "contract", "invoke", "--quiet", "--network", NET, "--source", key("deployer"), "--send", "no",
                 "--id", cid, "--", fn, *args])
    return json.loads(out) if out else None


def invoke(who, cid, fn, *args):
    """Never retried: a network error does not say whether it landed. Running the script again reads the chain."""
    _, err = sh(["stellar", "contract", "invoke", "--network", NET, "--source", key(who), "--send", "yes",
                 "--id", cid, "--", fn, *args])
    tx = re.findall(r"\b[0-9a-f]{64}\b", err)
    log(f"{fn} ({who})", tx[-1] if tx else "")
    land()


def by_multisig(who, cid, *call):
    log(f"{call[0]} ({who}, 2 of 3)", stellar_ms.invoke(key(who), [key("ms1"), key("ms2")], cid, list(call), NET))
    land()


def exists(role):
    try:
        return stellar_ms.account(key(role), NET)
    except Exception as e:
        if getattr(e, "code", None) == 404:
            return None
        raise


ADDR = {r: stellar_ms.addr(key(r)) for r in ("deployer", *XLM, "ms1", "ms2", "ms3")}
ME, OWNER, SETTLER = ADDR["deployer"], ADDR["owner"], ADDR["settler"]

# ---------------------------------------------------------------- 1. accounts
acc = exists("deployer")
if not acc:
    raise SystemExit(f"fund the deployer first: {ME}")
if not any(b.get("asset_issuer") == ISSUER and b.get("asset_code") == "USDC" for b in acc["balances"]):
    sh(["stellar", "tx", "new", "change-trust", "--network", NET, "--source", key("deployer"), "--line", f"USDC:{ISSUER}"])
    log("USDC trustline (deployer)")
for role, xlm in XLM.items():
    if not exists(role):
        sh(["stellar", "tx", "new", "create-account", "--network", NET, "--source", key("deployer"),
            "--destination", ADDR[role], "--starting-balance", int(xlm * ONE)])
        log(f"account {role} {ADDR[role]} created with {xlm} XLM")
for role in ("owner", "settler"):
    s = stellar_ms.setup(key(role), [key(f"ms{i}") for i in (1, 2, 3)], 2, NET)
    assert s["thresholds"] == [2, 2, 2] and s["signers"][ADDR[role]] == 0, s
    log(f"{role} is a 2-of-3 multisig")
have = int(view(USDC, "balance", "--id", ME))
state = json.load(open(OUT)) if os.path.exists(OUT) else {}
if not state.get("launched") and not state.get("contracts") and have < DEPOSIT + POOL:
    raise SystemExit(f"accounts ready. Send {(DEPOSIT + POOL) / ONE:.0f} USDC to {ME} (has {have / ONE:,.2f}), run again")

# ---------------------------------------------------------------- 2. contracts
if not state.get("contracts") or state.get("deployStatus") == "partial":
    env = dict(os.environ, NET=NET, I_MEAN_MAINNET="yes", SOURCE=key("deployer"), USDC=USDC, OUT=OUT,
               CURATOR=ADDR["curator"], OPERATOR=ADDR["operator"], REPORTER=ADDR["reporter"], GUARDIAN=ADDR["guardian"],
               VALUATION_MANAGER=ADDR["keeper"], SETTLER=SETTLER, FEE_RECEIVER=OWNER, FEE_EXIT_BPS="0", BOND=BOND,
               BOND_CAP_BPS="0", BOND_OPERATOR=ADDR["operator"], CCTP_MESSENGER=BRIDGE["cctpTokenMessenger"],
               CCTP_DOMAIN="0", CCTP_RECIPIENT=A.safe, CCTP_TRANSMITTER=BRIDGE["messageTransmitter"],
               PARTNER_JSON=json.dumps({"evmChainId": 1 if MAIN else 11155111, "status": "pending"}))
    log("deploying the contracts")
    sh(["./scripts/deploy-testnet.sh"], env=env)
D = json.load(open(OUT))
C = D["contracts"]
V = C["vault"]
for name, cid in C.items():
    log(f"{name} {cid}")


def save(**kw):
    D.update(kw)
    with open(OUT + ".tmp", "w") as f:
        json.dump(D, f, indent=2)
        f.write("\n")
    os.replace(OUT + ".tmp", OUT)


save(settler=SETTLER, settlerSigners=[ADDR[f"ms{i}"] for i in (1, 2, 3)], settlerThreshold=2, softwareSigners=True,
     usdcIssuer=ISSUER)


def settle(mode, picks=()):
    """The keeper proposes, two of the three settlers sign what `verify` accepts."""
    if view(V, "proposed_valuation") is None:
        invoke("keeper", V, "propose_valuation", "--total_assets", view(V, "live_valuation"))
    total = int(view(V, "proposed_valuation"))
    t = settle_ms.build(NET, SETTLER, V, total, mode, list(picks))
    settle_ms.verify(t["xdr"], D)
    xdr = t["xdr"]
    for s in ("ms1", "ms2"):
        xdr = settle_ms.sh(["stellar", "tx", "sign", "--network", NET, "--sign-with-key", key(s)], stdin=xdr)
    res = json.loads(settle_ms.sh(["stellar", "tx", "send", "--network", NET], stdin=xdr))
    if res.get("status") != "SUCCESS":
        raise SystemExit(f"settlement: {res}")
    log(f"settle {total / ONE:,.2f} USDC, {mode} (settler, 2 of 3)", t["hash"])
    land()


def mine(fn):
    return int(view(V, fn, "--controller", ME))


# ---------------------------------------------------------------- 3. the team's deposit, and only it
if not D.get("launched"):
    if int(view(V, "max_cap")) > DEPOSIT:
        invoke("deployer", V, "set_max_cap", "--assets", DEPOSIT)
    if int(view(V, "total_supply")) == 0 or mine("claimable_deposit_request"):
        if not mine("claimable_deposit_request"):
            if not mine("pending_deposit_request"):
                invoke("deployer", V, "request_deposit", "--assets", DEPOSIT, "--controller", ME, "--owner", ME)
            settle("Deposit")
        invoke("deployer", V, "deposit", "--assets", mine("claimable_deposit_request"), "--receiver", ME, "--from", ME,
               "--operator", ME)

    # ------------------------------------------------------------ 4. pool
    pair_of = ("router_pair_for", "--token_a", V, "--token_b", USDC)
    try:
        pair = view(ROUTER, *pair_of)
        funded = all(int(x) > 0 for x in view(pair, "get_reserves"))
    except RuntimeError:
        funded = False
    if not funded:
        invoke("deployer", ROUTER, "add_liquidity", "--token_a", V, "--token_b", USDC, "--amount_a_desired", POOL,
               "--amount_b_desired", POOL, "--amount_a_min", POOL * 99 // 100, "--amount_b_min", POOL * 99 // 100,
               "--to", ME, "--deadline", int(time.time()) + 900)
        pair = view(ROUTER, *pair_of)
    save(soroswap={"router": ROUTER, "pair": pair})
    if not D.get("swapped"):
        invoke("deployer", ROUTER, "swap_exact_tokens_for_tokens", "--amount_in", ONE, "--amount_out_min", ONE * 9 // 10,
               "--path", json.dumps([V, USDC]), "--to", ME, "--deadline", int(time.time()) + 900)
        save(swapped=True)

    # ------------------------------------------------------------ 5. a withdrawal
    if not D.get("withdrawn"):
        if not mine("claimable_redeem_request"):
            if not mine("pending_redeem_request"):
                invoke("deployer", V, "request_redeem", "--shares", WITHDRAW, "--controller", ME, "--owner", ME)
            settle("Redeem", [(ME, WITHDRAW)])
        invoke("deployer", V, "redeem", "--shares", mine("claimable_redeem_request"), "--receiver", ME, "--owner", ME,
               "--operator", ME)
        save(withdrawn=True)

    # ------------------------------------------------------------ 6. closed, and handed over
    if int(view(V, "max_cap")) != 0:
        invoke("deployer", V, "set_max_cap", "--assets", 0)
    r = subprocess.run(["stellar", "contract", "invoke", "--network", NET, "--source", key("deployer"), "--send", "no",
                        "--id", V, "--", "request_deposit", "--assets", str(ONE), "--controller", ME, "--owner", ME],
                       capture_output=True, text=True)
    refused = re.search(r"Error\(Contract, #\d+\)", r.stderr + r.stdout)
    if not r.returncode or not refused:
        raise SystemExit(f"a deposit is not refused by the vault: {(r.stderr or r.stdout)[-300:]}")
    log("a deposit is refused: " + refused.group(0))
    left = int(view(V, "balance", "--account", ME))
    if left:
        invoke("deployer", V, "transfer", "--from", ME, "--to", OWNER, "--amount", left)
    for name, cid in C.items():
        if view(cid, "get_owner") == OWNER:
            continue
        ledger = int(json.loads(sh(["stellar", "ledger", "latest", "--network", NET, "--output", "json"])[0])["sequence"])
        invoke("deployer", cid, "transfer_ownership", "--new_owner", OWNER, "--live_until_ledger", ledger + 2000)
        by_multisig("owner", cid, "accept_ownership")
        assert view(cid, "get_owner") == OWNER, name
    save(owner=OWNER, ownerSigners=D["settlerSigners"], ownerThreshold=2, launched=int(time.time()))

for fn, want in (("total_supply", DEPOSIT - WITHDRAW), ("max_cap", 0), ("live_valuation", DEPOSIT - WITHDRAW)):
    got = int(view(V, fn))
    log(f"{fn} {got / ONE:,.7f}")
    assert abs(got - want) <= 10, (fn, got, want)
log(f"done: {view(V, 'balance', '--account', OWNER)} agUSD units on the owner multisig, "
    f"{float(next(b['balance'] for b in exists('deployer')['balances'] if b['asset_type'] == 'native')):,.1f} XLM left")
