#!/usr/bin/env python3
"""Move a live deployment to 100% Tenka through CCTP.

TESTNET ONLY as written: the old positions are closed by the operator paying
their oracle value from its own USDC. On mainnet a redemption is booked only
after Tenka redeemed and the USDC came back through CCTP.

  python3 scripts/migrate-tenka-only.py [deployments/testnet-app.json]

1. Deploy a new private-credit adapter (CCTP dispatch) and point its bridge at
   the Agama account on Ethereum Sepolia.
2. Unwind the old Tenka adapter and the Etherfuse adapter back into the vault,
   remove both from the engine.
3. Register the new adapter with a 100% cap, reserve floor 0.
4. Allocate all the vault's free cash to it and dispatch: the adapter burns the
   USDC through CCTP to Sepolia.

Roles (Stellar CLI identities): agama = owner, agv-curator, agv-operator.
The deployment file is updated in place (old adapters kept under "retired").
"""
import json
import subprocess
import sys

DEP = sys.argv[1] if len(sys.argv) > 1 else "deployments/testnet-app.json"
NET = "testnet"
W = "target/wasm32v1-none/release"
CCTP_MESSENGER = "CDNG7HXAPBWICI2E3AUBP3YZWZELJLYSB6F5CC7WLDTLTHVM74SLRTHP"
SEPOLIA_DOMAIN = 0
AGAMA_SEPOLIA = "0x4Ae5478e01cb01eb26C14c7011F283A13e6631Be"  # Agama account receiving on Ethereum
ONE = 10_000_000

d = json.load(open(DEP))
C = d["contracts"]
VAULT, ENGINE, ORACLE = C["vault"], C["allocationEngine"], C["oracle"]
OLD_TENKA, BONDS = C["privateCreditAdapter"], C.get("etherfuseAdapter")
USDC, OWNER, OPERATOR = d["usdc"], d["owner"], d["operator"]


def sh(args):
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"FAILED {' '.join(args[:8])}...\n{r.stderr[-1500:]}")
    return r.stdout.strip()


def invoke(src, cid, fn, *args, send=True):
    cmd = ["stellar", "contract", "invoke", "--quiet", "--network", NET, "--source", src, "--id", cid]
    if not send:
        cmd.append("--send=no")
    return sh(cmd + ["--", fn, *[str(a) for a in args]])


def view(cid, fn, *args):
    out = invoke("agama", cid, fn, *args, send=False)
    try:
        return json.loads(out)
    except json.JSONDecodeError:
        return out


def num(v):
    return int(json.loads(v) if isinstance(v, str) else v)


def log(m):
    print(m, flush=True)


adapters = view(ENGINE, "adapters")
log(f"engine adapters: {adapters}")
assert num(view(VAULT, "pending_shares")) == 0, "queue must be empty"

# ---------------------------------------------------------------- 1. new adapter
cfg = view(OLD_TENKA, "config")
new_cfg = json.dumps({k: cfg[k] for k in ("engine", "asset", "operator", "oracle", "feed", "unit_decimals", "max_age", "max_slippage_bps")})
NEW = sh(["stellar", "contract", "deploy", "--quiet", "--network", NET, "--source", "agama",
          "--wasm", f"{W}/agama_private_credit_adapter.wasm", "--", "--owner", OWNER, "--config", new_cfg])
log(f"new Tenka adapter {NEW}")
recipient = "0" * 24 + AGAMA_SEPOLIA[2:].lower()
# Circle attests every Stellar burn at standard finality (2000) and charges no
# fee on it, so in_transit is exactly what arrives.
bridge = {"token_messenger": CCTP_MESSENGER, "domain": SEPOLIA_DOMAIN, "mint_recipient": recipient,
          "max_fee_bps": 0, "min_finality": 2000}
invoke("agama", NEW, "set_bridge", "--bridge", json.dumps(bridge))
log(f"bridge: {view(NEW, 'bridge')}")

