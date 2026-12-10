#!/usr/bin/env python3
"""Agama keeper: price relays and redemption-queue processing.

    python3 scripts/keeper.py [--once] [--interval 300] [--deployment deployments/testnet.json]

Each round:

1. tkUSD: checks Tenka's last fund NAV is under 14 days old (else alerts and
   stops relaying, so the vault freezes at max_age; `--allow-stale-nav` on
   the testnet staging deployment, whose NAV is not updated), then reads
   Tenka's Master Vault `convertToAssets(1e6)` on Ethereum
   (the per-share price, not the Tenka Oracle's fund-admin NAV) and pushes
   it to the `TKUSD` feed when it changed or when the last push is older
   than `--refresh`.
2. Queue: if redemptions are pending, simulates `process_redeems` and sends
   it when at least one request can be processed.
3. Health: simulates `total_assets`; a failure (stale price, missing feed)
   is reported as an alert.
4. Storage: once a day, extends every contract instance's TTL (reads do not
   extend it on-chain; an archived instance costs a restore before use).

A move larger than the feed's deviation bound halts the feed on-chain (the
vault freezes, claims still pay) until the owner pauses, books any write-off,
sets the price with `force_price` and unpauses. The keeper alerts on it.

Signers (stellar-cli keys): `--reporter` pushes prices, `--caller` processes
the queue (any funded account: `process_redeems` is permissionless).
"""

import argparse
import json
import subprocess
import sys
import time
import urllib.request

ONE = 10_000_000
BPS = 10_000
MAINNET_RPC = "https://mainnet.sorobanrpc.com"
MAINNET_PASSPHRASE = "Public Global Stellar Network ; September 2015"
SEPOLIA_RPC = "https://ethereum-sepolia-rpc.publicnode.com"
TENKA_MASTER_VAULT = "0x1EF979B3b1fFA92b86Ea10125a70462C4380eDab"
TENKA_ORACLE = "0xba503703F84d9f55402e3F83Cd814288032d17B0"
SEL_LOG_COUNT = "ef910ab9"  # logCount(address)
SEL_WEEKLY_NAV = "aa3ed882"  # weeklyFundNav(address,uint256)
NAV_MAX_AGE = 14 * 86_400  # Tenka treats a NAV as stale after one missed week
TKUSD = '{"Other":"TKUSD"}'


def log(level, msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)


def sh(args):
    for attempt in range(4):
        p = subprocess.run(args, capture_output=True, text=True)
        if p.returncode == 0:
            return p.stdout.strip()
        err = p.stderr.strip()
        if not any(s in err for s in ("timeout", "Timeout", "502", "503", "connection", "TRY_AGAIN")):
            raise RuntimeError(err or "failed")
        time.sleep(4 * (attempt + 1))
    raise RuntimeError(err)


