#!/usr/bin/env python3
"""Clean redeploy of the app's testnet system on the current contracts.

    python3 scripts/redeploy-app.py [deployments/testnet-app.json] [--force]

1. Deploys vault, engine, oracle (FSHARE feed), the private-credit adapter and the
   Etherfuse adapter with `deploy-testnet.sh`: 100% to the partner, Etherfuse
   registered at 0% (the owner raises it), reserve floor 0, the guardian set on
   vault, engine and oracle and made the oracle's confirmer (docs/NAV_PROTECTION.md), the keeper's key
   (`agv-keeper`) as the vault's valuation manager and the watchdog's (`agv-settler`) as its settler,
   the multisig as fee receiver, every fee 0 (the exit rate for good), dispatch burns USDC through CCTP to the treasury
   Safe on Ethereum Sepolia. The CCTP settings
   (messenger, domain, recipient, messageTransmitter) and the `partner` section
   come from the current deployment file.
2. The owner opens the FSHARE feed at the partner's live share price
   (`MasterVault.convertToAssets(1e6)`, read from every RPC in the `partner`
   section, all must agree). Refused if it is more than 1% away from the old
   oracle's last price, unless `--force`.
3. The owner seeds the vault (first deposit, never redeemed) and deposits what the pool needs: one
   request, proposed by `agv-keeper`, settled by `agv-settler`, claimed.
4. Creates the agUSD/USDC Soroswap pool for the new agUSD.
5. Hands ownership of every contract to the multisig owner (`agv-owner`, 2 of
   agv-ms1..3): `agama` proposes, the multisig accepts (scripts/stellar_ms.py).
6. Retires the old vault: closes its deposits (`set_deposits_closed --closed true`,
   or `set_max_cap --assets 0` on an asynchronous vault; holders can still
   exit), or `pause` on an older Wasm without either. Aborts if none works. The old addresses go under "retired" and the file is rewritten.

Resumable: the new system's addresses are kept in DEP.new as they are
deployed; a rerun continues from there and skips every step whose effect is
already on-chain (feed open, vault seeded, pool funded).

Roles (stellar-cli identities): agama = deployer (owner until step 5),
agv-owner = multisig owner, agv-ms1..3 its signers, agv-curator, agv-operator,
agv-reporter, agv-guardian, agv-keeper (the vault's valuation manager), agv-settler (its settler; create and
fund it first: `stellar keys generate agv-settler --network testnet --fund`),
agv-ef-operator (the Etherfuse adapter's own operator). The USDC is Circle's testnet USDC.
"""
import argparse
import base64
import json
import os
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import stellar_ms  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("deployment", nargs="?", default="deployments/testnet-app.json")
ap.add_argument("--force", action="store_true", help="open the feed even if >1%% off the old oracle")
A = ap.parse_args()

DEP = A.deployment
NET = "testnet"
ONE = 10_000_000
SEED = 100 * ONE
POOL = 500 * ONE  # each side
FSHARE = '{"Other":"FSHARE"}'
CETES = "CBHO5IB4NP5PJLDZWVZWF5HGQQI524FZMI5X77RIHKY2TQO6ZK6XTMPD"  # Etherfuse CETES on testnet
MS, MS_SIGN = "agv-owner", ["agv-ms1", "agv-ms2"]

old = json.load(open(DEP))
# deploy-testnet.sh names the feed FSHARE (neutral); an older deployment may use another symbol.
OLD_FEED = json.dumps({"Other": old.get("partner", {}).get("feedSymbol", "FSHARE")}, separators=(",", ":"))
assert old["network"] == "testnet", "testnet only"
OC = old["contracts"]
USDC = old["usdc"]
ROUTER = old["soroswap"]["router"]
BR = old["partnerBridge"]
PARTNER = old.get("partner")
if not PARTNER:
    raise SystemExit(f"{DEP} has no `partner` section (see scripts/keeper.py)")
for k in ("cctpTokenMessenger", "domain", "recipient", "messageTransmitter"):
    if BR.get(k) in (None, ""):
        raise SystemExit(f"{DEP}: partnerBridge.{k} missing")


def sh(args, env=None):
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True, env=env)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:8]))}: {r.stderr.strip()[-600:]}")
    return r.stdout.strip()