# ---------------------------------------------------------------- 2. unwind old adapters
if OLD_TENKA in adapters:
    units = num(view(OLD_TENKA, "units"))
    transit = num(view(OLD_TENKA, "in_transit"))
    if units:
        price = int(view(ORACLE, "lastprice", "--asset", json.dumps(cfg["feed"]))["price"])
        usdc = units * price * 10 // ONE  # 6 dp units -> 7 dp USDC
        invoke("agv-operator", OLD_TENKA, "settle_redemption", "--units", units, "--usdc", usdc)
        log(f"old Tenka: redeemed {units / 1e6:.2f} tkUSD for {usdc / ONE:.2f} USDC")
    if transit:
        invoke("agv-operator", OLD_TENKA, "cancel_transit", "--amount", transit)
    idle = num(view(OLD_TENKA, "available"))
    if idle:
        invoke("agv-curator", ENGINE, "deallocate", "--adapter", OLD_TENKA, "--amount", idle)
    invoke("agama", ENGINE, "remove_adapter", "--adapter", OLD_TENKA)
    log("old Tenka adapter removed")

if BONDS and BONDS in adapters:
    # Only the bonds' own value: total_value also counts idle USDC and USDC in
    # transit, which are settled separately below.
    held = num(view(BONDS, "bonds"))
    if held:
        invoke("agv-operator", BONDS, "dispatch_bonds", "--bonds", held)
    selling = num(view(BONDS, "bonds_in_transit"))
    if selling:
        bcfg = view(BONDS, "config")
        price = int(view(ORACLE, "lastprice", "--asset", json.dumps(bcfg["feed"]))["price"])
        value = selling * price // ONE
        invoke("agv-operator", BONDS, "settle_sale", "--bonds", selling, "--usdc", value)
        log(f"Etherfuse: sold {selling / ONE:.2f} CETES for {value / ONE:.2f} USDC")
    t = num(view(BONDS, "usdc_in_transit"))
    if t:
        invoke("agv-operator", BONDS, "cancel_transit", "--usdc", t)
    idle = num(view(BONDS, "available"))
    if idle:
        invoke("agv-curator", ENGINE, "deallocate", "--adapter", BONDS, "--amount", idle)
    invoke("agama", ENGINE, "remove_adapter", "--adapter", BONDS)
    log("Etherfuse adapter removed")

# ---------------------------------------------------------------- 3. 100% Tenka
invoke("agama", ENGINE, "register_adapter", "--adapter", NEW, "--originator", "TENKA",
       "--jurisdiction", "LU", "--cap_bps", 10000)
invoke("agama", ENGINE, "set_originator_cap", "--originator", "TENKA", "--cap_bps", 10000)
invoke("agama", ENGINE, "set_jurisdiction_cap", "--jurisdiction", "LU", "--cap_bps", 10000)
invoke("agama", ENGINE, "set_reserve_floor", "--bps", 0)
log(f"engine adapters now {view(ENGINE, 'adapters')}, reserve floor {view(ENGINE, 'reserve_floor_bps')} bps")

C["privateCreditAdapter"] = NEW
C.pop("etherfuseAdapter", None)
d.setdefault("retired", {})["privateCreditAdapter"] = OLD_TENKA
if BONDS:
    d["retired"]["etherfuseAdapter"] = BONDS
d["tenkaBridge"] = {"cctpTokenMessenger": CCTP_MESSENGER, "domain": SEPOLIA_DOMAIN, "recipient": AGAMA_SEPOLIA}
json.dump(d, open(DEP, "w"), indent=2)
open(DEP, "a").write("\n")

# ---------------------------------------------------------------- 4. allocate and bridge
liquid = num(view(VAULT, "liquid_assets"))
amount = liquid - liquid % 10
invoke("agv-curator", ENGINE, "allocate", "--adapter", NEW, "--amount", amount)
log(f"allocated {amount / ONE:.2f} USDC (100%) to Tenka")
invoke("agv-operator", NEW, "dispatch", "--amount", amount)
log(f"dispatched: {amount / ONE:.2f} USDC burned through CCTP to {AGAMA_SEPOLIA} on Sepolia")
log(f"total_assets {num(view(VAULT, 'total_assets')) / ONE:.2f}, liquid {num(view(VAULT, 'liquid_assets')) / ONE:.2f}, "
    f"Tenka in transit {num(view(NEW, 'in_transit')) / ONE:.2f}")