class Keeper:
    def __init__(self, a):
        d = json.load(open(a.deployment))
        self.net = d["network"]
        self.c = d["contracts"]
        self.reporter_key = a.reporter
        self.reporter = sh(["stellar", "keys", "address", a.reporter])
        self.caller = a.caller
        self.refresh = a.refresh
        self.last_ttl = 0.0
        self.allow_stale_nav = a.allow_stale_nav

    def call(self, source, contract, fn, *args, send=True):
        cmd = ["stellar", "contract", "invoke", "--quiet", "--network", self.net, "--source", source,
               "--id", contract]
        if not send:
            cmd += ["--send", "no"]
        out = sh(cmd + ["--", fn, *[str(x) for x in args]])
        try:
            return json.loads(out) if out else None
        except json.JSONDecodeError:
            return out

    def view(self, contract, fn, *args):
        return self.call(self.caller, contract, fn, *args, send=False)

    def push(self, feed, name, price, ts):
        if self.view(self.c["oracle"], "is_halted", "--asset", feed):
            log("ALERT", f"{name}: feed halted, vault frozen; owner must pause, book any write-off, "
                         "force_price, unpause")
            return
        last = self.view(self.c["oracle"], "lastprice", "--asset", feed)
        if last:
            lp, lt = int(last["price"]), int(last["timestamp"])
            if ts <= lt:
                return
            if lp == price and time.time() - lt < self.refresh:
                return
        else:
            log("ALERT", f"{name}: feed has no price yet; the owner opens it with force_price")
            return
        try:
            self.call(self.reporter_key, self.c["oracle"], "set_price", "--reporter", self.reporter,
                      "--asset", feed, "--price", price, "--timestamp", ts)
        except Exception as err:
            if "#4009" in str(err):
                log("ALERT", f"{name}: feed is halted; the vault is frozen until the owner "
                             "confirms a price with force_price")
                return
            raise
        # A move past the window bound halts the feed (the vault freezes) instead
        # of being refused, so the push succeeds either way: check.
        if self.view(self.c["oracle"], "is_halted", "--asset", feed):
            log("ALERT", f"{name}: {price / ONE:.7f} moved past the bound; feed halted, vault "
                         "frozen; owner must pause, book any write-off, force_price, unpause")
            return
        log("INFO", f"{name}: pushed {price / ONE:.7f} @ {ts}")

    def eth_call(self, to, data):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_call",
                           "params": [{"to": to, "data": data}, "latest"]}).encode()
        req = urllib.request.Request(SEPOLIA_RPC, body, {"Content-Type": "application/json"})
        res = json.load(urllib.request.urlopen(req, timeout=20))
        if "result" not in res:
            raise RuntimeError(f"eth_call {to}: {res.get('error')}")
        return res["result"]

    def nav_age(self):
        """Seconds since Tenka's last fund NAV update for the Master Vault."""
        mv = TENKA_MASTER_VAULT[2:].lower().rjust(64, "0")
        n = int(self.eth_call(TENKA_ORACLE, "0x" + SEL_LOG_COUNT + mv), 16)
        if n == 0:
            return None
        out = self.eth_call(TENKA_ORACLE, "0x" + SEL_WEEKLY_NAV + mv + (n - 1).to_bytes(32, "big").hex())
        return int(time.time()) - int(out[2 + 64:2 + 128], 16)

    def tenka(self):
        # The on-chain timestamp is the relay's, so max_age alone cannot see a
        # NAV Tenka stopped updating: refuse to relay past Tenka's own staleness.
        age = self.nav_age()
        if age is None or age > NAV_MAX_AGE:
            msg = f"tkUSD: Tenka's last fund NAV is {'missing' if age is None else f'{age // 86400} days old'}"
            if not self.allow_stale_nav:
                log("ALERT", msg + "; not relaying (the vault freezes once the feed passes max_age)")
                return
            log("WARN", msg + "; relaying anyway (--allow-stale-nav)")
        data = "0x07a2d13a" + (1_000_000).to_bytes(32, "big").hex()
        price = int(self.eth_call(TENKA_MASTER_VAULT, data), 16) * 10  # AUSD 6 dp -> 7 dp
        self.push(TKUSD, "tkUSD", price, int(time.time()) - 5)

    def queue(self):
        pending = int(self.view(self.c["vault"], "pending_shares"))
        if pending == 0:
            return
        n = int(self.call(self.caller, self.c["vault"], "process_redeems", "--max", 20, send=False))
        if n == 0:
            head, tail = self.view(self.c["vault"], "queue_bounds")
            log("INFO", f"queue: {pending} shares pending in {tail - head} requests, waiting for liquidity")
            return
        n = int(self.call(self.caller, self.c["vault"], "process_redeems", "--max", 20))
        log("INFO", f"queue: processed {n} requests")

    def health(self):
        try:
            ta = int(self.view(self.c["vault"], "total_assets"))
            liquid = int(self.view(self.c["vault"], "liquid_assets"))
            log("INFO", f"vault: total {ta / ONE:,.2f} USDC, liquid {liquid / ONE:,.2f}")
        except RuntimeError as e:
            log("ALERT", f"vault valuation failing: {e}")

    def ttl(self):
        if time.time() - self.last_ttl < 86_400:
            return
        for name, cid in self.c.items():
            sh(["stellar", "contract", "extend", "--network", self.net, "--source", self.caller,
                "--id", cid, "--ledgers-to-extend", "1036800", "--ttl-ledger-only"])
            log("INFO", f"ttl: extended {name} instance by 60 days")
        self.last_ttl = time.time()

    def round(self):
        for step in (self.tenka, self.queue, self.health, self.ttl):
            try:
                step()
            except Exception as e:  # keep the loop alive, report the step
                log("ALERT", f"{step.__name__}: {e}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--deployment", default="deployments/testnet.json")
    ap.add_argument("--reporter", default="agv-reporter")
    ap.add_argument("--caller", default="agv-curator")
    ap.add_argument("--refresh", type=int, default=6 * 3600,
                    help="re-push an unchanged price after this many seconds")
    ap.add_argument("--interval", type=int, default=300)
    ap.add_argument("--once", action="store_true")
    ap.add_argument("--allow-stale-nav", action="store_true",
                    help="relay even when Tenka's fund NAV is older than 14 days (testnet staging)")
    a = ap.parse_args()
    k = Keeper(a)
    while True:
        k.round()
        if a.once:
            return 0
        time.sleep(a.interval)


if __name__ == "__main__":
    sys.exit(main())