def addr(key):
    return sh(["stellar", "keys", "address", key])


def invoke(src, cid, fn, *args, send=True, retry=True):
    """Retries only network flakiness, and only for calls safe to repeat."""
    for n in range(4):
        try:
            return sh(["stellar", "contract", "invoke", "--quiet", "--network", NET, "--source", src,
                       "--send", "yes" if send else "no", "--id", cid, "--", fn, *args])
        except RuntimeError as e:
            flaky = any(s in str(e) for s in ("timeout", "Timeout", "502", "503", "connection", "TRY_AGAIN"))
            if n == 3 or not send or not retry or not flaky:
                raise
            print(f"  retry {fn}: {str(e)[-160:]}")
            time.sleep(6)


def view(cid, fn, *args):
    out = invoke("agama", cid, fn, *args, send=False)
    try:
        return json.loads(out) if out else None
    except json.JSONDecodeError:
        return out


def log(m):
    print(time.strftime("%H:%M:%S"), m, flush=True)


def eth_quorum(to, data):
    got = {}
    for u in PARTNER["rpcs"]:
        try:
            body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_call",
                               "params": [{"to": to, "data": data}, "latest"]}).encode()
            res = json.load(urllib.request.urlopen(urllib.request.Request(
                u, body, {"Content-Type": "application/json", "User-Agent": "agama-redeploy"}), timeout=20))
            got[u] = res["result"]
        except Exception as e:
            log(f"  RPC {u.split('//')[-1].split('/')[0]} failed ({type(e).__name__})")
    if len(got) < PARTNER.get("minRpcs", 3) or len(set(got.values())) != 1:
        raise SystemExit(f"The partner read: {len(got)} RPCs answered, values {sorted(set(got.values()))}: refusing")
    return next(iter(got.values()))


ME = addr("agama")

# ---------------------------------------------------------------- 1. contracts
tmp = DEP + ".new"
partial = not os.path.exists(tmp) or json.load(open(tmp)).get("deployStatus") == "partial"
if partial:
    env = dict(os.environ, SOURCE="agama", USDC=USDC, CURATOR=addr("agv-curator"),
               OPERATOR=addr("agv-operator"), REPORTER=addr("agv-reporter"), RESERVE_BPS="0",
               OUT=tmp, CCTP_MESSENGER=BR["cctpTokenMessenger"],
               CCTP_DOMAIN=str(BR["domain"]), CCTP_RECIPIENT=BR["recipient"],
               CCTP_TRANSMITTER=BR["messageTransmitter"], PARTNER_JSON=json.dumps(PARTNER),
               GUARDIAN=addr("agv-guardian"), VALUATION_MANAGER=addr("agv-keeper"), SETTLER=addr("agv-settler"),
               FEE_RECEIVER=addr(MS), BOND=CETES, BOND_CAP_BPS="0",
               BOND_OPERATOR=addr("agv-ef-operator"))
    log("deploying" + (" (resuming)" if os.path.exists(tmp) else ""))
    print(sh(["./scripts/deploy-testnet.sh"], env=env))
else:
    log(f"contracts already deployed ({tmp})")
new = json.load(open(tmp))
C = new["contracts"]

# ---------------------------------------------------------------- 2. open the FSHARE feed
if view(C["oracle"], "lastprice", "--asset", FSHARE):
    log("FSHARE feed already open")
else:
    mv = PARTNER["masterVault"]
    dec = int(eth_quorum(mv, "0x313ce567"), 16)
    asset = "0x" + eth_quorum(mv, "0x38d52e0f")[-40:]
    adec = int(eth_quorum(asset, "0x313ce567"), 16)
    assets = int(eth_quorum(mv, "0x07a2d13a" + (10 ** dec).to_bytes(32, "big").hex()), 16)
    price = assets * ONE // 10 ** adec
    ref = view(OC["oracle"], "lastprice", "--asset", OLD_FEED)
    if ref:
        dev = abs(price - int(ref["price"])) * 10_000 / int(ref["price"])
        log(f"The partner {price / ONE:.7f} vs old oracle {int(ref['price']) / ONE:.7f} ({dev:.1f} bps)")
        if dev > 100 and not A.force:
            raise SystemExit("The partner price is more than 1% away from the old oracle's: refusing (--force)")
    elif not A.force:
        raise SystemExit("old oracle has no price to check against: refusing (--force)")
    invoke("agama", C["oracle"], "force_price", "--asset", FSHARE, "--price", price,
           "--timestamp", int(time.time()) - 30)
    log(f"FSHARE feed opened at {price / ONE:.7f}")


