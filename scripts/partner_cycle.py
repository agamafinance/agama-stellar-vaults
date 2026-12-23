#!/usr/bin/env python3
"""Ethereum legs of the private-credit adapter, both ways: turns the USDC
the private-credit adapter has in transit into fund shares and books them, and
sells shares back when the vault's pending redemptions need USDC.

    PARTNER_OPERATOR_KEY=0x... TREASURY_BOT_KEY=0x... python3 scripts/partner_cycle.py \
        --deployment deployments/testnet-app.json [--state cycle-state.json] \
        [--keeper-state keeper-state.json] [--dry-run]

Custody: everything on Ethereum (the USDC CCTP mints, the AUSD, the fund's shares)
sits in the treasury Safe (`treasury.safe`, owners' multisig). The bot
(TREASURY_BOT_KEY) holds nothing: it acts on the Safe through Zodiac Roles, which
only lets it approve the router/engine/CCTP, swap USDC <-> AUSD back to the Safe
with a minimum output, post orders at NAV for the Safe, and burn USDC to the
Agama adapter on Stellar (evm/src/TreasuryPolicy.sol).

On testnet, on the dedicated set Agama's Ethereum account (PARTNER_OPERATOR_KEY)
holds the matching engine's OPERATOR and STRATEGIC roles and the oracle's
OPERATOR role, so one run also plays the partner's side of the weekly cycle
(fund NAV, window, matching). USDC <-> AUSD goes through a Uniswap V3 pool
(`partner.swap`: on Sepolia a USDC / mock AUSD pool Agama seeded, fee 100, like
the mainnet pool).

Subscription (adapter `in_transit` > 0, the CCTP USDC has landed):
  swap USDC -> AUSD, funded BID at NAV (price 10000), fresh NAV, SETTLING,
  `matchOrders(bid, none)`, PRE_WINDOW, `confirm_subscription --usdc --units --order`
  with the shares read from `OrderFilled`.

Redemption (the keeper's exit plan, `exit_plan` in --keeper-state, misses USDC once the pending deposits, the
vault's free USDC and the adapter's are counted):
  units to cover what is missing (plus a margin for fees), funded ASK at NAV,
  `matchOrders(none, ask)`, swap AUSD -> USDC, `depositForBurn` to Stellar with
  the adapter as `mintRecipient` and `destinationCaller` (fast finality), wait
  for Circle's attestation, `receive_redemption --units`. The keeper then
  deallocates the USDC to the vault for the next settlement.
  A plan is used once, and the requests it covered are remembered (`unwound`):
  the same requests never have shares sold for them twice.

Each leg is a resumable state machine in the state file: a run that stops half
way picks up at the step it reached instead of paying twice. On mainnet the
window, the matching and the NAV belong to the partner: PARTNER_OPERATOR_KEY is
refused there, and the cycle posts Agama's orders and waits for them to be filled.
"""
import argparse, base64, hashlib, json, os, re, secrets, subprocess, sys, time, urllib.error, urllib.request
from decimal import Decimal, ROUND_CEILING

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import activity  # noqa: E402  (Soroban RPC getEvents and ScVal decoding)
from alert import redact  # noqa: E402  (RPC URLs carry provider keys)

NAV_PRICE = 10_000
ZERO = "0x" + "00" * 20
EMPTY_3009 = f"({ZERO},{ZERO},0,0,0,0x{'00' * 32},0x)"
ORDER_T = "(uint8,address,uint256,uint256,uint256,address,address,uint256,bytes32)"
SIGNED_T = f"({ORDER_T},(address,address,uint256,uint256,uint256,bytes32,bytes),address,bytes)"
PRE_WINDOW, SETTLING = 1, 2
POSTED, FILLED = 1, 2
BID, ASK = 0, 1


def log(level, msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)


class Coded(RuntimeError):
    """A failure with its own alert code (scripts/alert.py) instead of the leg's."""

    def __init__(self, code, msg):
        super().__init__(msg)
        self.code = code


# Zodiac Roles v2 Status
ROLES_STATUS = {1: "delegatecall not allowed", 2: "target not allowed", 3: "function not allowed",
                4: "sending ETH not allowed", 5: "no Or branch matched", 6: "a Nor branch matched",
                7: "parameter not allowed", 8: "amount under the policy's minimum",
                9: "amount above the policy's maximum", 10: "parameter not a match",
                11: "not every array element passes", 12: "no array element passes",
                13: "parameter not a subset of allowed", 14: "bitmask overflow", 15: "bitmask not allowed",
                16: "custom condition refused", 17: "allowance exceeded", 18: "call allowance exceeded",
                19: "ETH allowance exceeded"}


def run(*args, timeout=300):
    try:
        p = subprocess.run(list(args), capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"{args[0]} {args[1] if len(args) > 1 else ''} timed out after {timeout} s")
    if p.returncode:
        err = redact(p.stderr.strip() or p.stdout.strip() or f"{args[0]} exited {p.returncode}")[-400:]
        # Zodiac Roles refusal: ConditionViolation(uint8 status, bytes32 info)
        m = re.search(r"0x(?:0x)?d0a9bf58([0-9a-fA-F]{64})", err.replace("data: ", ""))
        if m:
            st = int(m.group(1), 16)
            err = f"refused by the Roles policy: {ROLES_STATUS.get(st, f'status {st}')} (Roles status {st})"
        raise RuntimeError(err)
    return p.stdout.strip()


TRANSFER = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"  # Transfer(address,address,uint256)
STELLAR_DOMAIN = 27
SLIPPAGE_BPS = 10  # minimum swap output: 0.1% under 1:1
DAY = 86_400
# The Roles allowances are kept per direction (evm/src/TreasuryPolicy.sol): money into the fund, money out of it.
IN, OUT = "in", "out"
LEGS = {IN: ("swapIn", "bid"), OUT: ("ask", "swapOut", "burn")}
SPENT = {IN: "spent", OUT: "spentOut"}  # local record of what each side sent in the last 24 h
MIN_ORDER = 1_000_000  # 1 USDC (6 dp): smaller orders wait for the daily limit to refill
DEPTH_STEP = 100_000_000  # 100 USDC / AUSD (6 dp): a swap the pool cannot take in full is cut to these steps
REDEEM_MARGIN_BPS = 30  # extra units sold so swap and CCTP fees still cover the shortfall
PLAN_MAX_AGE = 3600  # an exit plan older than this is not acted on (the keeper round is every 15 min)
TOPUP_AFTER = 3600  # requests already covered get more only after this: their USDC has had time to show everywhere
IRIS = {"testnet": "https://iris-api-sandbox.circle.com", "mainnet": "https://iris-api.circle.com"}
TOKEN_MESSENGER = {"testnet": "0x8FE6B999Dc680CCFDD5Bf7EB0974218be2542DAA",
                   "mainnet": "0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d"}  # CCTP V2 TokenMessengerV2
