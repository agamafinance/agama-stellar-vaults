#!/usr/bin/env python3
"""Hands every retired contract still owned by the deployer to the owner multisig.

    python3 scripts/handover_retired.py [--deployment deployments/testnet-app.json] [--dry-run]

A retired vault keeps its holders' USDC until they exit: under a single hot deployer key, that key could pause
it, swap its engine or re-point its adapter's bridge. Each contract is offered to the multisig
(`transfer_ownership` by the deployer) and accepted with two of its signers (`accept_ownership`), as
redeploy-app.py does for the live set. Contracts without an owner (Soroswap pairs) or already handed over are
skipped; a rerun picks up where it stopped.
"""
import argparse
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import stellar_ms  # noqa: E402

NET = "testnet"
DEPLOYER = "agama"
MS, MS_SIGN = "agv-owner", ["agv-ms1", "agv-ms2"]


def sh(args, timeout=180):
    p = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
    if p.returncode:
        raise RuntimeError((p.stderr.strip() or p.stdout.strip() or "failed").splitlines()[-1][:200])
    return p.stdout.strip()


def owner(cid):
    try:
        return sh(["stellar", "contract", "invoke", "--network", NET, "--source", DEPLOYER, "--id", cid,
                   "--send=no", "--", "get_owner"]).strip('"')
    except RuntimeError:
        return None  # no Ownable interface


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--deployment", default="deployments/testnet-app.json")
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    ms = sh(["stellar", "keys", "address", MS])
    if d.get("owner") != ms:
        sys.exit(f"the deployment's owner is not {MS}")
    me = sh(["stellar", "keys", "address", DEPLOYER])
    done = skipped = 0
    for name, cid in d.get("retired", {}).items():
        o = owner(cid)
        if o != me:
            skipped += 1
            print(f"skip   {name}: owner {o or 'none'}", flush=True)
            continue
        if a.dry_run:
            print(f"would  {name} {cid}", flush=True)
            continue
        ledger = int(json.loads(sh(["stellar", "ledger", "latest", "--network", NET, "--output", "json"]))
                     ["sequence"])
        sh(["stellar", "contract", "invoke", "--network", NET, "--source", DEPLOYER, "--id", cid, "--",
            "transfer_ownership", "--new_owner", ms, "--live_until_ledger", str(ledger + 2000)])
        res = stellar_ms.invoke(MS, MS_SIGN, cid, ["accept_ownership"])
        if owner(cid) != ms:
            sys.exit(f"{name}: owner is not the multisig after accept ({res})")
        done += 1
        print(f"handed {name} to the multisig ({res})", flush=True)
    print(f"{done} handed over, {skipped} skipped")


if __name__ == "__main__":
    main()