def my_assets():
    shares = int(view(C["vault"], "balance", "--account", ME))
    return int(view(C["vault"], "convert_to_assets", "--shares", shares)) if shares else 0


def deposit(assets):
    """Deposits for the owner through a settlement of its own (docs/ASYNC_VAULT.md). Each step looks at the vault
    first, so a rerun goes on where the last run stopped."""
    v = C["vault"]

    def amount(kind):
        return int(view(v, f"{kind}_deposit_request", "--controller", ME))

    if not amount("claimable"):
        if not amount("pending"):
            invoke("agama", v, "request_deposit", "--assets", assets, "--controller", ME, "--owner", ME, retry=False)
        proposed = view(v, "proposed_valuation")
        if proposed is None:
            proposed = view(v, "live_valuation")
            invoke("agv-keeper", v, "propose_valuation", "--total_assets", proposed, retry=False)
        invoke("agv-settler", v, "settle", "--total_assets", proposed, "--mode", '"Deposit"', "--redeem_picks", "[]",
               retry=False)
    invoke("agama", v, "deposit", "--assets", amount("claimable"), "--receiver", ME, "--from", ME, "--operator", ME,
           retry=False)


# ---------------------------------------------------------------- 3. seed
if int(view(C["vault"], "balance", "--account", ME)) > 0:
    log("vault already seeded")
else:
    deposit(SEED + POOL)
    log(f"deposited {(SEED + POOL) / ONE:.0f} USDC: the seed and the pool's side")

# ---------------------------------------------------------------- 4. Soroswap pool
try:
    pair = json.loads(invoke("agama", ROUTER, "router_pair_for", "--token_a", C["vault"], "--token_b", USDC,
                             send=False))
    reserves = view(pair, "get_reserves")
    funded = bool(reserves) and all(int(x) > 0 for x in reserves)
except RuntimeError:
    pair, funded = None, False
if funded:
    log(f"pool {pair} already funded")