USDC_ETH = {"testnet": "0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238",
            "mainnet": "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"}
# How long a posted order stays valid: minutes when Agama matches it itself (testnet), past the partner's
# weekly window when the partner does (mainnet).
ORDER_TTL = {True: 3600, False: 8 * 86_400}
LOG_CHUNK = 5_000  # blocks per eth_getLogs request (public RPCs cap the range)
SOROBAN_RPC = activity.RPC  # Soroban RPC per network: the adapter's events say what already landed


def get(url):
    req = urllib.request.Request(url, headers={"User-Agent": "agama-keeper"})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return {}
        raise


def contract_bytes32(strkey):
    """A Soroban contract id (C...) as the 32 bytes CCTP names it by."""
    raw = base64.b32decode(strkey)
    if raw[0] != 2 << 3 or len(raw) != 35:  # strkey version byte of a contract id ('C')
        raise RuntimeError(f"not a contract id: {strkey}")
    return "0x" + raw[1:33].hex()


def transferred(tx, token, to):
    """Amount of `token` sent to `to` in a receipt, from its Transfer events."""
    total = 0
    for lg in tx.get("logs", []):
        if (lg["address"].lower() == token.lower() and lg["topics"][0] == TRANSFER
                and lg["topics"][2][-40:].lower() == to[2:].lower()):
            total += int(lg["data"], 16)
    return total


ORDER_FILLED = "0x1ad39aa31a0d4d85b07db35a837c5ef2a5ca01c53ebd605bf97d5b232fa4079e"  # OrderFilled(address,address,address,bytes32,bytes32,uint256,uint256,uint256)


def filled(tx, engine, order_hash, side):
    """(assets, shares) filled for `order_hash` as the bid (side 0) or the ask
    (side 1), read from the match receipt's OrderFilled event (bidHash, askHash,
    assets, shares, price), not from a balance a lagging RPC node could serve stale."""
    for lg in tx.get("logs", []):
        if lg["address"].lower() == engine.lower() and lg["topics"][0] == ORDER_FILLED:
            w = [lg["data"][2 + 64 * i: 2 + 64 * (i + 1)] for i in range(5)]
            if "0x" + w[side] == order_hash.lower():
                return int(w[2], 16), int(w[3], 16)
    raise RuntimeError(f"no OrderFilled for {order_hash[:10]} in {tx['transactionHash']}")


def fill_sum(logs, order_hash, side):
    """(assets, shares, last tx) over every OrderFilled log naming `order_hash` on `side`; tx None if none."""
    assets = shares = 0
    tx = None
    for lg in logs:
        if lg["topics"][0] != ORDER_FILLED:
            continue
        w = [lg["data"][2 + 64 * i: 2 + 64 * (i + 1)] for i in range(5)]
        if "0x" + w[side] == order_hash.lower():
            assets, shares, tx = assets + int(w[2], 16), shares + int(w[3], 16), lg["transactionHash"]
    return assets, shares, tx


