#!/usr/bin/env python3
"""Subscription leg on the partner's dedicated testnet set: turns the USDC the
private-credit adapter has in transit into fund shares, then books them.

    PARTNER_OPERATOR_KEY=0x... python3 scripts/partner_cycle.py \
        --deployment deployments/testnet-app.json [--state cycle-state.json] [--dry-run]

TESTNET ONLY. On the dedicated set Agama's Ethereum account is KYC'd, holds the
matching engine's OPERATOR and STRATEGIC roles and the oracle's OPERATOR role,
and the payment asset is the partner's mock AUSD (free mint). So one run plays
the whole weekly cycle the partner runs in production:

1. Reads the adapter's `in_transit` USDC (7 dp) and pays the same amount of
   AUSD (6 dp). The CCTP USDC stays on the account: there is no USDC/AUSD pool
   on Sepolia, the swap is simulated with mock AUSD (the partner's instruction).
2. `approve` AUSD to the engine, window to PRE_WINDOW, `postOrder` a funded BID
   at NAV (price 10000) paid by and delivered to Agama's account.
3. Republishes the fund-admin NAV (unchanged) so it is fresh, window to
   SETTLING, `matchOrders(bid, none)`: a primary subscription, the master vault
   mints the shares. Window back to PRE_WINDOW.
4. `confirm_subscription --usdc <paid> --units <shares minted>` on the adapter,
   which checks the fill against its oracle price and loss budget.

Every step is idempotent through the state file: a run that stops half way
resumes at the posted order instead of paying twice. On mainnet the window,
matching and NAV belong to the partner and the AUSD comes from the Uniswap V3
AUSD/USDC pool: this script refuses to run there.
"""
import argparse, json, os, secrets, subprocess, sys, time

NAV_PRICE = 10_000
ZERO = "0x" + "00" * 20
EMPTY_3009 = f"({ZERO},{ZERO},0,0,0,0x{'00' * 32},0x)"
ORDER_T = "(uint8,address,uint256,uint256,uint256,address,address,uint256,bytes32)"
SIGNED_T = f"({ORDER_T},(address,address,uint256,uint256,uint256,bytes32,bytes),address,bytes)"
PRE_WINDOW, SETTLING = 1, 2
POSTED, FILLED = 1, 2


def log(level, msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)


def run(*args):
    p = subprocess.run(list(args), capture_output=True, text=True)
    if p.returncode:
        raise RuntimeError(p.stderr.strip()[-400:])
    return p.stdout.strip()


ORDER_FILLED = run("cast", "keccak",
                   "OrderFilled(address,address,address,bytes32,bytes32,uint256,uint256,uint256)")


def filled_shares(tx, engine, bid_hash):
    """Shares minted for `bid_hash`, read from the match receipt's OrderFilled
    event (bidHash, askHash, assets, shares, price), not from a balance read
    that a lagging RPC node could serve stale."""
    for lg in tx.get("logs", []):
        if lg["address"].lower() == engine.lower() and lg["topics"][0] == ORDER_FILLED:
            w = [lg["data"][2 + 64 * i: 2 + 64 * (i + 1)] for i in range(5)]
            if "0x" + w[0] == bid_hash.lower():
                return int(w[3], 16)
    raise RuntimeError(f"no OrderFilled for {bid_hash[:10]} in {tx['transactionHash']}")