else:
    missing = SEED + POOL - my_assets()
    if missing > ONE:
        deposit(missing)
    invoke("agama", ROUTER, "add_liquidity", "--token_a", C["vault"], "--token_b", USDC,
           "--amount_a_desired", POOL, "--amount_b_desired", POOL, "--amount_a_min", POOL * 99 // 100,
           "--amount_b_min", POOL * 99 // 100, "--to", ME, "--deadline", int(time.time()) + 600, retry=False)
    pair = json.loads(invoke("agama", ROUTER, "router_pair_for", "--token_a", C["vault"], "--token_b", USDC,
                             send=False))
    log(f"pool {pair}: {POOL / ONE:.0f} agUSD / {POOL / ONE:.0f} USDC")

# ---------------------------------------------------------------- 5. multisig owner
MS_ADDR = addr(MS)
if stellar_ms.show(MS)["signers"].get(MS_ADDR, 1) != 0:
    raise SystemExit(f"{MS} is not a multisig yet: scripts/stellar_ms.py setup first")
for name, cid in C.items():
    owner = view(cid, "get_owner")
    if owner == MS_ADDR:
        log(f"{name}: owned by the multisig")
        continue
    if owner != ME:
        raise SystemExit(f"{name}: owner is {owner}, expected {ME} or {MS_ADDR}")
    ledger = int(json.loads(sh(["stellar", "ledger", "latest", "--network", NET, "--output", "json"]))["sequence"])
    invoke("agama", cid, "transfer_ownership", "--new_owner", MS_ADDR, "--live_until_ledger", ledger + 2000)
    stellar_ms.invoke(MS, MS_SIGN, cid, ["accept_ownership"])
    if view(cid, "get_owner") != MS_ADDR:
        raise SystemExit(f"{name}: ownership did not move to the multisig")
    log(f"{name}: ownership accepted by the multisig (2 of 3)")

# ---------------------------------------------------------------- 6. retire the old system
# Closing deposits keeps exits open; pausing would lock holders in, so it is
# only the fallback for an old vault Wasm that cannot close them.
OLD_OWNER = view(OC["vault"], "get_owner")
MISSING = ("unrecognized subcommand", "not found in contract spec")  # the Wasm has no such function


def close_deposits(check, closed, *call):
    """Closes the old vault's deposits with `call`. False when its Wasm has no such function."""
    try:
        if closed(view(OC["vault"], check)):
            log("old vault deposits already closed")
            return True
        if OLD_OWNER == MS_ADDR:  # a system deployed after the multisig: 2 of 3 close it
            stellar_ms.invoke(MS, MS_SIGN, OC["vault"], list(call))
        else:
            invoke("agama", OC["vault"], *call)
        if not closed(view(OC["vault"], check)):
            raise RuntimeError(f"{call[0]} did not land")
        log(f"old vault retired with {call[0]} (exits stay open)")
        return True
    except RuntimeError as e:
        if any(s in str(e) for s in MISSING):
            return False
        raise SystemExit(f"ABORT: closing deposits on the old vault failed, deployment file not "
                         f"rewritten: {str(e)[-300:]}")


if not (close_deposits("deposits_closed", lambda x: x is True, "set_deposits_closed", "--closed", "true")
        or close_deposits("max_cap", lambda x: str(x) == "0", "set_max_cap", "--assets", "0")):
    log("old vault cannot close its deposits (older Wasm): pausing it instead")
    if view(OC["vault"], "paused") is not True:
        try:
            invoke("agama", OC["vault"], "pause", "--caller", ME)
        except RuntimeError as e2:
            raise SystemExit(f"ABORT: pausing the old vault failed, deployment file not rewritten: "
                             f"{str(e2)[-300:]}")
    if view(OC["vault"], "paused") is not True:
        raise SystemExit("ABORT: the old vault is still not paused; deployment file not rewritten")
    log("old vault retired with pause")

retired = dict(old.get("retired", {}))
tag = time.strftime("%Y%m%d%H%M")
retired.update({f"{k}@{tag}": v for k, v in OC.items()})
retired[f"soroswapPair@{tag}"] = old["soroswap"]["pair"]
out = {
    "network": "testnet",
    "usdc": USDC,
    "owner": MS_ADDR, "ownerSigners": sorted(k for k, w in stellar_ms.show(MS)["signers"].items() if w),
    "ownerThreshold": stellar_ms.show(MS)["thresholds"][1],
    "curator": new["curator"], "operator": new["operator"],
    "reporter": new["reporter"], "guardian": new.get("guardian"),
    "valuationManager": new["valuationManager"], "settler": new["settler"],
    "feeReceiver": new["feeReceiver"], "feeRates": new["feeRates"],
    "oracleResolution": new.get("oracleResolution"), "bond": new.get("bond"),
    "bondOperator": new.get("bondOperator"),
    "contracts": C,
    "soroswap": {"router": ROUTER, "pair": pair},
    "usdcIssuer": old["usdcIssuer"],
    "retired": retired,
    "partnerBridge": BR,
    "partner": dict(PARTNER, feedSymbol="FSHARE"),
}
out.update({k: v for k, v in old.items() if k in ("treasury",)})
if out.get("treasury"):
    # the bot's CCTP burns are pinned to this 32-byte id: until two Safe owners run SetBurnTarget, redemptions
    # cannot leave Ethereum (SetBurnTarget and UpdatePolicy check SepoliaAddresses.ADAPTER against it)
    raw = base64.b32decode(C["privateCreditAdapter"])
    out["treasury"]["adapter32"] = "0x" + raw[1:33].hex()
    log(f"ACTION: set SepoliaAddresses.ADAPTER = {out['treasury']['adapter32']}, then two Safe owners run "
        f"evm/script/SetBurnTarget.s.sol")
with open(DEP, "w") as f:
    json.dump(out, f, indent=2)
    f.write("\n")
os.remove(tmp)
log(f"wrote {DEP}")