class Cycle:
    def __init__(self, d, partner_key, bot_key, dry, redeem_all=False, plan=None):
        self.redeem_all = redeem_all
        self.plan = plan  # the keeper's exit plan (scripts/epochs.py)
        self.d, self.p, self.dry = d, d["partner"], dry
        self.rpc = self.p["rpcs"][0]
        t = d["treasury"]
        # The treasury Safe holds everything on Ethereum: the USDC CCTP mints, the AUSD, the fund's shares.
        # The bot holds nothing and acts on the Safe only through Zodiac Roles, within the role's scopes.
        self.me, self.roles, self.role_key = t["safe"], t["roles"], t["roleKey"]
        if d["partnerBridge"]["recipient"].lower() != self.me.lower():
            raise SystemExit("partnerBridge.recipient must be the treasury Safe")
        # Testnet only: the partner's side (fund NAV, matching window, matching) is played by Agama's account,
        # which holds those roles on the dedicated set. On mainnet the partner runs it.
        self.keys = {"partner": partner_key, "bot": bot_key}
        # Without the partner key, the partner opens the window and matches (mainnet): Agama posts its order,
        # then each run checks whether it was filled and finds the fill in the engine's logs.
        self.partner_side = bool(partner_key)
        self.ttl = ORDER_TTL[self.partner_side]
        self.addr = {k: run("cast", "wallet", "address", "--private-key", v) if v else None
                     for k, v in self.keys.items()}
        if self.addr["bot"] and self.addr["bot"].lower() != t["bot"].lower():
            raise SystemExit("TREASURY_BOT_KEY is not the treasury's bot")
        self.c = d["contracts"]
        self.adapter = self.c["privateCreditAdapter"]
        self.net = d["network"]
        self.usdc = USDC_ETH[self.net]
        self.nonce = {}
        # The Roles policy caps each approve and each day's orders, swaps and burns (docs/TREASURY.md): an
        # order past a cap is refused, again every round. Orders stay 1% under the smallest cap (room for the
        # AUSD/USDC rate and the fund's price), and all legs share one 24 h budget, exits served first.
        pol = t.get("policy") or {}
        caps = [int(pol[k]) for k in ("orderPerDay", "approveMax", "swapPerDay", "burnPerDay") if pol.get(k)]
        self.cap = min(caps) * 99 // 100 if caps else None
        self.save = lambda: None  # main() sets it: the state is written after every on-chain step

    # ------------------------------------------------------------ daily budget

    def budget(self, st, now=None, side=IN):
        """USDC (6 dp) the policy still allows in one direction: what is left of the Roles allowances that side's
        legs use (read on chain, 99% of it), and at most the cap minus what this side sent in the last 24 h. The
        policy keeps one allowance per direction, so subscriptions never use up what an exit needs. None without
        caps."""
        if self.cap is None:
            return None
        now = now or time.time()
        k = SPENT[side]
        st[k] = [x for x in st.get(k, []) if now - x[0] < DAY]
        local = max(self.cap - sum(x[1] for x in st[k]), 0)
        left, self.next_refill = local, None  # None: the local record binds, refill_in reads it
        chain = self.allowance_left(LEGS[side], now)
        if chain is not None and chain[0] * 99 // 100 < local:  # the on-chain allowance binds
            left, self.next_refill = chain[0] * 99 // 100, chain[1]
        return left

    def allowance_left(self, legs, now):
        """(smallest balance, its next refill time) of the role's allowances, with Roles v2's refill applied;
        None if they cannot be read (the local budget then applies alone)."""
        key = self.d["treasury"].get("roleKey")
        if not key or not hasattr(self, "roles"):
            return None
        best = None
        try:
            for leg in legs:
                k = run("cast", "keccak", key + leg.encode().hex())
                out = run("cast", "call", self.roles, "allowances(bytes32)(uint128,uint128,uint64,uint128,uint64)",
                          k, "--rpc-url", self.rpc).splitlines()
                refill, max_refill, period, balance, ts = (int(x.split()[0]) for x in out)
                if period and now >= ts + period:
                    n = int(now - ts) // period
                    balance, ts = min(balance + refill * n, max_refill), ts + n * period
                nxt = ts + period if period else 0
                if best is None or balance < best[0]:
                    best = (balance, nxt)
        except (RuntimeError, ValueError) as e:
            log("WARN", f"partner: Roles allowances unreadable ({str(e)[:100]}); local daily budget only")
            return None
        return best

    def spend(self, st, usdc6, side=IN):
        t = int(time.time())
        st.setdefault(SPENT[side], []).append([t, int(usdc6)])
        return t

    def refill_in(self, st, side=IN):
        """Seconds until more can be sent: the on-chain refill when the allowance is what binds, else the oldest
        local spend leaving the 24 h window."""
        if getattr(self, "next_refill", None):
            return max(int(self.next_refill - time.time()), 0)
        k = SPENT[side]
        return int(min(x[0] for x in st[k]) + DAY - time.time()) if st.get(k) else 0

    # ------------------------------------------------------------ plumbing

    def call(self, to, sig, *args):
        return run("cast", "call", to, sig, *map(str, args), "--rpc-url", self.rpc).split()[0]

    def send(self, to, sig, *args, via="partner", rec=None, key=None):
        """Sends as the partner's account, or as the bot through Roles (`via="treasury"`): the call is then
        executed by the Safe, and Roles refuses it unless the role's scopes allow it."""
        if via == "treasury":
            data = run("cast", "calldata", sig, *map(str, args))
            tx = self._send("bot", self.roles, "execTransactionWithRole(address,uint256,bytes,uint8,bytes32,bool)",
                            to, 0, data, 0, self.role_key, "true", rec=rec, key=key)
        else:
            tx = self._send("partner", to, sig, *args, rec=rec, key=key)
        log("INFO", f"eth: {sig.split('(')[0]}{' (Safe, via Roles)' if via == 'treasury' else ''} "
                    f"{tx['transactionHash']}")
        return tx

    def receipt(self, h):
        """Waits for a sent transaction's receipt (a dropped one times out: next run, or by hand)."""
        return json.loads(run("cast", "receipt", h, "--json", "--rpc-url", self.rpc, timeout=600))

    def _send(self, who, to, sig, *args, rec=None, key=None):
        """Broadcasts, then waits for the receipt. With `rec`/`key`, the hash is written to the state before
        waiting: a run killed in between resumes on that receipt instead of sending the step a second time."""
        if rec is not None and rec.get(key):
            log("INFO", f"eth: {sig.split('(')[0]} already sent ({rec[key][:10]}), reading its receipt")
            tx = self.receipt(rec[key])
            if tx.get("status") not in ("0x1", 1, "1"):
                raise RuntimeError(f"{sig.split('(')[0]} reverted: {rec[key]}: clear `{key}` to retry")
            return tx
        # A load-balanced RPC can estimate gas or hand out a nonce from a node a block behind (the window
        # change just sent is not seen yet): retry a few times, re-reading the nonce on nonce errors.
        me = self.addr[who]
        for attempt in range(6):
            if self.nonce.get(who) is None:
                self.nonce[who] = int(run("cast", "nonce", me, "--block", "pending", "--rpc-url", self.rpc))
            try:
                h = run("cast", "send", to, sig, *map(str, args), "--rpc-url", self.rpc, "--async",
                        "--private-key", self.keys[who], "--nonce", str(self.nonce[who])).split()[-1]
                break
            except RuntimeError as e:
                msg = str(e)
                if attempt == 5 or not any(k in msg for k in ("estimate gas", "nonce", "underpriced")):
                    raise
                if "estimate gas" not in msg:
                    self.nonce[who] = None
                log("WARN", f"eth: {sig.split('(')[0]} retry {attempt + 1}: {msg[-120:]}")
                time.sleep(4)
        self.nonce[who] += 1
        if rec is not None:
            rec[key] = h
            self.save()
        tx = self.receipt(h)
        if tx.get("status") not in ("0x1", 1, "1"):
            raise RuntimeError(f"{sig.split('(')[0]} reverted: {tx.get('transactionHash')}")
        return tx

    def soroban(self, contract, fn, *args, send=True):
        for attempt in range(4):
            try:
                return run("stellar", "contract", "invoke", "--network", self.net, "--source", "agv-operator",
                           "--id", contract, *([] if send else ["--send=no"]), "--", fn,
                           *map(str, args)).strip('"')
            except RuntimeError as e:
                # refused before submission (RPC busy): nothing was sent, a retry is safe
                if attempt == 3 or not re.search(r"queue full|TRY_AGAIN_LATER", str(e)):
                    raise
                time.sleep(10 * (attempt + 1))

    def stellar(self, fn, *args, send=True):
        return self.soroban(self.adapter, fn, *args, send=send)

    def ledger(self):
        return int(activity.rpc(SOROBAN_RPC[self.net], "getLatestLedger", {})["sequence"])

    def adapter_events(self, kind, start):
        """Fields of the adapter's `kind` events from ledger `start` on (None: the oldest the RPC keeps)."""
        url = SOROBAN_RPC[self.net]
        if start is None:
            start = int(activity.rpc(url, "getHealth", {})["oldestLedger"])
        raw, _, _ = activity.fetch(url, self.adapter, int(start))
        return event_fields(raw, kind)

    def landed(self, kind, start, match):
        """Whether an adapter event `kind` matching `match` was published since ledger `start`. An answer the RPC
        cannot give (the ledger is past its retention, the RPC fails) stops the leg with its own alert: nothing is
        sent twice on a guess."""
        try:
            return any(match(v) for v in self.adapter_events(kind, start))
        except Exception as e:  # noqa: BLE001 - any failure here is "unknown", never "not sent"
            raise Coded("partner.booking", f"cannot tell whether {kind} already landed (from ledger {start}): "
                                           f"{str(e)[:160]}; check the adapter's events, then set the leg's "
                                           "confirmed/received flag by hand") from e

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

    def order(self, side, o):
        amount = o["ausd"] if side == BID else o["units"]
        return (f"({side},{self.p['masterVault']},0,{amount},{NAV_PRICE},{self.me},{self.me},"
                f"{o['expiry']},{o['salt']})")

    def status(self, h):
        out = run("cast", "call", self.p["matchingEngine"], "postedOrders(bytes32)(address,uint256,uint8,uint256)",
                  h, "--rpc-url", self.rpc).split("\n")
        return int(out[2].split()[0])

    def quote(self, token_in, token_out, amount):
        """What the pool gives for `amount` now (QuoterV2, an eth_call: nothing is sent)."""
        sw = self.p["swap"]
        out = run("cast", "call", sw["quoter"],
                  "quoteExactInputSingle((address,address,uint256,uint24,uint160))(uint256,uint160,uint32,uint256)",
                  f"({token_in},{token_out},{amount},{sw['fee']},0)", "--rpc-url", self.rpc)
        return int(out.split("\n")[0].split()[0])

    def depth(self, token_in, token_out, amount):
        """The most of `amount` the pool swaps within SLIPPAGE_BPS of 1:1 right now: all of it, else the largest
        multiple of DEPTH_STEP that fits (0 if none). The Roles policy refuses a swap under that bound, so sending
        more only burns gas every round. Without a quoter in the deployment, `amount` (the min-out still guards)."""
        if not self.p["swap"].get("quoter"):
            return amount

        def fits(x):
            return self.quote(token_in, token_out, x) * 10_000 >= x * (10_000 - SLIPPAGE_BPS)
        if amount <= 0 or fits(amount):
            return max(amount, 0)
        lo, hi = 0, (amount - 1) // DEPTH_STEP  # in steps, each under `amount` (which does not fit)
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if fits(mid * DEPTH_STEP):
                lo = mid
            else:
                hi = mid - 1
        return lo * DEPTH_STEP

    def depth_alert(self, what, amount, token):
        log("ALERT", f"[partner.depth] partner: the {token} pool cannot take {amount / 1e6:,.2f} {what} within "
                     f"{SLIPPAGE_BPS} bps of 1:1, not even {DEPTH_STEP / 1e6:,.0f}; nothing swapped, next round")

    def swap(self, token_in, token_out, amount, rec):
        """Exact-input swap through the configured pool, at most SLIPPAGE_BPS under 1:1 (both 6 dp).
        Returns what was received, from the receipt. The hash goes in rec["swapTx"]."""
        sw = self.p["swap"]
        if not rec.get("swapTx"):
            self.send(token_in, "approve(address,uint256)", sw["router"], amount, via="treasury")
        # rounded up, as the Roles condition checks it (minOut * 10000 >= amountIn * (10000 - bps))
        min_out = -(-amount * (10_000 - SLIPPAGE_BPS) // 10_000)
        tx = self.send(sw["router"], "exactInputSingle((address,address,uint24,address,uint256,uint256,uint160))",
                       f"({token_in},{token_out},{sw['fee']},{self.me},{amount},{min_out},0)", via="treasury",
                       rec=rec, key="swapTx")
        got = transferred(tx, token_out, self.me)
        if got < min_out:
            raise RuntimeError(f"swap gave {got}, under the minimum {min_out}")
        return got

    def settle(self, side, o, signed):
        """The fill of a posted order: matched here on testnet, or waited for (None) until the partner's
        window fills it, then read from the engine's OrderFilled logs. Returns (assets, shares) or None."""
        if self.partner_side:
            return self.match(side, o, signed)
        if self.status(o["hash"]) != FILLED:
            left = (o["expiry"] - time.time()) / 3600
            log("INFO", f"partner: order {o['hash'][:10]} posted, waiting for the partner's match ({left:.0f} h left)")
            if left < 0:
                log("ALERT", f"[partner.order_expired] partner: order {o['hash'][:10]} expired unfilled: cancel it and clear it from the state")
            return None
        return self.find_fill(side, o)

    def find_fill(self, side, o):
        """Every OrderFilled for our order since the block it was posted at, summed: the engine can fill one order
        in parts (matchOrders takes a fill amount of its own). The sum must be the whole order (AUSD for a bid,
        shares for an ask), or the fill is not booked."""
        start = o.get("postBlock") or int(run("cast", "block-number", "--rpc-url", self.rpc)) - 60_000
        head = int(run("cast", "block-number", "--rpc-url", self.rpc))
        logs = []
        for a in range(start, head + 1, LOG_CHUNK):
            b = min(a + LOG_CHUNK - 1, head)
            logs += json.loads(run("cast", "logs", "--json", "--from-block", str(a), "--to-block", str(b),
                                   "--address", self.p["matchingEngine"], ORDER_FILLED, "--rpc-url", self.rpc))
        assets, shares, tx = fill_sum(logs, o["hash"], side)
        if tx is None:
            raise RuntimeError(f"order {o['hash'][:10]} filled but no OrderFilled found since block {start}")
        want = o["ausd"] if side == BID else o["units"]
        got = assets if side == BID else shares
        if got != want:
            raise RuntimeError(f"order {o['hash'][:10]}: fills found since block {start} add up to {got}, the order is "
                               f"{want}: check its fills on Etherscan and book it by hand")
        o["fillTx"] = tx
        self.save()
        return assets, shares

    def match(self, side, o, signed):
        """Fresh NAV, SETTLING, primary match of our order, PRE_WINDOW. Returns (assets, shares)."""
        self.publish_nav()
        self.window(SETTLING)
        empty = f"(((0,{ZERO},0,0,0,{ZERO},{ZERO},0,0x{'00' * 32}),{EMPTY_3009},{ZERO},0x),0)"
        mine = f"({signed},{o['ausd'] if side == BID else o['units']})"
        bid, ask = (mine, empty) if side == BID else (empty, mine)
        tx = self.send(self.p["matchingEngine"], f"matchOrders(({SIGNED_T},uint256),({SIGNED_T},uint256))", bid, ask,
                       rec=o, key="fillTx")
        res = filled(tx, self.p["matchingEngine"], o["hash"], side)
        self.window(PRE_WINDOW)
        return res

    def post(self, side, o, token, amount):
        """Funded order at NAV, posted once: the status on-chain decides."""
        p = self.p
        o["hash"] = self.call(p["matchingEngine"], f"hashOrder({ORDER_T})(bytes32)", self.order(side, o))
        st = self.status(o["hash"])
        signed = f"({self.order(side, o)},{EMPTY_3009},{ZERO},0x)"
        if st == 0:
            if o["expiry"] < time.time() + 300:
                raise RuntimeError(f"order {o['hash'][:10]} never posted and about to expire: clear it from the state")
            if self.partner_side:
                self.window(PRE_WINDOW)
            elif int(self.call(p["matchingEngine"], "engineState()(uint8)")) != PRE_WINDOW:
                log("INFO", "partner: the matching window is not open for orders; next round")
                return None, signed
            o["postBlock"] = int(run("cast", "block-number", "--rpc-url", self.rpc))
            self.save()  # the hash and expiry it was posted with: a run killed mid-post finds the same order again
            self.send(token, "approve(address,uint256)", p["matchingEngine"], amount, via="treasury")
            self.send(p["matchingEngine"], f"postOrder({SIGNED_T},bool)", signed, "true", via="treasury")
            st = POSTED
        if st in (POSTED, FILLED) and not o.get("posted"):
            # an ask's shares are now in the engine's escrow: the keeper's reconciliation counts them in flight
            o["posted"], o["since"] = True, int(time.time())
            self.save()
        return st, signed

    def preflight(self):
        p, me, partner = self.p, self.me, self.addr["partner"]
        t = self.d["treasury"]

        def role(contract, who, name):
            return self.call(contract, "operators(address,bytes32)(bool)", who,
                             self.call(contract, f"{name}()(bytes32)")) == "true"

        checks = {
            "Safe KYC": int(self.call(p["registry"], "isKYC(address)(uint256)", me)) > 0,
            "Roles is a module of the Safe": self.call(me, "isModuleEnabled(address)(bool)", self.roles) == "true",
            "the Safe owns Roles": self.call(self.roles, "owner()(address)").lower() == me.lower(),
            "Roles acts on the Safe": self.call(self.roles, "avatar()(address)").lower() == me.lower()
            and self.call(self.roles, "target()(address)").lower() == me.lower(),
            "bot enabled on Roles": self.call(self.roles, "isModuleEnabled(address)(bool)", t["bot"]) == "true",
            "Safe threshold >= 2": int(self.call(me, "getThreshold()(uint256)")) >= 2,
            **({"matching OPERATOR (partner side)": role(p["matchingEngine"], partner, "OPERATOR_ROLE"),
                "matching STRATEGIC (partner side)": role(p["matchingEngine"], partner, "STRATEGIC_ROLE"),
                "oracle OPERATOR (partner side)": role(p["oracle"], partner, "OPERATOR_ROLE")}
               if self.partner_side else {}),
            "AUSD accepted": self.call(p["matchingEngine"], "paymentTokensAccepted(address)(bool)",
                                       p["asset"]) == "true",
            "asset matches": self.call(p["masterVault"], "asset()(address)").lower() == p["asset"].lower(),
            "swap pool": int(run("cast", "codesize", p["swap"]["pool"], "--rpc-url", self.rpc)) > 0,
        }
        bad = [k for k, v in checks.items() if not v]
        if bad:
            raise RuntimeError(f"dedicated set not usable: {', '.join(bad)}")
        paused = run("cast", "call", p["registry"], "getProtocolState()(bool,bool)", "--rpc-url", self.rpc).split()
        if "true" in paused:
            raise RuntimeError(f"partner protocol paused or in emergency: {paused}")

    # ------------------------------------------------------------ subscription

    def subscribe(self, st):
        p = self.p
        o = st.get("order")
        if o is None:
            usdc7 = int(self.stellar("in_transit", send=False))
            usdc = usdc7 // 10
            if usdc <= 0:
                log("INFO", "partner: nothing in transit")
                return
            have = int(self.call(self.usdc, "balanceOf(address)(uint256)", self.me))
            if have < usdc:
                log("INFO", f"partner: {usdc / 1e6:,.2f} USDC in transit, {have / 1e6:,.2f} landed: waiting for CCTP")
                return
            left = self.budget(st)
            if left is not None and left < MIN_ORDER:
                log("INFO", f"partner: {usdc / 1e6:,.2f} USDC in transit; the policy's daily subscription limit is used, next "
                            f"order in {self.refill_in(st) // 3600} h {self.refill_in(st) % 3600 // 60:02d}")
                return
            if left is not None and usdc > left:
                log("INFO", f"partner: {usdc / 1e6:,.2f} USDC in transit, {left / 1e6:,.2f} within today's limit: "
                            "the rest goes in the next orders")
                usdc = left
            fit = self.depth(self.usdc, p["asset"], usdc)
            if fit <= 0:
                self.depth_alert("USDC", usdc, "USDC/AUSD")
                return
            if fit < usdc:
                log("INFO", f"partner: {usdc / 1e6:,.2f} USDC to subscribe, the pool takes {fit / 1e6:,.2f} within "
                            f"{SLIPPAGE_BPS} bps: the rest stays in transit for the next rounds")
                usdc = fit
            log("INFO", f"partner: subscribe {usdc / 1e6:,.6f} USDC in transit")
            if self.dry:
                log("INFO", "partner: DRY-RUN, nothing sent")
                return
            o = {"usdc7": usdc * 10, "usdc": usdc, "ausd": None, "expiry": int(time.time()) + self.ttl,
                 "salt": "0x" + secrets.token_hex(32), "shares": None, "confirmed": False}
            st["order"] = o
            o["spentAt"] = self.spend(st, usdc)
            self.save()
        elif o["ausd"] is None and not o.get("swapTx") and self.cap is not None:
            # nothing sent for this order yet (a refusal, or an order from before the budget): size it again
            if o.pop("budgeted", None) and "spentAt" not in o:  # booked by the previous version, by amount
                mine = [x for x in st.get("spent", []) if x[1] == o["usdc"]]
                o["spentAt"] = mine[-1][0] if mine else None
            st["spent"] = [x for x in st.get("spent", []) if x[0] != o.get("spentAt")]
            left = self.budget(st)
            if left < MIN_ORDER:
                o.pop("spentAt", None)
                self.save()
                log("INFO", f"partner: order of {o['usdc'] / 1e6:,.2f} USDC waits for the policy's daily subscription limit, "
                            f"next order in {self.refill_in(st) // 3600} h {self.refill_in(st) % 3600 // 60:02d}")
                return
            if o["usdc"] > left:
                log("INFO", f"partner: order of {o['usdc'] / 1e6:,.2f} USDC cut to {left / 1e6:,.2f} by the "
                            "policy's daily subscription limit; the rest goes in the next orders")
                o["usdc"], o["usdc7"] = left, left * 10
            o["spentAt"] = self.spend(st, o["usdc"])
            self.save()
        if self.dry:
            log("INFO", f"partner: DRY-RUN, subscription in progress {o}")
            return
        if o["ausd"] is None and not o.get("swapTx"):
            # the pool may have moved since the order was sized: cut it again (nothing sent for it yet)
            fit = self.depth(self.usdc, p["asset"], o["usdc"])
            if fit <= 0:
                self.depth_alert("USDC", o["usdc"], "USDC/AUSD")
                return
            if fit < o["usdc"]:
                log("INFO", f"partner: order of {o['usdc'] / 1e6:,.2f} USDC cut to {fit / 1e6:,.2f} by the pool's depth; "
                            "the rest stays in transit")
                for x in st.get("spent", []):
                    if x[0] == o.get("spentAt"):
                        x[1] = fit
                o["usdc"], o["usdc7"] = fit, fit * 10
                self.save()
        if o["ausd"] is None:
            o["ausd"] = self.swap(self.usdc, p["asset"], o["usdc"], o)
            o["expiry"] = int(time.time()) + self.ttl  # saved with the AUSD: the order hash depends on it
            self.save()
            log("INFO", f"partner: swapped {o['usdc'] / 1e6:,.6f} USDC for {o['ausd'] / 1e6:,.6f} AUSD")
        status, signed = self.post(BID, o, p["asset"], o["ausd"])
        if status == FILLED and not o.get("shares") and o.get("fillTx"):
            o["shares"] = filled(self.receipt(o["fillTx"]), p["matchingEngine"], o["hash"], BID)[1]
        elif status == FILLED and not o.get("shares") and not self.partner_side:
            o["shares"] = self.find_fill(BID, o)[1]
        if status is None:
            return
        if status == POSTED:
            res = self.settle(BID, o, signed)
            if res is None:
                return
            _, o["shares"] = res
            status = FILLED
        self.save()
        if status != FILLED or not o.get("shares"):
            raise RuntimeError(f"order {o['hash'][:10]} status {status}, shares unknown: book it by hand")
        if not o["confirmed"]:
            self.book_subscription(o)
        st.setdefault("done", []).append(st.pop("order"))
        st["done"] = st["done"][-100:]

    def book_subscription(self, o):
        """confirm_subscription, sent at most once: the ledger before sending is saved first (`confirmFrom`)."""
        if not o["confirmed"] and o.get("confirmFrom") is not None:
            # sent before and not recorded (the CLI gave up, the machine was killed). The adapter refuses an order
            # twice (`order_booked`, below); the events also tell, for an adapter deployed before that key.
            if self.landed("subscription_confirmed", o["confirmFrom"],
                           lambda v: int(v["usdc"]) == o["usdc7"] and int(v["units"]) == o["shares"]):
                o["confirmed"] = True
                self.save()
                log("INFO", f"partner: confirm_subscription of {o['hash'][:10]} had landed; recorded")
        order = o["hash"].removeprefix("0x")
        if not o["confirmed"] and str(self.stellar("order_booked", "--order", order, send=False)).strip() == "true":
            # the adapter keys bookings by order hash and refuses one twice (#6018): it is booked
            o["confirmed"] = True
            self.save()
            log("INFO", f"partner: order {o['hash'][:10]} already booked on Stellar; recorded")
        if not o["confirmed"]:
            args = ("--usdc", o["usdc7"], "--units", o["shares"], "--order", order)
            self.stellar("confirm_subscription", *args, send=False)
            o["confirmFrom"] = self.ledger()
            self.save()
            self.stellar("confirm_subscription", *args)
            o["confirmed"] = True
            log("INFO", f"partner: booked {o['shares'] / 1e6:,.6f} units for {o['usdc7'] / 1e7:,.7f} USDC")

    # ------------------------------------------------------------ redemption

    def within_budget(self, st, units, per_unit):
        """Units (6 dp) cut to what the daily budget allows, and their USDC value (6 dp)."""
        value = units * per_unit // 10 ** 6
        left = self.budget(st, side=OUT)
        if left is None or value <= left:
            return units, value
        if left < MIN_ORDER:
            wait = self.refill_in(st, OUT)
            log("INFO", f"partner: redemption of {value / 1e6:,.2f} USDC waits for the policy's daily exit limit, "
                        f"next order in {wait // 3600} h {wait % 3600 // 60:02d}")
            return 0, 0
        cut = left * 10 ** 6 // per_unit
        log("INFO", f"partner: redemption of {value / 1e6:,.2f} USDC cut to {left / 1e6:,.2f} by the policy's daily "
                    "exit limit; the rest goes in the next orders")
        return cut, cut * per_unit // 10 ** 6

    def shortfall(self, st, now=None):
        """USDC (7 dp) to redeem from the fund for the pending redemptions, per the keeper's exit plan. The plan was
        read in one go (the money, then the requests); reading the vault again here would take a settlement since
        then for a shortfall. Each plan is used at most once, and only if it is later than the last redemption's
        end, so the USDC of that one is counted in it. Within TOPUP_AFTER of that end, requests already covered
        count for nothing: only what is new is sold for."""
        now, plan = now or time.time(), self.plan
        if not plan or now - plan["time"] > PLAN_MAX_AGE:
            log("INFO", "partner: no recent exit plan from the keeper; nothing redeemed")
            return 0
        done = st.setdefault("unwound", {"at": 0, "requests": {}})
        if plan["time"] <= done["at"]:
            log("INFO", "partner: exit plan already used or older than the last redemption; next round")
            return 0
        # what was paid or cancelled since is no longer covered: a later request of the same holder counts as new
        done["requests"] = {k: min(n, plan["requests"][k]) for k, n in done["requests"].items() if k in plan["requests"]}
        total = sum(plan["requests"].values())
        if plan["missing"] <= 0 or total <= 0:
            return 0
        if now - done["at"] > TOPUP_AFTER:
            return plan["missing"]
        new = sum(max(0, n - done["requests"].get(k, 0)) for k, n in plan["requests"].items())
        return min(plan["missing"], -(-new * plan["need"] // total))

    def cover(self, st, value7, now=None):
        """Records what a redemption of `value7` USDC (7 dp) covers, in the same write as the redemption itself: the
        plan's requests, whole, or in proportion when the daily limit or the units held cut it."""
        plan, done = self.plan, st["unwound"]
        have = plan["need"] - plan["missing"]
        part = min(1.0, (have + value7) / plan["need"])
        for k, n in plan["requests"].items():
            done["requests"][k] = max(done["requests"].get(k, 0), int(n * part))
        done["at"] = now or time.time()

    def redeem(self, st):
        p = self.p
        r = st.get("redeem")
        if r is None and self.redeem_all:
            units = int(self.stellar("units", send=False))
            if units <= 0:
                log("INFO", "partner: wind-down, no units left")
                return
            per_unit = int(self.call(p["masterVault"], "convertToAssets(uint256)(uint256)", 10 ** 6))
            units, value = self.within_budget(st, units, per_unit)
            if units <= 0:
                return
            log("INFO", f"partner: wind-down, redeem {units / 1e6:,.6f} units")
            if self.dry:
                log("INFO", "partner: DRY-RUN, nothing sent")
                return
            r = {"units": units, "expiry": int(time.time()) + self.ttl, "salt": "0x" + secrets.token_hex(32),
                 "ausd": None, "usdc": None, "burnTx": None, "received": False}
            st["redeem"] = r
            self.spend(st, value, OUT)
            self.save()
        if r is None:
            need7 = self.shortfall(st)
            if need7 <= 0:
                log("INFO", "partner: the redemptions need nothing from the fund")
                return
            held = int(self.stellar("units", send=False))
            per_unit = int(self.call(p["masterVault"], "convertToAssets(uint256)(uint256)", 10 ** 6))
            units = -(-need7 * 10 ** 6 * (10_000 + REDEEM_MARGIN_BPS) // (10 * per_unit * 10_000))
            units = min(units, held)
            if units <= 0:
                log("ALERT", f"[partner.queue_short] partner: redemptions short of {need7 / 1e7:,.2f} USDC and no units held")
                return
            units, value = self.within_budget(st, units, per_unit)
            if units <= 0:
                return
            log("INFO", f"partner: redemptions short of {need7 / 1e7:,.7f} USDC, redeem {units / 1e6:,.6f} units")
            if self.dry:
                log("INFO", "partner: DRY-RUN, nothing sent")
                return
            r = {"units": units, "expiry": int(time.time()) + self.ttl, "salt": "0x" + secrets.token_hex(32),
                 "ausd": None, "usdc": None, "burnTx": None, "received": False}
            st["redeem"] = r
            self.cover(st, value * 10)
            self.spend(st, value, OUT)
            self.save()
        if self.dry:
            log("INFO", f"partner: DRY-RUN, redemption in progress {r}")
            return
        if r["ausd"] is None:
            status, signed = self.post(ASK, r, p["masterVault"], r["units"])
            if status is None:
                return
            if status == POSTED:
                res = self.settle(ASK, r, signed)
                if res is None:
                    return
                r["ausd"], _ = res
            elif status == FILLED and r.get("fillTx"):
                r["ausd"] = filled(self.receipt(r["fillTx"]), p["matchingEngine"], r["hash"], ASK)[0]
            elif status == FILLED and not self.partner_side:
                r["ausd"] = self.find_fill(ASK, r)[0]
            elif status == FILLED:
                raise RuntimeError(f"ask {r['hash'][:10]} filled but proceeds unknown: set them in the state")
            self.save()
            log("INFO", f"partner: sold {r['units'] / 1e6:,.6f} units for {r['ausd'] / 1e6:,.6f} AUSD")
        if r["usdc"] is None and not self.swap_out(r):
            return
        if not r.get("burnOk"):
            if not r.get("burnTx"):
                fees = get(f"{IRIS[self.net]}/v2/burn/USDC/fees/0/{STELLAR_DOMAIN}")
                bps = Decimal(str(next(f["minimumFee"] for f in fees if f["finalityThreshold"] == 1000)))
                r["maxFee"] = int((r["usdc"] * bps / 10_000).to_integral_value(ROUND_CEILING)) + 1
                self.send(self.usdc, "approve(address,uint256)", TOKEN_MESSENGER[self.net], r["usdc"],
                          via="treasury")
            dest = contract_bytes32(self.adapter)
            self.send(TOKEN_MESSENGER[self.net],
                      "depositForBurn(uint256,uint32,bytes32,address,bytes32,uint256,uint32)",
                      r["usdc"], STELLAR_DOMAIN, dest, self.usdc, dest, r.get("maxFee", 0), 1000, via="treasury",
                      rec=r, key="burnTx")
            r["burnOk"] = True
            self.save()
        if not r["received"]:
            m = None
            for _ in range(40):  # fast finality: seconds to a few minutes
                msgs = get(f"{IRIS[self.net]}/v2/messages/0?transactionHash={r['burnTx']}").get("messages", [])
                if msgs and msgs[0].get("status") == "complete" and msgs[0].get("attestation", "").startswith("0x"):
                    m = msgs[0]
                    break
                time.sleep(15)
            if m is None:
                log("INFO", f"partner: burn {r['burnTx'][:10]} waiting for Circle's attestation; next run")
                return
            self.receive(r, m)
            r["received"] = True
            self.save()
            log("INFO", f"partner: redemption received, {r['units'] / 1e6:,.6f} units for "
                        f"{r['usdc'] / 1e6:,.6f} USDC burned")
        if "unwound" in st:  # only a plan read from now on counts this USDC
            st["unwound"]["at"] = time.time()
        st.setdefault("done", []).append(st.pop("redeem"))
        st["done"] = st["done"][-100:]

    def swap_out(self, r):
        """AUSD -> USDC for an ask, in parts when the pool cannot take it all within SLIPPAGE_BPS: each part is a
        record of its own (`part`, with its swapTx) so a restart neither repeats nor loses one. One burn and one
        receive_redemption follow, for every unit of the ask, once all its AUSD is USDC (the adapter books the
        units against the USDC received; parts would each need a CCTP message and a share of the units).
        Returns True when r["usdc"] is set."""
        p = self.p
        if "ausdLeft" not in r and r.get("swapTx"):
            # an ask whose single swap was sent by the previous version: resume it as the one part
            r["part"] = {"ausd": r["ausd"], "swapTx": r.pop("swapTx")}
        r.setdefault("ausdLeft", r["ausd"])
        r.setdefault("usdcGot", 0)
        while r["ausdLeft"] > 0:
            part = r.get("part")
            if part is None:
                fit = self.depth(p["asset"], self.usdc, r["ausdLeft"])
                if fit <= 0:
                    self.depth_alert("AUSD", r["ausdLeft"], "AUSD/USDC")
                    self.save()
                    return False
                if fit < r["ausdLeft"]:
                    log("INFO", f"partner: {r['ausdLeft'] / 1e6:,.2f} AUSD to swap, the pool takes {fit / 1e6:,.2f} "
                                f"within {SLIPPAGE_BPS} bps: swapping in parts")
                part = r["part"] = {"ausd": fit}
                self.save()
            got = self.swap(p["asset"], self.usdc, part["ausd"], part)
            r["usdcGot"] += got
            r["ausdLeft"] -= part["ausd"]
            r.setdefault("swapTxs", []).append(part.get("swapTx"))
            r.pop("part")
            self.save()
            if r["ausdLeft"] > 0:
                log("INFO", f"partner: swapped {part['ausd'] / 1e6:,.6f} AUSD to {got / 1e6:,.6f} USDC; "
                            f"{r['ausdLeft'] / 1e6:,.6f} AUSD left")
        r["usdc"] = r["usdcGot"]
        self.save()
        log("INFO", f"partner: swapped to {r['usdc'] / 1e6:,.6f} USDC")
        return True

    def receive(self, r, m):
        """receive_redemption, sent at most once: CCTP refuses a used nonce, but a send that landed unrecorded
        would otherwise fail every round; the adapter's RedemptionReceived (by message hash) decides."""
        args = ("--units", r["units"], "--message", m["message"][2:], "--attestation", m["attestation"][2:])
        digest = hashlib.sha256(bytes.fromhex(m["message"][2:])).hexdigest()
        mine = lambda v: str(v["message_hash"]).lower() == digest  # noqa: E731
        if r.get("receiveFrom") is not None and self.landed("redemption_received", r["receiveFrom"], mine):
            log("INFO", f"partner: receive_redemption of burn {r['burnTx'][:10]} had landed; recorded")
        else:
            try:
                self.stellar("receive_redemption", *args, send=False)
            except RuntimeError:
                # a state from before the marker, or CCTP's nonce already used: received if the adapter
                # published it (anything else is a real refusal)
                if r.get("receiveFrom") is not None or not self.landed("redemption_received", None, mine):
                    raise
                log("INFO", f"partner: burn {r['burnTx'][:10]} was already received on Stellar; recorded")
            else:
                r["receiveFrom"] = self.ledger()
                self.save()
                self.stellar("receive_redemption", *args)


def event_fields(raw, kind):
    """Raw Soroban events -> {field: value} of those whose first topic is `kind` (a #[contractevent] name)."""
    if not raw:
        return []
    vals = activity.decode([e["topic"][0] for e in raw] + [e["value"] for e in raw])
    n = len(raw)
    return [{kv["key"]["symbol"]: next(iter(kv["val"].values())) for kv in vals[n + i].get("map", [])}
            for i in range(n) if vals[i].get("symbol") == kind]


def one_per_host(urls):
    """The first URL of each provider (host): one provider listed twice is still one."""
    seen, out = set(), []
    for u in urls:
        h = u.split("//", 1)[-1].split("/", 1)[0].split("@")[-1].lower()
        if h not in seen:
            seen.add(h)
            out.append(u)
    return out


def write_state(path, st):
    """Atomic: a crash mid-write leaves the previous state, never a truncated file."""
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(st, f, indent=1)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--state")
    ap.add_argument("--keeper-state", help="the keeper's state file: its exit plan says what to redeem")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--redeem-all", action="store_true",
                    help="wind-down: redeem every unit the adapter holds, subscribe nothing")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    # PARTNER_RPCS (comma-separated, a secret on mainnet: paid providers carry keys in their URLs)
    if os.environ.get("PARTNER_RPCS"):
        d["partner"]["rpcs"] = [u.strip() for u in os.environ["PARTNER_RPCS"].split(",") if u.strip()]
    d["partner"]["rpcs"] = one_per_host(d["partner"]["rpcs"])
    partner_key = os.environ.get("PARTNER_OPERATOR_KEY")
    if partner_key and (d["network"] != "testnet" or not d["partner"].get("dedicatedSet")):
        log("ALERT", "[config.secret] PARTNER_OPERATOR_KEY plays the partner: testnet dedicated set only")
        return 1
    if not d.get("treasury"):
        log("ALERT", "[config.deployment] no treasury Safe in the deployment")
        return 1
    bot_key = os.environ.get("TREASURY_BOT_KEY")
    if not bot_key and not a.dry_run:
        log("ALERT", "[config.secret] TREASURY_BOT_KEY (Roles member) is needed")
        return 1
    st = {}
    if a.state and os.path.exists(a.state):
        st = json.load(open(a.state))
    plan = None
    if a.keeper_state and os.path.exists(a.keeper_state):
        plan = json.load(open(a.keeper_state)).get("exit_plan")
    c = Cycle(d, partner_key, bot_key, a.dry_run, a.redeem_all, plan)
    if a.state and not a.dry_run:
        c.save = lambda: write_state(a.state, st)
    failed = 0
    try:
        c.preflight()
    except RuntimeError as e:
        log("ALERT", f"[partner.preflight] partner: {e}")
        return 1
    legs = (c.redeem,) if a.redeem_all else (c.redeem, c.subscribe)
    for leg in legs:  # exits first: holders are waiting on them
        try:
            leg(st)
        except Exception as e:  # noqa: BLE001 - an HTTP or decoding error must not skip the other leg
            failed = 1
            if isinstance(e, Coded):
                code = e.code
            elif "allowance exceeded" in str(e):
                code = "partner.allowance"
            else:
                code = f"partner.{leg.__name__}"
            what = str(e) if isinstance(e, RuntimeError) else f"{type(e).__name__}: {str(e)[:200]}"
            log("ALERT", f"[{code}] partner/{leg.__name__}: {what}")
        finally:
            c.save()
    return failed


if __name__ == "__main__":
    sys.exit(main())