class Cycle:
    def __init__(self, d, key, dry):
        self.p, self.dry, self.key = d["partner"], dry, key
        self.rpc = self.p["rpcs"][0]
        self.me = d["partnerBridge"]["recipient"]
        self.adapter = d["contracts"]["privateCreditAdapter"]
        self.net = d["network"]
        self.nonce = None

    def call(self, to, sig, *args):
        return run("cast", "call", to, sig, *map(str, args), "--rpc-url", self.rpc).split()[0]

    def send(self, to, sig, *args):
        # A load-balanced RPC can estimate gas or hand out a nonce from a node a block behind (the window
        # change just sent is not seen yet): retry a few times, re-reading the nonce on nonce errors.
        for attempt in range(6):
            if self.nonce is None:
                self.nonce = int(run("cast", "nonce", self.me, "--block", "pending", "--rpc-url", self.rpc))
            try:
                tx = json.loads(run("cast", "send", to, sig, *map(str, args), "--rpc-url", self.rpc,
                                    "--private-key", self.key, "--nonce", str(self.nonce), "--json"))
                break
            except RuntimeError as e:
                msg = str(e)
                if attempt == 5 or not any(k in msg for k in ("estimate gas", "nonce", "underpriced")):
                    raise
                if "estimate gas" not in msg:
                    self.nonce = None
                log("WARN", f"eth: {sig.split('(')[0]} retry {attempt + 1}: {msg[-120:]}")
                time.sleep(4)
        self.nonce += 1
        if tx.get("status") not in ("0x1", 1, "1"):
            raise RuntimeError(f"{sig.split('(')[0]} reverted: {tx.get('transactionHash')}")
        log("INFO", f"eth: {sig.split('(')[0]} {tx['transactionHash']}")
        return tx

    def stellar(self, fn, *args, send=True):
        return run("stellar", "contract", "invoke", "--network", self.net, "--source", "agv-operator",
                   "--id", self.adapter, *([] if send else ["--send=no"]), "--", fn, *map(str, args)).strip('"')

    def window(self, target):
        if int(self.call(self.p["matchingEngine"], "engineState()(uint8)")) != target:
            self.send(self.p["matchingEngine"], "setEngineState()")
        for _ in range(10):  # a load-balanced RPC can answer from a node a block behind
            if int(self.call(self.p["matchingEngine"], "engineState()(uint8)")) == target:
                return
            time.sleep(3)
        raise RuntimeError(f"engine did not reach state {target}")

    def publish_nav(self):
        """The fund-admin NAV, unchanged, so the match reads a fresh one. One update per oracle week
        (ErrWeekAlreadyUpdated): skipped when this week already has one."""
        p = self.p
        n = int(self.call(p["oracle"], "logCount(address)(uint256)", p["masterVault"]))
        week = int(self.call(p["oracle"], "getCurrentWeek()(uint64)"))
        if n and int(self.call(p["oracle"], "weeklyFundNav(address,uint256)(uint64,uint256,uint256)",
                               p["masterVault"], n - 1)) == week:
            return
        nav = int(self.call(p["masterVault"], "getFundAdminNav()(uint256)"))
        self.send(p["oracle"], "updateFundNav(address,uint256)", p["masterVault"], nav)

    def order(self, o):
        return (f"(0,{self.p['masterVault']},0,{o['ausd']},{NAV_PRICE},{self.me},{self.me},"
                f"{o['expiry']},{o['salt']})")

    def preflight(self):
        p, me = self.p, self.me
        checks = {
            "KYC": int(self.call(p["registry"], "isKYC(address)(uint256)", me)) > 0,
            "matching OPERATOR": self.call(p["matchingEngine"], "operators(address,bytes32)(bool)", me,
                                           self.call(p["matchingEngine"], "OPERATOR_ROLE()(bytes32)")) == "true",
            "matching STRATEGIC": self.call(p["matchingEngine"], "operators(address,bytes32)(bool)", me,
                                            self.call(p["matchingEngine"], "STRATEGIC_ROLE()(bytes32)")) == "true",
            "oracle OPERATOR": self.call(p["oracle"], "operators(address,bytes32)(bool)", me,
                                         self.call(p["oracle"], "OPERATOR_ROLE()(bytes32)")) == "true",
            "AUSD accepted": self.call(p["matchingEngine"], "paymentTokensAccepted(address)(bool)",
                                       p["asset"]) == "true",
            "asset matches": self.call(p["masterVault"], "asset()(address)").lower() == p["asset"].lower(),
        }
        bad = [k for k, v in checks.items() if not v]
        if bad:
            raise RuntimeError(f"dedicated set not usable: {', '.join(bad)}")
        paused = run("cast", "call", p["registry"], "getProtocolState()(bool,bool)", "--rpc-url", self.rpc).split()
        if "true" in paused:
            raise RuntimeError(f"partner protocol paused or in emergency: {paused}")

    def subscribe(self, st):
        p = self.p
        o = st.get("order")
        if o is None:
            usdc7 = int(self.stellar("in_transit", send=False))
            ausd = usdc7 // 10
            if ausd <= 0:
                log("INFO", "partner: nothing in transit")
                return 0
            have = int(self.call(p["asset"], "balanceOf(address)(uint256)", self.me))
            if have < ausd:
                raise RuntimeError(f"account holds {have / 1e6:,.2f} AUSD, needs {ausd / 1e6:,.2f}: mint more")
            shares = int(self.call(p["masterVault"], "previewDeposit(uint256)(uint256)", ausd))
            log("INFO", f"partner: subscribe {ausd / 1e6:,.6f} AUSD for {usdc7 / 1e7:,.7f} USDC in transit, "
                        f"preview {shares / 1e6:,.6f} shares")
            if self.dry:
                log("INFO", "partner: DRY-RUN, nothing sent")
                return 0
            o = {"usdc7": ausd * 10, "ausd": ausd, "expiry": int(time.time()) + 3600,
                 "salt": "0x" + secrets.token_hex(32), "shares": None, "confirmed": False}
            st["order"] = o
        h = self.call(p["matchingEngine"], f"hashOrder({ORDER_T})(bytes32)", self.order(o))
        o["hash"] = h
        status = int(run("cast", "call", p["matchingEngine"], "postedOrders(bytes32)(address,uint256,uint8,uint256)",
                         h, "--rpc-url", self.rpc).split("\n")[2].split()[0])
        if self.dry:
            log("INFO", f"partner: DRY-RUN, order {h[:10]} status {status}")
            return 0
        signed = f"({self.order(o)},{EMPTY_3009},{ZERO},0x)"
        if status == 0:
            if o["expiry"] < time.time() + 300:
                log("WARN", f"partner: order {h[:10]} never posted and about to expire, starting over")
                st.pop("order")
                return self.subscribe(st)
            self.window(PRE_WINDOW)
            self.send(p["asset"], "approve(address,uint256)", p["matchingEngine"], o["ausd"])
            self.send(p["matchingEngine"], f"postOrder({SIGNED_T},bool)", signed, "true")
            status = POSTED
        if status == POSTED:
            self.publish_nav()
            self.window(SETTLING)
            empty = f"(({'(0,' + ZERO + ',0,0,0,' + ZERO + ',' + ZERO + ',0,0x' + '00' * 32 + ')'},{EMPTY_3009},{ZERO},0x),0)"
            tx = self.send(p["matchingEngine"], f"matchOrders(({SIGNED_T},uint256),({SIGNED_T},uint256))",
                           f"({signed},{o['ausd']})", empty)
            o["shares"] = filled_shares(tx, p["matchingEngine"], h)
            o["fillTx"] = tx["transactionHash"]
            status = FILLED
            self.window(PRE_WINDOW)
        if status != FILLED or not o.get("shares"):
            raise RuntimeError(f"order {h[:10]} status {status}, shares unknown: book it by hand")
        if not o["confirmed"]:
            self.stellar("confirm_subscription", "--usdc", o["usdc7"], "--units", o["shares"], send=False)
            self.stellar("confirm_subscription", "--usdc", o["usdc7"], "--units", o["shares"])
            o["confirmed"] = True
            log("INFO", f"partner: booked {o['shares'] / 1e6:,.6f} units for {o['usdc7'] / 1e7:,.7f} USDC")
        st.setdefault("done", []).append(st.pop("order"))
        st["done"] = st["done"][-100:]
        return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--state")
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    if d["network"] != "testnet" or not d["partner"].get("dedicatedSet"):
        log("ALERT", "partner_cycle runs on the testnet dedicated set only")
        return 1
    key = os.environ.get("PARTNER_OPERATOR_KEY")
    if not key and not a.dry_run:
        log("ALERT", "PARTNER_OPERATOR_KEY not set; nothing subscribed")
        return 1
    st = {}
    if a.state and os.path.exists(a.state):
        st = json.load(open(a.state))
    c = Cycle(d, key, a.dry_run)
    try:
        c.preflight()
        return c.subscribe(st)
    except RuntimeError as e:
        log("ALERT", f"partner: {e}")
        return 1
    finally:
        if a.state and not a.dry_run:
            json.dump(st, open(a.state, "w"), indent=1)


if __name__ == "__main__":
    sys.exit(main())
