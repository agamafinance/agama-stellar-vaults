#!/usr/bin/env python3
"""Clean redeploy of the app's testnet system on the current contracts.

    python3 scripts/redeploy-app.py [deployments/testnet-app.json]

1. Deploys vault, engine, oracle (TKUSD feed) and the Tenka adapter with
   `deploy-testnet.sh`: 100% Tenka, reserve floor 0, dispatch burns USDC
   through CCTP to the Agama account on Ethereum Sepolia.
2. The owner opens the TKUSD feed at Tenka's live share price
   (`MasterVault.convertToAssets(1e6)` on Sepolia).
3. The owner seeds the vault (first deposit, never redeemed).
4. Creates the agUSD/USDC Soroswap pool for the new agUSD.
5. Pauses the old vault (no more deposits into retired contracts) and keeps
   its addresses under "retired" in the deployment file, which is rewritten.

Roles (stellar-cli identities): agama = owner, agv-curator, agv-operator,
agv-reporter. The USDC is Circle's testnet USDC.
"""
import json
import os
import subprocess
import sys
import time
import urllib.request

DEP = sys.argv[1] if len(sys.argv) > 1 else "deployments/testnet-app.json"
NET = "testnet"
ONE = 10_000_000
SEED = 100 * ONE
POOL = 500 * ONE  # each side
SEPOLIA_RPC = "https://ethereum-sepolia-rpc.publicnode.com"
TENKA_MASTER_VAULT = None  # read from keeper.py so both stay in sync

old = json.load(open(DEP))
OC = old["contracts"]
USDC = old["usdc"]
ROUTER = old["soroswap"]["router"]
BR = old["tenkaBridge"]


def sh(args, env=None):
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True, env=env)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:8]))}: {r.stderr.strip()[-600:]}")
    return r.stdout.strip()


def addr(key):
    return sh(["stellar", "keys", "address", key])


def invoke(src, cid, fn, *args, send=True):
    for n in range(4):
        try:
            return sh(["stellar", "contract", "invoke", "--quiet", "--network", NET, "--source", src,
                       "--send", "yes" if send else "no", "--id", cid, "--", fn, *args])
        except RuntimeError as e:
            if n == 3 or not send:
                raise
            print(f"  retry {fn}: {str(e)[-160:]}")
            time.sleep(6)


def log(m):
    print(time.strftime("%H:%M:%S"), m, flush=True)


ME = addr("agama")

# ---------------------------------------------------------------- 1. contracts
tmp = DEP + ".new"
env = dict(os.environ, SOURCE="agama", USDC=USDC, CURATOR=addr("agv-curator"),
           OPERATOR=addr("agv-operator"), REPORTER=addr("agv-reporter"), RESERVE_BPS="0", CANCEL_DELAY="12",
           OUT=tmp, CCTP_MESSENGER=BR["cctpTokenMessenger"], CCTP_DOMAIN=str(BR["domain"]),
           CCTP_RECIPIENT=BR["recipient"],
           CCTP_TRANSMITTER=BR.get("messageTransmitter", "CBJ6MTCKKZG73PMDZCJMSFRD7DQEMI4FKDH7CGDSV4W6FHCRBCQAVVJY"))
log("deploying")
print(sh(["./scripts/deploy-testnet.sh"], env=env))
new = json.load(open(tmp))
C = new["contracts"]

# ---------------------------------------------------------------- 2. open the TKUSD feed
src = open("scripts/keeper.py").read()
mv = src.split('TENKA_MASTER_VAULT = "')[1].split('"')[0]
rpc = src.split('SEPOLIA_RPC = "')[1].split('"')[0] if 'SEPOLIA_RPC = "' in src else SEPOLIA_RPC
body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [
    {"to": mv, "data": "0x07a2d13a" + (1_000_000).to_bytes(32, "big").hex()}, "latest"]}).encode()
res = json.load(urllib.request.urlopen(urllib.request.Request(
    rpc, body, {"Content-Type": "application/json"}), timeout=20))
price = int(res["result"], 16) * 10
invoke("agama", C["oracle"], "force_price", "--asset", '{"Other":"TKUSD"}', "--price", price,
       "--timestamp", int(time.time()) - 30)
log(f"TKUSD feed opened at {price / ONE:.7f}")

# ---------------------------------------------------------------- 3. seed
invoke("agama", C["vault"], "deposit", "--assets", SEED, "--receiver", ME, "--from", ME, "--operator", ME)
log(f"seeded {SEED / ONE:.0f} USDC")

# ---------------------------------------------------------------- 4. Soroswap pool
invoke("agama", C["vault"], "deposit", "--assets", POOL, "--receiver", ME, "--from", ME, "--operator", ME)
invoke("agama", ROUTER, "add_liquidity", "--token_a", C["vault"], "--token_b", USDC,
       "--amount_a_desired", POOL, "--amount_b_desired", POOL, "--amount_a_min", POOL * 99 // 100,
       "--amount_b_min", POOL * 99 // 100, "--to", ME, "--deadline", int(time.time()) + 600)
pair = json.loads(invoke("agama", ROUTER, "router_pair_for", "--token_a", C["vault"], "--token_b", USDC,
                         send=False))
log(f"pool {pair}: {POOL / ONE:.0f} agUSD / {POOL / ONE:.0f} USDC")

# ---------------------------------------------------------------- 5. retire the old system
try:
    invoke("agama", OC["vault"], "pause", "--caller", ME)
    log("old vault paused")
except RuntimeError as e:
    log(f"old vault not paused: {str(e)[-200:]}")

retired = dict(old.get("retired", {}))
tag = time.strftime("%Y%m%d%H%M")
retired.update({f"{k}@{tag}": v for k, v in OC.items()})
retired[f"soroswapPair@{tag}"] = old["soroswap"]["pair"]
out = {
    "network": "testnet",
    "usdc": USDC,
    "owner": new["owner"], "curator": new["curator"], "operator": new["operator"],
    "reporter": new["reporter"],
    "contracts": C,
    "soroswap": {"router": ROUTER, "pair": pair},
    "usdcIssuer": old["usdcIssuer"],
    "retired": retired,
    "tenkaBridge": {**BR, "messageTransmitter": "CBJ6MTCKKZG73PMDZCJMSFRD7DQEMI4FKDH7CGDSV4W6FHCRBCQAVVJY"},
}
json.dump(out, open(DEP, "w"), indent=2)
open(DEP, "a").write("\n")
os.remove(tmp)
log(f"wrote {DEP}")
