#!/usr/bin/env python3
"""Agama keeper: price relays, epochs of the asynchronous vault (scripts/epochs.py) and monitoring.

    python3 scripts/keeper.py --deployment deployments/testnet-app.json \
        [--once] [--dry-run] [--interval 300] [--state keeper-state.json] [--webhook URL]

The deployment file must carry a `partner` section (EVM chain id, Ethereum RPC
list, partner's master vault and partner's oracle addresses); the keeper refuses to
start without it, or when `network` is mainnet and the chain id is not 1.

Each round:

1. fund share: reads the partner from every configured Ethereum RPC (at least
   `partner.minRpcs`, default 3), checks `eth_chainId` on each, pins one block
   (the highest head all RPCs have, minus `partner.confirmations`) and requires
   the same block hash, the same NAV log (`logCount`, `weeklyFundNav`) and the
   same `convertToAssets` from all of them at that block. A block older than
   the last one seen, or more than 10 minutes old, is refused. The partner's last
   fund NAV must be under 14 days old at the block's time (else it alerts and
   stops relaying; `--allow-stale-nav` on the testnet staging deployment).
   The price is pushed to the `FSHARE` feed when it moved by at least 1 bp,
   when the partner logged a new NAV, or when the last push is older than
   `--refresh`. A fall, or a move above 80% of the feed's
   `max_deviation_bps`, is pushed only once two consecutive rounds read the
   same value (a stale or lying node cannot roll the price back or halt the
   feed with one read); the keeper alerts meanwhile. The relay timestamp is
   min(block timestamp, now - 5 s).
2. Epochs (docs/ASYNC_VAULT.md): reads the pending requests; brings the adapter's withdrawable USDC back
   to the vault for the redemptions (--curator) and writes in the state what the partner cycle must still
   redeem; claims every settled request for its controller; proposes a valuation (free USDC + adapter
   positions at the partner's published NAV) when that NAV is newer than the last settlement or a request
   waits for more than `--propose-every`, and replaces it if a new NAV overtakes it before the
   watchdog settles it.
3. Health: valuation, halted feed, price age against the adapter's max_age,
   fill-loss budget use, unbooked USDC, in_transit unchanged for 20 h,
   reporter XLM balance. Each check is independent.
4. Sweep (only with `--curator` and `--operator`): allocates the vault's liquid USDC that no redemption
   needs to the private-credit adapter, then dispatches the adapter's idle USDC through CCTP. Each leg
   runs above `--sweep-min` USDC, because every CCTP burn costs one mint transaction on Ethereum, or
   above `--sweep-floor` once it has waited `--sweep-max-wait`; the engine still enforces the reserve
   floor and the caps. Both are simulated first and skipped on refusal. Nothing moves while a
   valuation is proposed and not settled.
5. Reconciliation (deployments with a `treasury` Safe): the Safe's fund shares,
   read with the same RPC quorum at a pinned block, against the adapter's
   `units` less a redemption in flight (sold on Ethereum, not yet received;
   from the cycle state `--cycle-state`). If the adapter claims more than
   `--recon-bps` above what the Safe holds for `--recon-rounds` rounds in a
   row, the guardian (`--guardian`) halts the fund share feed and pauses the
   engine and the vault; only the owner (the multisig) resumes. A surplus on
   the Safe only warns (the adapter undervalues, nobody gains).
6. Storage: once a day, extends every contract instance's TTL and every
   contract's Wasm code TTL; a failure on one contract does not stop the rest.

A move larger than the feed's deviation bound halts the feed on-chain (the
vault freezes) until the owner pauses, books any write-off,
sets the price with `force_price` and unpauses. The keeper alerts on it.

Alerts go to stdout and, with `--webhook URL`, are POSTed as JSON
({"level", "msg", "deployment", "time"}).

Signers (stellar-cli identities): `--reporter` pushes prices (an allowed
reporter on the oracle). `--caller` (default `agv-keeper`) is the vault's
valuation manager: it proposes valuations, pays for the claims and the TTL
extensions, and is the simulation source. It cannot settle what it proposes:
that is the watchdog's `--settler` key.

`--dry-run` simulates everything and sends nothing (no price push, no
proposal, no claim, no TTL extension). With `--state FILE` the round state (last
block, pending confirmation, last push, in-transit tracking, requests,
proposal, exit plan) survives restarts, which `--once` from cron needs.
"""

import argparse
import calendar
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

import activity  # noqa: E402  (Soroban RPC getEvents and ScVal decoding)
import epochs  # noqa: E402  (the asynchronous vault's steps)

ONE = 10_000_000
BPS = 10_000
SEL_LOG_COUNT = "ef910ab9"  # logCount(address)
SEL_WEEKLY_NAV = "aa3ed882"  # weeklyFundNav(address,uint256) -> (week, timestamp, nav)
SEL_CONVERT_TO_ASSETS = "07a2d13a"  # convertToAssets(uint256)
SEL_DECIMALS = "313ce567"  # decimals()
SEL_ASSET = "38d52e0f"  # asset()
SEL_BALANCE_OF = "70a08231"  # balanceOf(address)
NAV_MAX_AGE = 14 * 86_400  # the partner treats a NAV as stale after one missed week
BLOCK_MAX_AGE = 600  # a pinned block older than this is refused
TRANSIT_STUCK = 20 * 3600
IN_FLIGHT_MAX = 48 * 3600  # a redemption in flight longer than this is reported, not silently netted
# Asks in flight read from Ethereum (Keeper.chain_in_flight): the watchdog cannot see the keeper's cycle state.
# OrderPosted(address indexed payer, address indexed instrument, bytes32 hash, Order order) of the matching engine;
# data = hash, then the Order words (orderType, instrument, trancheId, amount, price, payer, receiver, expiry, salt).
ORDER_POSTED = "0x61b55ac624005d200eba37086c3c3746ce1110cd7cec3d68d9e59cad4d7f78ac"
SEL_POSTED_ORDERS = "1b27607f"  # postedOrders(bytes32) -> (poster, uint40 timestamp, status, remainingAmount)
ORDER_ASK = 1
ST_NULL, ST_POSTED, ST_FILLED, ST_CANCELLED = 0, 1, 2, 3  # the engine's OrderStatus
ASK_LOOKBACK_BLOCKS = 80_000  # first scan: ~11 days of blocks, longer than any order's life (8 days on mainnet)
LOG_CHUNK = 1_000  # blocks per eth_getLogs request when catching up: public RPCs cap it (tenderly, thirdweb: 1,000)
LOG_CHUNK_LIVE = 50  # once caught up (25 blocks a 5-min round): small enough for every free RPC (nodies: 50)
RECEIPT_KEEP = 14 * 86_400  # unmatched redemption receipts are forgotten after this
WATCH_BLIND_ROUNDS = 6  # watch rounds in a row with no reconciliation or NAV verdict before watch.blind (30 min)
RECON_NOTICE_BPS = 20  # a gap above 0.2% alerts a human; above --recon-bps the guardian freezes
RECON_ALERT_ROUNDS = 2  # a gap is reported from its second round in a row: one round can be a read race
# A valuation is proposed only in a round whose NAV read and Safe reconciliation passed (Keeper.settle_hold): these
# codes hold it, as does any recon.* code and a fall the oracle refused (Keeper.price_hold).
SETTLE_HOLD = {"nav.read", "nav.stale", "price.held", "price.source_old", "feed.halted", "feed.empty"}
HEAD_LAG_MAX = 20  # an RPC whose head is this many blocks under the median is set aside
PIN_RETRY_SECS = 15  # a bit more than one Ethereum block
RPC_DOWN_ALONE = 6 * 3600  # one RPC down this long is reported; two or more down at once are reported at once
# Watchdog NAV check (price_check). The keeper relays the NAV within 1 bp and confirms a fall over two
# rounds, so a Stellar price above the NAV for longer than that, or by more than any relay lag, is not normal.
NAV_ABOVE_BPS = 2      # tolerance above the NAV: the keeper's 1 bp filter plus rounding
NAV_BELOW_BPS = 25     # below the NAV beyond a weekly step (15-23 bps) not relayed yet: alert if it lasts
NAV_FREEZE_BPS = 50    # either way: freeze at once (a rise past 30 bps cannot even be pushed)
NAV_GAP_SECS = 45 * 60  # how long a gap may last (two keeper rounds of 15 min plus margin)
NAV_JUMP_BPS = 50      # the fund's own NAV moving this much between two reads: alert (bad source?)
TTL_LEDGERS = 1_036_800  # 60 days
TTL_DEFER = 30 * 86_400
XLM_ROLES = ("reporter", "valuationManager", "settler", "curator", "operator", "guardian")
RENT_FLOOR = 1000  # stroops per KB, the protocol's minimum
RENT_HIGH = 20 * RENT_FLOOR  # twice the rate of a network exactly at its state target
RENT_WARN_FILL = 0.9
# Etherfuse bond price (bond_relay): Etherfuse's public lookup, one price per FX provider. The bond feed is
# trusted (oracle guard `confirm: false`): no confirmer, but still bounded by the window and refused when stale.
ETHERFUSE_COST = "https://api.etherfuse.com/lookup/tokens/cost/{symbol}"
BOND_SOURCES_MIN = 2      # FX providers that must agree
BOND_SPREAD_BPS = 50      # each kept source within this of the median
BOND_SOURCE_MAX_AGE = 1800  # newest provider update older than this: not pushed
BOND_CLOCK_MARGIN = 60    # price time kept this far behind our clock: the last ledger closed seconds ago (oracle #4004)
# the SEP-40 feed of the fund share, set from the deployment's partner.feedSymbol
FSHARE = '{"Other":"FSHARE"}'
EVM_ADDR = re.compile(r"^0x[0-9a-fA-F]{40}$")


def elsewhere(args):
    """The same command on the next of NETWORK_ALT (stellar-cli networks, comma-separated, each on another provider):
    the public RPCs refuse a burst of calls with a 429."""
    alt = [n for n in os.environ.get("NETWORK_ALT", "").split(",") if n]
    args = list(args)
    if alt and "--network" in args:
        i = args.index("--network") + 1
        if args[i] in alt:
            args[i] = alt[(alt.index(args[i]) + 1) % len(alt)]
    return args


def sh(args, timeout=300, tries=4):
    err = ""
    for attempt in range(tries):
        try:
            p = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"{' '.join(args[:3])} timed out after {timeout} s")
        if p.returncode == 0:
            return p.stdout.strip()
        # the error is on stderr, or on stdout under --quiet: never report an empty one
        err = (p.stderr.strip() or p.stdout.strip() or f"{args[0]} exited {p.returncode}")[-400:]
        refused = "Request rejected `429`" in err
        if not refused and not any(s in err for s in ("timeout", "Timeout", "502", "503", "connection", "TRY_AGAIN",
                                                      "queue full")):
            raise RuntimeError(err)
        if refused:
            args = elsewhere(args)
        if attempt + 1 < tries:
            time.sleep(4 * (attempt + 1))
    raise RuntimeError(err)


class Alerts:
    def __init__(self, webhook, deployment):
        self.webhook = webhook
        self.deployment = deployment

    def __call__(self, level, msg):
        print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)
        if self.webhook and level in ("ALERT", "WARN"):
            body = json.dumps({"level": level, "msg": msg, "deployment": self.deployment,
                               "time": int(time.time())}).encode()
            try:
                urllib.request.urlopen(urllib.request.Request(
                    self.webhook, body, {"Content-Type": "application/json"}), timeout=10)
            except Exception as e:  # the sink failing must not stop the keeper
                print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} WARN  webhook failed: {type(e).__name__}",
                      flush=True)


def load_partner(d):
    """Validates the deployment's `partner` section; exits on anything missing."""
    t = d.get("partner")
    if not isinstance(t, dict):
        sys.exit("deployment has no `partner` section (evmChainId, rpcs, masterVault, oracle): refusing to start")
    missing = [k for k in ("evmChainId", "rpcs", "masterVault", "oracle") if not t.get(k)]
    if missing:
        sys.exit(f"deployment `partner` section is missing {', '.join(missing)}: refusing to start")
    for k in ("masterVault", "oracle"):
        if not EVM_ADDR.match(t[k]):
            sys.exit(f"partner.{k} is not an EVM address: refusing to start")
    chain = int(t["evmChainId"])
    if d.get("network") in ("mainnet", "pubnet", "public") and chain != 1:
        sys.exit(f"network is {d['network']} but partner.evmChainId is {chain}, not 1: refusing to start")
    min_rpcs = int(t.get("minRpcs", 3))
    rpcs, seen = [], set()
    for u in t["rpcs"]:  # one provider listed twice must not count twice toward the quorum
        if host(u).split("@")[-1].lower() not in seen:
            seen.add(host(u).split("@")[-1].lower())
            rpcs.append(u)
    t["rpcs"] = rpcs
    if min_rpcs < 3 or len(t["rpcs"]) < min_rpcs:
        sys.exit(f"partner.rpcs lists {len(t['rpcs'])} RPCs, needs at least max(3, minRpcs={min_rpcs})")
    engine = t.get("matchingEngine")
    return {"chain": chain, "rpcs": list(t["rpcs"]), "min_rpcs": min_rpcs,
            "confirmations": int(t.get("confirmations", 3)),
            "master_vault": t["masterVault"], "oracle": t["oracle"],
            "engine": engine if isinstance(engine, str) and EVM_ADDR.match(engine) else None}


class Disagreement(Exception):
    pass


class BondQuote(Exception):
    def __init__(self, code, msg):
        super().__init__(msg)
        self.code = code


def bond_quote(symbol):
    """(price with 7 decimals, its time, sources kept): the median of Etherfuse's FX providers. Raises BondQuote."""
    try:
        req = urllib.request.Request(ETHERFUSE_COST.format(symbol=symbol), headers={"User-Agent": "agama-keeper"})
        data = json.load(urllib.request.urlopen(req, timeout=15))
    except Exception as e:
        raise BondQuote(None, f"Etherfuse lookup failed ({str(e)[:120]})")
    now = int(time.time())
    srcs = [(float(v["token_cost_in_usd"]), int(v["updated_at"])) for v in (data.get("sources") or {}).values()
            if float(v.get("token_cost_in_usd") or 0) > 0]
    if not srcs:
        raise BondQuote(None, "Etherfuse returned no source price")
    prices = sorted(p for p, _ in srcs)
    mid = prices[len(prices) // 2] if len(prices) % 2 else (prices[len(prices) // 2 - 1] + prices[len(prices) // 2]) / 2
    kept = [t for p, t in srcs if abs(p - mid) * BPS <= BOND_SPREAD_BPS * mid]
    if len(kept) < BOND_SOURCES_MIN:
        raise BondQuote("bond.sources", f"{len(kept)}/{len(srcs)} Etherfuse sources within {BOND_SPREAD_BPS} bps of the "
                                        f"median {mid}")
    if now - max(kept) > BOND_SOURCE_MAX_AGE:
        raise BondQuote("bond.stale", f"newest Etherfuse source is {(now - max(kept)) // 60} min old")
    return round(mid * ONE), min(max(kept), now - BOND_CLOCK_MARGIN), len(kept)


class Keeper(epochs.Epochs):
    bond_move_bps = 1  # bond_relay: a smaller move waits for the refresh

    def __init__(self, a):
        d = json.load(open(a.deployment))
        if os.environ.get("PARTNER_RPCS") and not a.rpcs:
            # a secret on mainnet: paid providers carry keys in their URLs
            d["partner"]["rpcs"] = [u.strip() for u in os.environ["PARTNER_RPCS"].split(",") if u.strip()]
        if a.rpcs:  # the watchdog's own providers (mainnet: other keys, other companies than the keeper's)
            d["partner"]["rpcs"] = [u.strip() for u in a.rpcs.split(",") if u.strip()]
        self.log = Alerts(a.webhook, os.path.basename(a.deployment))
        self.status_file = getattr(a, "status", None)
        self.status = {}
        self.t = load_partner(d)
        global FSHARE
        FSHARE = json.dumps({"Other": d["partner"].get("feedSymbol", "FSHARE")}, separators=(",", ":"))
        self.net = d["network"]
        self.c = d["contracts"]
        self.d = d
        self.dry = a.dry_run
        self.watch = a.watch
        self.silent_after = a.silent_after
        self.reporter_key = a.reporter
        # the watchdog holds no reporter key: it only reads, and freezes through the guardian
        self.reporter = None if a.watch else sh(["stellar", "keys", "address", a.reporter])
        self.caller = a.caller
        self.refresh = a.refresh
        self.codes, self.failed, self.recon_checked = set(), set(), False  # this round's alerts, failed steps
        self.nav_checked = False  # watch: this round's NAV check reached a verdict
        self.partner_ready = True  # the partner's decimals are known (watch: possibly from the cached state)
        self.price_hold = None  # this round's fall that did not reach the oracle (Keeper.push)
        self.nav = None  # this round's fund NAV: {price, ts, stale} (partner, price_check)
        self.req = self.owed = None  # this round's requests, and the USDC redemptions need beyond pending deposits
        self.proposal_open = True  # a valuation is proposed, or not known: nothing is invested meanwhile
        self.propose_every, self.settle_delay = a.propose_every, a.settle_delay
        self.redeem_wait_days, self.tolerance_bps = a.redeem_wait_days, a.tolerance_bps
        self.repropose_every, self.settler, self.max_picks = a.repropose_every, a.settler, a.max_picks
        self.exits_every = a.exits_every
        if a.watch and d.get("settlerThreshold"):  # several people sign the settlements (settle_ms.py)
            if a.settler:
                sys.exit("the deployment's settler is a multisig (settlerThreshold): remove --settler (SETTLER_KEY)")
            self.settler_account = d["settler"]
            self.sign_dir = os.path.dirname(os.path.abspath(a.state)) if a.state else None
        self.allow_stale_nav = a.allow_stale_nav
        if a.allow_stale_nav and self.net != "testnet":
            sys.exit("--allow-stale-nav is for the testnet staging deployment only: refusing on " + self.net)
        self.min_xlm = a.min_xlm
        self.accounts = {r: d.get(r) for r in XLM_ROLES}
        self.targets = allocation_targets(d)
        self._rent = None
        self.state_file = a.state
        self.curator = a.curator
        self.operator = a.operator
        self.sweep_min = int(round(a.sweep_min * ONE))
        self.sweep_every = getattr(a, "sweep_every", 3600)
        self.sweep_max_wait = a.sweep_max_wait
        self.sweep_floor = int(round(min(a.sweep_floor, a.sweep_min) * ONE))
        self.treasury = d.get("treasury")
        self.guardian = a.guardian
        self.cycle_state = a.cycle_state
        self.recon_bps = a.recon_bps
        self.recon_rounds = a.recon_rounds
        if self.net == "mainnet" and (a.curator or a.operator) and a.sweep_min < 1000:
            raise SystemExit("mainnet sweep needs --sweep-min of at least 1000 USDC (one Ethereum mint per dispatch)")
        self.s = {"round": 0, "last_block": 0, "last_log_count": None, "pending": None,
                  "last_pushed": None, "transit": None, "last_ttl": 0, "recon": 0}
        if self.state_file and os.path.exists(self.state_file):
            self.s.update(json.load(open(self.state_file)))
        self.rebind(d["contracts"]["privateCreditAdapter"])
        if not a.watch and d.get("reporter") and d["reporter"] != self.reporter:
            self.log("WARN", f"--reporter {a.reporter} is not the deployment's reporter")
        try:
            self.startup_checks()
        except Exception as e:
            if not a.watch:
                if not isinstance(e, Disagreement):
                    raise
                self.alert("nav.read", f"start-up: {e}")  # a coded alert, not a traceback
                raise SystemExit(1)
            # the watchdog must not go blind on one RPC hiccup: decimals do not change, the last ones read serve
            cached = self.s.get("decimals")
            if cached:
                self.share_dec, self.asset_dec, self.max_age = cached["share"], cached["asset"], cached["max_age"]
                self.log("WARN", f"start-up: {str(e)[:200]}; using the decimals read before "
                                 f"(shares {self.share_dec}, asset {self.asset_dec})")
            else:
                self.partner_ready = False
                self.alert("nav.read", f"start-up: {str(e)[:200]}; no decimals cached: no reconciliation nor "
                                       "NAV check this round")

    # ------------------------------------------------------------ stellar

    def address(self, alias):
        return sh(["stellar", "keys", "address", alias])

    def call(self, source, contract, fn, *args, send=True, once=False):
        """`once`: never sent again on a network error, which does not say whether it landed."""
        cmd = ["stellar", "contract", "invoke", "--network", self.net, "--source", source,
               "--id", contract]
        if not send:
            cmd += ["--send", "no"]
        out = sh(cmd + ["--", fn, *[str(x) for x in args]], tries=1 if once else 4)
        try:
            return json.loads(out) if out else None
        except json.JSONDecodeError:
            return out

    def view(self, contract, fn, *args):
        return self.call(self.caller, contract, fn, *args, send=False)

    def alert(self, code, msg):
        """An ALERT line with its code: scripts/alert.py turns the code into a readable message (docs/ALERTS.md)."""
        self.codes.add(code)
        self.log("ALERT", f"[{code}] {msg}")

    def save(self):
        if self.status_file and self.status:
            # what the daily report shows (scripts/alert.py summary); written every round
            self.status["time"] = int(time.time())
            tmp = self.status_file + ".tmp"
            with open(tmp, "w") as f:
                json.dump(self.status, f, indent=2)
            os.replace(tmp, self.status_file)
        if not self.state_file:
            return
        tmp = self.state_file + ".tmp"
        with open(tmp, "w") as f:
            json.dump(self.s, f, indent=2)
        os.replace(tmp, self.state_file)

    # ------------------------------------------------------------ ethereum

    def rpc(self, url, method, params):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        req = urllib.request.Request(url, body, {"Content-Type": "application/json",
                                                 "User-Agent": "agama-keeper"})
        # public RPCs drop requests now and then: two more tries before the
        # node counts as failed for this call
        for attempt in range(3):
            try:
                res = json.load(urllib.request.urlopen(req, timeout=20))
                break
            except Exception:
                if attempt == 2:
                    raise
                time.sleep(2 * (attempt + 1))
        if "result" not in res or res["result"] is None:
            raise RuntimeError(f"{method}: {str(res.get('error'))[:120]}")
        return res["result"]

    def quorum(self, method, params, urls=None, project=lambda r: r):
        """Same call on every RPC; returns the common result, raises if they
        disagree or fewer than min_rpcs answered."""
        urls = urls or self.t["rpcs"]
        got, failed = {}, []
        for u in urls:
            try:
                got[u] = project(self.rpc(u, method, params))
            except Exception as e:
                failed.append(f"{host(u)} ({type(e).__name__})")
        if len(got) < self.t["min_rpcs"]:
            raise Disagreement(f"{method}: only {len(got)} RPCs answered, need {self.t['min_rpcs']}; "
                               f"failed: {', '.join(failed)}")
        groups = {}
        for u, v in got.items():
            groups.setdefault(json.dumps(v, sort_keys=True), []).append(u)
        if len(groups) == 1:
            return next(iter(got.values())), list(got)
        # The keeper relays a price: one odd RPC stops it (fail-safe). The watchdog only checks and freezes: one odd
        # RPC must not blind it, so it goes with a clear majority of at least min_rpcs and names the others.
        best = max(groups.values(), key=len)
        if not getattr(self, "watch", False) or len(best) < self.t["min_rpcs"] or 2 * len(best) <= len(got):
            raise Disagreement(f"{method}: RPCs disagree: {disagreement(got)}")
        odd = [host(u) for u in got if u not in best]
        self.log("WARN", f"{method}: {len(best)}/{len(got)} RPCs agree; set aside: {', '.join(odd)} "
                         f"({disagreement(got)})")
        return got[best[0]], best

    def eth_call(self, to, data, block, urls):
        r, _ = self.quorum("eth_call", [{"to": to, "data": data}, block], urls)
        return r

    def pin_block(self):
        """pin_block, read again once when the RPCs disagree on the pinned block: a node a block behind or on a
        short-lived fork answers differently for a few seconds. A second disagreement is reported."""
        try:
            return self._pin_block()
        except Disagreement as e:
            self.log("WARN", f"{e}; reading again in {PIN_RETRY_SECS} s")
            time.sleep(PIN_RETRY_SECS)
            return self._pin_block()

    def _pin_block(self):
        """Checks the chain id on every RPC and pins the highest head all of
        them have, minus the confirmations. Returns (number, timestamp, urls)."""
        live, heads = [], []
        for u in self.t["rpcs"]:
            try:
                cid = int(self.rpc(u, "eth_chainId", []), 16)
                if cid != self.t["chain"]:
                    self.alert("rpc.chain", f"fund share: RPC {host(u)} reports chain {cid}, expected "
                                      f"{self.t['chain']}; ignoring it")
                    continue
                heads.append(int(self.rpc(u, "eth_blockNumber", []), 16))
                live.append(u)
            except Exception as e:
                self.log("WARN", f"fund share: RPC {host(u)} unreachable ({type(e).__name__})")
        if heads:  # a lagging RPC must not drag the pinned block back to old state
            median = sorted(heads)[len(heads) // 2]
            for u, h in list(zip(live, heads)):
                if h < median - HEAD_LAG_MAX:
                    self.log("WARN", f"fund share: RPC {host(u)} is {median - h} blocks behind; set aside")
                    live.remove(u)
                    heads.remove(h)
        self.rpc_health(live)
        if len(live) < self.t["min_rpcs"]:
            raise Disagreement(f"only {len(live)} RPCs on chain {self.t['chain']}, need {self.t['min_rpcs']}")
        number = min(heads) - self.t["confirmations"]
        blk, live = self.quorum("eth_getBlockByNumber", [hex(number), False], live,
                                project=lambda r: {k: r[k] for k in ("number", "hash", "timestamp")})
        ts = int(blk["timestamp"], 16)
        if int(blk["number"], 16) != number:
            raise Disagreement(f"block {number}: RPCs returned block {int(blk['number'], 16)}")
        return number, ts, blk["hash"], live, max(heads) - min(heads)

    def rpc_health(self, live, now=None):
        """How many Ethereum RPCs still answer, once per round. rpc.low (urgent): at or under the quorum, one more
        loss and the fund NAV is no longer read (no price, no exits paid). rpc.down: two or more down, or one down
        for RPC_DOWN_ALONE. One RPC missing a single round is only logged (public RPCs drop requests)."""
        now = now or int(time.time())
        rpcs, need = self.t["rpcs"], self.t["min_rpcs"]
        since = self.s.setdefault("rpc_down_since", {})
        for u in rpcs:
            if u in live:
                since.pop(u, None)
            else:
                since.setdefault(u, now)
        if self.s.get("rpc_checked") == self.s["round"]:
            return
        self.s["rpc_checked"] = self.s["round"]
        down = [u for u in rpcs if u not in live]
        if not down:
            return
        names = ", ".join(f"{host(u)} ({(now - since[u]) // 60} min)" for u in down)
        msg = f"{len(live)}/{len(rpcs)} Ethereum RPCs answer (quorum {need}); down: {names}"
        if len(live) <= need:
            self.alert("rpc.low", msg)
        elif len(down) >= 2 or now - since[down[0]] >= RPC_DOWN_ALONE:
            self.alert("rpc.down", msg)
        else:
            self.log("WARN", msg)

    def rebind(self, adapter):
        """After a redeploy the state still lists the asks and receipts of the old adapter. Kept, a sale never
        received by the new one counts as in flight for ever and hides a shortfall of its size."""
        if self.s.get("adapter") == adapter:
            return
        for k in ("asks", "receipts", "receipt_cursor", "transit"):
            self.s.pop(k, None)
        self.s.update(adapter=adapter, transit=None)

    def startup_checks(self):
        """M3: Master Vault and asset decimals, read with the RPC quorum."""
        n, _, _, urls, _ = self.pin_block()
        b = hex(n)
        mv = self.t["master_vault"]
        self.share_dec = int(self.eth_call(mv, "0x" + SEL_DECIMALS, b, urls), 16)
        asset = "0x" + self.eth_call(mv, "0x" + SEL_ASSET, b, urls)[-40:]
        self.asset_dec = int(self.eth_call(asset, "0x" + SEL_DECIMALS, b, urls), 16)
        if not (0 < self.share_dec <= 30 and 0 < self.asset_dec <= 30):
            sys.exit(f"The partner decimals look wrong (shares {self.share_dec}, asset {self.asset_dec}): refusing")
        cfg = self.view(self.c["privateCreditAdapter"], "config")
        if int(cfg["unit_decimals"]) != self.share_dec:
            sys.exit(f"adapter unit_decimals {cfg['unit_decimals']} != Master Vault decimals "
                     f"{self.share_dec}: refusing")
        self.max_age = int(cfg["max_age"])
        self.s["decimals"] = {"share": self.share_dec, "asset": self.asset_dec, "max_age": self.max_age}
        note = "" if (self.share_dec, self.asset_dec) == (6, 6) else " (scaled)"
        self.log("INFO", f"partner: chain {self.t['chain']}, {len(urls)}/{len(self.t['rpcs'])} RPCs agree, "
                         f"Master Vault decimals {self.share_dec}, asset decimals {self.asset_dec}{note}")
        if self.reporter and not self.view(self.c["oracle"], "is_reporter", "--reporter", self.reporter):
            self.alert("oracle.reporter", f"{self.reporter_key} is not an allowed reporter on the oracle")

    def read_partner(self):
        """One consistent read at a pinned block: (price 7 dp, log count, NAV
        timestamp, block number, block timestamp)."""
        number, bts, bhash, urls, spread = self.pin_block()
        if number < self.s["last_block"]:
            raise Disagreement(f"pinned block {number} is older than the last seen {self.s['last_block']}")
        age = int(time.time()) - bts
        if age > BLOCK_MAX_AGE:
            raise Disagreement(f"pinned block {number} is {age} s old (max {BLOCK_MAX_AGE})")
        b = hex(number)
        mv = self.t["master_vault"][2:].lower().rjust(64, "0")
        n = int(self.eth_call(self.t["oracle"], "0x" + SEL_LOG_COUNT + mv, b, urls), 16)
        nav_ts = None
        if n:
            out = self.eth_call(self.t["oracle"], "0x" + SEL_WEEKLY_NAV + mv + (n - 1).to_bytes(32, "big").hex(),
                                b, urls)
            week, nav_ts, nav = check_nav_layout(out, bts)
        shares = 10 ** self.share_dec
        assets = int(self.eth_call(self.t["master_vault"], "0x" + SEL_CONVERT_TO_ASSETS +
                                   shares.to_bytes(32, "big").hex(), b, urls), 16)
        price = assets * ONE // 10 ** self.asset_dec  # per whole share, oracle 7 dp
        self.log("INFO", f"fund share: block {number} ({bhash[:10]}, {age} s old, head spread {spread}) on "
                         f"{len(urls)} RPCs: price {price / ONE:.7f}, NAV log {n}"
                         + (f", last NAV week {week} at {nav_ts}" if n else ""))
        return price, n, nav_ts, number, bts

    # ------------------------------------------------------------ steps

    def partner(self):
        try:
            price, n, nav_ts, number, bts = self.read_partner()
        except Disagreement as e:
            self.s["pending"] = None  # consecutive confirmation broken
            self.alert("nav.read", f"fund share: not relaying: {e}")
            return
        self.s["last_block"] = number
        # The on-chain timestamp is the relay's, so max_age alone cannot see a
        # NAV the partner stopped updating: refuse to relay past the partner's own staleness.
        nav_age = None if nav_ts is None else bts - nav_ts
        if nav_age is None or nav_age > NAV_MAX_AGE:
            msg = f"fund share: the partner's last fund NAV is {'missing' if nav_age is None else f'{nav_age // 86400} days old'}"
            if not self.allow_stale_nav:
                self.alert("nav.stale", msg + "; not relaying (the vault freezes once the feed passes max_age)")
                return
            self.log("WARN", msg + "; relaying anyway (--allow-stale-nav)")
        self.nav = {"price": price, "ts": nav_ts, "stale": nav_age is None or nav_age > NAV_MAX_AGE}
        ts = min(bts, int(time.time()) - 5)
        self.push(FSHARE, "fund share", price, ts, n, number)

    def push(self, feed, name, price, ts, log_count, block):
        oracle = self.c["oracle"]
        if self.view(oracle, "is_halted", "--asset", feed):
            self.alert("feed.halted", f"{name}: feed halted, vault frozen; owner must pause, book any write-off, "
                              "force_price, unpause")
            return
        last = self.view(oracle, "lastprice", "--asset", feed)
        if not last:
            self.alert("feed.empty", f"{name}: feed has no price yet; the owner opens it with force_price")
            return
        lp, lt = int(last["price"]), int(last["timestamp"])
        # a rise proposed earlier and not confirmed yet also dates the feed (oracle v2)
        prop = self.view(oracle, "pending_price", "--asset", feed)
        if prop:
            lt = max(lt, int(prop["timestamp"]))
        if ts <= lt:
            self.log("INFO", f"{name}: relay timestamp {ts} not after the last price's {lt}; nothing to push")
            return
        new_log = self.s["last_log_count"] is not None and log_count > self.s["last_log_count"]
        moved_bp = abs(price - lp) * BPS >= lp
        due = time.time() - lt >= self.refresh
        if not (moved_bp or new_log or due):
            self.log("INFO", f"{name}: {price / ONE:.7f} vs on-chain {lp / ONE:.7f} (< 1 bp, no new NAV, "
                             f"last push {int(time.time()) - lt} s ago); nothing to push")
            self.s["pending"] = None
            self.s["last_log_count"] = log_count
            return
        max_dev = int(self.view(oracle, "feed_config", "--asset", feed)["max_deviation_bps"])
        dev = (price - lp) * BPS / lp
        floor = max(lp, self.s["last_pushed"] or 0)
        needs_confirm = price < floor or abs(dev) > 0.8 * max_dev
        if needs_confirm:
            p = self.s["pending"]
            if not (p and p["price"] == price and p["round"] == self.s["round"] - 1 and block > p["block"]):
                if not (p and p["price"] == price and block <= p["block"]):
                    self.s["pending"] = {"price": price, "round": self.s["round"], "block": block}
                else:
                    self.s["pending"]["round"] = self.s["round"]  # same block: wait for a newer one
                kind = "fall" if price < floor else "large move"
                self.alert("price.held", f"{name}: {kind} {lp / ONE:.7f} -> {price / ONE:.7f} ({dev:+.1f} bps, bound "
                                  f"{max_dev}); held until the next round reads the same value at a newer block")
                return
            self.alert("price.move", f"{name}: {dev:+.1f} bps move to {price / ONE:.7f} confirmed on two rounds; pushing"
                              + (" (past the bound: the feed will halt)" if abs(dev) > max_dev else ""))
        self.s["pending"] = None
        why = "moved" if moved_bp else "new NAV" if new_log else "refresh"
        if self.dry:
            self.log("INFO", f"{name}: DRY-RUN would push {price / ONE:.7f} @ {ts} ({why}, {dev:+.2f} bps)")
            self.s["last_log_count"] = log_count
            return
        try:
            self.call(self.reporter_key, oracle, "set_price", "--reporter", self.reporter,
                      "--asset", feed, "--price", price, "--timestamp", ts)
        except Exception as err:
            if price < lp:
                # the price in force is above the NAV just read: no valuation is proposed against it
                self.price_hold = (f"{name} fall to {price / ONE:.7f} not on the oracle yet "
                                   f"(in force {lp / ONE:.7f})")
            if "#4009" in str(err):
                self.alert("feed.halted", f"{name}: feed is halted; the vault is frozen until the owner "
                                  "confirms a price with force_price")
                return
            if "#4016" in str(err):
                self.log("INFO", f"{name}: last push too recent for the oracle's min_interval; next round"
                         + ("; the valuation waits for it" if price < lp else ""))
                return
            if "#4015" in str(err):
                self.alert("price.source_old", f"{name}: source timestamp {ts} older than the oracle's max_source_age "
                                  "(pinned block too old?)")
                return
            raise
        self.s["last_pushed"] = price
        self.s["last_log_count"] = log_count
        # A move past the window bound halts the feed (the vault freezes) instead
        # of being refused, so the push succeeds either way: check.
        if self.view(oracle, "is_halted", "--asset", feed):
            self.alert("feed.halted", f"{name}: {price / ONE:.7f} moved past the bound; feed halted, vault "
                              "frozen; owner must pause, book any write-off, force_price, unpause")
            return
        prop = self.view(oracle, "pending_price", "--asset", feed)
        if prop and int(prop["price"]) == price:
            self.log("INFO", f"{name}: proposed {price / ONE:.7f} @ {ts} ({why}): a rise applies once the "
                             "watchdog confirms it against the fund's NAV")
            return
        self.log("INFO", f"{name}: pushed {price / ONE:.7f} @ {ts} ({why})")

    def bond_relay(self):
        """Relays the Etherfuse bond price (USD per token) to the bond feed. Etherfuse is trusted on its own price
        (docs/NAV_PROTECTION.md): the median of its FX providers, pushed when it moves 1 bp or the refresh is due.
        Skipped while the feed is not opened by the owner (the adapter holds nothing)."""
        bond = self.d.get("bond")
        if not bond:
            return
        feed = json.dumps({"Stellar": bond})
        oracle = self.c["oracle"]
        last = self.view(oracle, "lastprice", "--asset", feed)
        if not last:
            self.log("INFO", "bond: feed not opened (force_price by the owner before any capital)")
            return
        if self.view(oracle, "is_halted", "--asset", feed):
            self.alert("bond.halted", "bond: feed halted, the vault is frozen; owner must reprice it")
            return
        try:
            price, ts, n = bond_quote(self.d.get("bondSymbol") or "CETES")
        except BondQuote as e:
            if not e.code:
                self.log("WARN", f"bond: {e}; next round")
            else:
                self.alert(e.code, f"bond: {e}: not pushed")
            return
        now = int(time.time())
        lp, lt = int(last["price"]), int(last["timestamp"])
        if ts <= lt:
            self.log("INFO", f"bond: source time {ts} not after the last price's; nothing to push")
            return
        moved = abs(price - lp) * BPS >= lp * self.bond_move_bps
        if not moved and now - lt < self.refresh:
            self.log("INFO", f"bond: {price / ONE:.7f} vs on-chain {lp / ONE:.7f} (< {self.bond_move_bps} bp); nothing to push")
            return
        if self.dry:
            self.log("INFO", f"bond: DRY-RUN would push {price / ONE:.7f} @ {ts}")
            return
        try:
            self.call(self.reporter_key, oracle, "set_price", "--reporter", self.reporter, "--asset", feed,
                      "--price", price, "--timestamp", ts)
        except Exception as err:
            if "#4016" in str(err):
                self.log("INFO", "bond: last push too recent for the oracle's min_interval; next round")
                return
            raise
        if self.view(oracle, "is_halted", "--asset", feed):
            self.alert("bond.halted", f"bond: {price / ONE:.7f} moved past the bound; feed halted, vault frozen")
            return
        if self.view(oracle, "pending_price", "--asset", feed):
            self.alert("bond.config", "bond: the rise waits for a confirmer: the bond feed should be trusted "
                              "(set_guard confirm false)")
            return
        self.log("INFO", f"bond: pushed {price / ONE:.7f} @ {ts} ({n} Etherfuse sources)")

    def sweep(self):
        if not (self.curator and self.operator):
            return
        if self.proposal_open:
            self.log("INFO", "sweep: a valuation is being settled, nothing moves")
            return
        if self.owed is None:
            self.log("INFO", "sweep: redemptions or NAV unknown this round, USDC stays")
            return
        a = self.c["privateCreditAdapter"]
        free, reserve = self.allocatable()
        plan = self.split(free)
        amount = sum(x for _, x in plan)
        # One decision per --sweep-every (1 h). Batching saves the Ethereum transactions each investment costs; the
        # partner fills on its own schedule anyway (docs/MAINNET.md, "Investing cadence").
        now = time.time()
        last = self.s.get("sweep_at") or 0
        go = self.sweep_ready("allocate", amount, now)  # also when no decision is due: the waiting time runs
        if now - last < self.sweep_every:
            self.log("INFO", f"sweep: {max(amount, 0) / ONE:,.2f} USDC to invest above the {reserve / ONE:,.2f} USDC "
                             f"reserve; next decision in {(self.sweep_every - (now - last)) / 60:.0f} min")
        else:
            self.s["sweep_at"] = now
            if go:
                waits = self.s["sweep_since"]
                if amount < self.sweep_min:  # its wait is over for the CCTP leg too; saved before anything is sent
                    waits["dispatch"] = min(waits["allocate"], waits.get("dispatch", now))
                    self.save()
                for to, part in plan:
                    if self.send_or_skip("allocate", self.curator, self.c["allocationEngine"], "allocate",
                                         "--adapter", to, "--amount", part, amount=part, to=self.adapter_name(to)):
                        waits.pop("allocate", None)
            else:
                self.log("INFO", f"sweep: {max(amount, 0) / ONE:,.2f} USDC above the {reserve / ONE:,.2f} USDC reserve: "
                                 + self.sweep_wait("allocate", amount, now))
        idle = int(self.view(self.d["usdc"], "balance", "--id", a)) - int(self.view(a, "unbooked"))
        short = max(0, self.owed - int(self.view(self.c["vault"], "liquid_assets")))
        if short:  # what redemptions need stays withdrawable on the adapter
            idle = min(idle, int(self.view(a, "available")) - short)
        idle = max(idle, 0)
        idle -= idle % 10  # CCTP moves whole 6-decimal units
        if self.sweep_ready("dispatch", idle, now):
            if self.send_or_skip("dispatch", self.operator, a, "dispatch", "--amount", idle, amount=idle):
                self.s["sweep_since"].pop("dispatch", None)
        else:
            self.log("INFO", f"sweep: adapter idle {idle / ONE:,.2f} USDC: " + self.sweep_wait("dispatch", idle, now))

    def sweep_ready(self, leg, amount, now):
        """Whether `amount` leaves now: --sweep-min at once, or --sweep-floor once something has been waiting for
        --sweep-max-wait. The start of the wait is in the state file."""
        since = self.s.setdefault("sweep_since", {})
        if amount < self.sweep_floor:
            since.pop(leg, None)
            return False
        start = since.setdefault(leg, now)
        return amount >= self.sweep_min or now - start >= self.sweep_max_wait

    def sweep_wait(self, leg, amount, now):
        if amount < self.sweep_floor:
            return f"under the {self.sweep_floor / ONE:,.0f} USDC floor, stays"
        left = max(0, self.sweep_max_wait - (now - self.s["sweep_since"][leg]))
        return f"under {self.sweep_min / ONE:,.0f}, leaves once it reaches that or in {left / 3600:.1f} h at most"

    def allocatable(self):
        """(USDC the sweep can allocate, the reserve kept): the vault's free USDC less what the pending redemptions
        need beyond the pending deposits, above the engine's reserve floor (a share of the value)."""
        engine = self.c["allocationEngine"]
        deployed = int(self.view(engine, "total_value"))
        liquid = int(self.view(self.c["vault"], "liquid_assets"))
        floor = int(self.view(engine, "reserve_floor_bps"))
        reserve = -(-floor * (liquid + deployed) // BPS)
        return liquid - self.owed - reserve, reserve

    def split(self, free):
        """[(adapter, USDC)] for `free` USDC: the adapters furthest under their target share of the value first.
        Nothing is ever sold to rebalance; new deposits close the gaps. A part under --sweep-floor stays."""
        if free <= 0:
            return []
        value = {name: int(self.view(self.c[name], "total_value")) for name in self.targets}
        engine = int(self.view(self.c["allocationEngine"], "total_value"))
        total = engine + int(self.view(self.c["vault"], "liquid_assets")) - self.owed
        gaps = sorted(((total * bps // BPS - value[name], name) for name, bps in self.targets.items()), reverse=True)
        plan = []
        for gap, name in gaps:
            part = min(gap, free)
            if part >= self.sweep_floor:
                plan.append((self.c[name], part))
                free -= part
        return plan

    def adapter_name(self, adapter):
        return next((n for n, x in self.c.items() if x == adapter), adapter)

    def check_adapters(self):
        """The engine holds the adapters of the deployment file, each with a cap at or above its target."""
        engine = self.c["allocationEngine"]
        listed = self.view(engine, "adapters")
        unknown = [x for x in listed if x not in self.c.values()]
        if unknown:
            self.alert("adapter.unknown", f"adapters registered but not in the deployment file: {', '.join(unknown)}")
        for name, bps in self.targets.items():
            if not bps:
                continue
            cap = int(self.view(engine, "adapter_info", "--adapter", self.c[name])["cap_bps"]) if self.c[name] in listed else 0
            if cap < bps:
                self.alert("adapter.cap", f"{name}: target {bps / 100:.0f}% of the value, cap {cap / 100:.0f}%")

    def send_or_skip(self, step, source, contract, fn, *args, amount, to=None):
        step = f"{step} to {to}" if to else step
        try:
            self.call(source, contract, fn, *args, send=False)
        except RuntimeError as e:
            self.log("INFO", f"sweep/{step}: {amount / ONE:.2f} USDC refused in simulation "
                             f"({str(e).strip().splitlines()[-1][:160]})")
            return False
        if self.dry:
            self.log("INFO", f"sweep/{step}: DRY-RUN would move {amount / ONE:.2f} USDC")
            return False
        self.call(source, contract, fn, *args)
        self.log("INFO", f"sweep/{step}: {amount / ONE:.2f} USDC")
        return True

    def health(self):
        a = self.c["privateCreditAdapter"]
        checks = [("valuation", self.check_valuation), ("mode", self.check_mode),
                  ("adapters", self.check_adapters), ("feed", self.check_feed),
                  ("loss budget", lambda: self.check_loss_budget(a)), ("unbooked", lambda: self.check_unbooked(a)),
                  ("in transit", lambda: self.check_transit(a)), ("XLM balances", self.check_xlm), ("network rent", self.check_rent)]
        for name, fn in checks:
            try:
                fn()
            except Exception as e:
                msg = str(e).strip().splitlines()[-1][:200] if str(e).strip() else type(e).__name__
                if "unrecognized subcommand" in str(e):
                    self.log("WARN", f"health/{name}: deployed contract lacks this view; check skipped")
                else:
                    self.alert("health.error", f"health/{name}: {msg}")

    def check_valuation(self):
        try:
            ta = int(self.view(self.c["vault"], "total_assets"))
            live = int(self.view(self.c["vault"], "live_valuation"))
            liquid = int(self.view(self.c["vault"], "liquid_assets"))
        except RuntimeError as e:
            self.alert("vault.valuation", f"vault valuation failing: {str(e).splitlines()[-1][:200]}")
            return
        self.log("INFO", f"vault: total {ta / ONE:,.2f} USDC settled, {live / ONE:,.2f} live, liquid {liquid / ONE:,.2f}")
        self.status.update(total=ta / ONE, liquid=liquid / ONE)
        try:
            self.status["supply"] = int(self.view(self.c["vault"], "total_supply")) / ONE
        except RuntimeError:
            pass

    def check_feed(self):
        if self.view(self.c["oracle"], "is_halted", "--asset", FSHARE):
            self.alert("feed.halted", "fund share feed is halted")
            return
        last = self.view(self.c["oracle"], "lastprice", "--asset", FSHARE)
        if not last:
            self.alert("feed.empty", "fund share feed has no price")
            return
        age = int(time.time()) - int(last["timestamp"])
        self.status.update(price=int(last["price"]) / ONE, price_age=age)
        msg = f"fund share price age {age} s ({100 * age / self.max_age:.1f}% of max_age {self.max_age} s)"
        if age > 0.8 * self.max_age:
            self.alert("price.age", msg)
        else:
            self.log("INFO", msg)

    def check_loss_budget(self, a):
        start, used = self.view(a, "loss_window")
        used = int(used)
        bps = int(self.view(a, "loss_budget_bps"))
        budget = int(self.view(a, "total_value")) * bps // BPS
        share = used / budget if budget else (1.0 if used else 0.0)
        msg = (f"loss budget: {used / ONE:.4f} of {budget / ONE:.4f} USDC used ({100 * share:.0f}%) "
               f"in the window from {start}")
        if share > 0.8:
            self.alert("loss.budget", msg)
        else:
            self.log("INFO", msg)

    def check_unbooked(self, a):
        u = int(self.view(a, "unbooked"))
        if u > 0:
            self.alert("adapter.unbooked", f"adapter holds {u / ONE:.2f} unbooked USDC (received, not booked)")
        else:
            self.log("INFO", "unbooked: 0")

    def check_transit(self, a):
        v = int(self.view(a, "in_transit"))
        t = self.s["transit"]
        now = int(time.time())
        if not t or t["value"] != v:
            self.s["transit"] = t = {"value": v, "since": now}
        stuck = now - t["since"]
        if v > 0 and stuck > TRANSIT_STUCK:
            self.alert("transit.stuck", f"in_transit {v / ONE:.2f} USDC unchanged for {stuck // 3600} h")
        else:
            self.log("INFO", f"in_transit {v / ONE:.2f} USDC, unchanged for {stuck // 60} min")

    def check_xlm(self):
        """Every account that signs for the vault: the settler runs dry as easily as the reporter."""
        low, seen = [], {}
        for role in XLM_ROLES:
            acc = self.accounts.get(role) or (self.reporter if role == "reporter" else None)
            if not acc or acc in seen:
                continue
            out = sh(["stellar", "ledger", "entry", "fetch", "account", "--network", self.net, "--account", acc])
            seen[acc] = bal = int(json.loads(out)["entries"][0]["val"]["account"]["balance"]) / ONE
            self.status.setdefault("xlm", {})[role] = bal
            if bal < self.min_xlm:
                low.append(f"{role} {bal:,.2f}")
        if low:
            self.alert("xlm.low", f"under {self.min_xlm:,.0f} XLM: {', '.join(low)}")
        else:
            self.log("INFO", f"XLM balances all above {self.min_xlm:,.0f}: "
                             + ", ".join(f"{r} {b:,.0f}" for r, b in self.status.get("xlm", {}).items()))

    def rent(self):
        """(rent in stroops per KB, network state / its target), read once per round."""
        if self._rent is None:
            out = sh(["stellar", "network", "settings", "--internal", "--network", self.net, "--output", "json"])
            self._rent = rent_rate(json.loads(out))
        return self._rent

    def check_rent(self):
        rate, fill = self.rent()
        msg = f"network state at {fill * 100:.1f}% of its target, rent {rate:,.0f} stroops/KB ({rate / RENT_FLOOR:,.0f}x the floor)"
        # testnet sits above its target at times: normal there, and nothing to do about it
        if fill >= RENT_WARN_FILL and self.net != "testnet":
            self.alert("network.rent", msg)
        else:
            self.log("INFO", msg)

    # ------------------------------------------------------------ reconciliation

    def in_flight_units(self):
        """Units that left the Safe's balance for a redemption whose USDC has not reached the adapter
        yet: from the ask's posting (the shares sit in the matching engine's escrow) to the receipt."""
        if not self.cycle_state or not os.path.exists(self.cycle_state):
            return 0
        try:
            r = json.load(open(self.cycle_state)).get("redeem")
        except ValueError:
            self.alert("recon.state", "reconcile: cycle state unreadable; nothing counted in flight")
            return 0
        if r and (r.get("posted") or r.get("ausd") is not None) and not r.get("received"):
            age = int(time.time()) - int(r.get("since") or time.time())
            if age > IN_FLIGHT_MAX:
                self.alert("recon.flight", f"reconcile: a redemption of {int(r['units']) / 10 ** self.share_dec:,.6f} units "
                                  f"has been in flight for {age // 3600} h: check the cycle state")
            return int(r["units"])
        return 0

    def update_receipts(self):
        """The adapter's redemption_received events since the last round (Soroban RPC getEvents), kept as
        (units, ledger time) until an ask claims them. Read before the adapter's units, so a receipt landing
        between the two reads shows as a surplus on the Safe, never as a gap."""
        url = activity.RPC[self.net]
        cur = self.s.get("receipt_cursor")
        if cur is None:
            cur = int(activity.rpc(url, "getHealth", {})["oldestLedger"])
        raw, cur, _ = activity.fetch(url, self.c["privateCreditAdapter"], cur)
        got = self.s.setdefault("receipts", [])
        if raw:
            vals = activity.decode([e["topic"][0] for e in raw] + [e["value"] for e in raw])
            n = len(raw)
            for i, ev in enumerate(raw):
                # receive_redemption (CCTP) or settle_redemption (the operator pays in): units leave the adapter
                if vals[i].get("symbol") not in ("redemption_received", "redemption_settled"):
                    continue
                f = {kv["key"]["symbol"]: next(iter(kv["val"].values())) for kv in vals[n + i].get("map", [])}
                when = calendar.timegm(time.strptime(ev["ledgerClosedAt"], "%Y-%m-%dT%H:%M:%SZ"))
                got.append({"units": int(f["units"]), "time": when})
        self.s["receipt_cursor"] = cur
        now = int(time.time())
        self.s["receipts"] = [r for r in got if now - r["time"] < RECEIPT_KEEP]

    def chain_in_flight(self, number, urls, now=None, raw_gap=0):
        """Units out of the Safe for asks whose USDC has not reached the adapter, read from Ethereum: the
        watchdog's view (it cannot see the keeper's cycle state). Every ask the Safe posted (OrderPosted, scanned
        incrementally up to the pinned block) counts in full while it is open (the shares sit in the engine's
        escrow), filled (AUSD, USDC or a CCTP burn on the way) or cancelled after a part fill (the filled part),
        until the adapter's redemption_received for its units, later than the post, is seen. Raises when any read
        fails: no verdict rather than a count of 0 (a false freeze) or a guess.

        The first scan finds past asks too, some received before the Soroban RPC's 7-day event window or by a
        retired adapter. On that first pass, filled asks with no receipt in view count only as far as the
        Safe/adapter gap seen now (`raw_gap`, units less shares) explains them, newest first; the rest are
        history."""
        now = now or int(time.time())
        eng = self.t.get("engine")
        if not eng:
            raise Disagreement("partner.matchingEngine is not set: asks in flight cannot be read from Ethereum")
        topic = "0x" + self.treasury["safe"][2:].lower().rjust(64, "0")
        asks = self.s.setdefault("asks", {})
        last = self.s.get("ask_block")
        start = max(0, number - ASK_LOOKBACK_BLOCKS) if last is None else last + 1
        missed = {u: 0 for u in urls}
        while start <= number:
            end = min(number, start + (LOG_CHUNK_LIVE if number - start < LOG_CHUNK_LIVE else LOG_CHUNK) - 1)
            # an RPC that refuses the range (drpc free: 100 blocks, nodies: 50) or keeps failing drops out after two
            # missed chunks; the rest must still be at least min_rpcs and agree
            ask = [u for u in urls if missed[u] < 2]
            q = [{"address": eng, "fromBlock": hex(start), "toBlock": hex(end), "topics": [ORDER_POSTED, topic]}]
            proj = lambda r: sorted([lg["transactionHash"], lg["logIndex"], lg["data"]] for lg in r)  # noqa: E731
            try:
                logs, got = self.quorum("eth_getLogs", q, ask, project=proj)
            except Disagreement:  # free RPCs rate-limit bursts: once more after a pause, with every RPC
                time.sleep(PIN_RETRY_SECS)
                ask = list(urls)
                logs, got = self.quorum("eth_getLogs", q, ask, project=proj)
            for u in ask:
                missed[u] = 0 if u in got else missed[u] + 1
            for _, _, data in logs:
                w = [int(data[2 + 64 * i:2 + 64 * (i + 1)], 16) for i in range((len(data) - 2) // 64)]
                if len(w) >= 10 and w[1] == ORDER_ASK:
                    asks.setdefault("0x%064x" % w[0], {"units": w[4], "expiry": w[8],
                                                       "boot": not self.s.get("ask_boot_done")})
            self.s["ask_block"] = end  # saved per chunk: a failed chunk is read again next round
            start = end + 1
        self.s["ask_boot_done"] = True
        total, receipts, boot = 0, self.s.setdefault("receipts", []), []
        for h, a in sorted(asks.items(), key=lambda kv: kv[1].get("posted", 0)):
            out = self.eth_call(eng, "0x" + SEL_POSTED_ORDERS + h[2:], hex(number), urls)
            w = [int(out[2 + 64 * i:2 + 64 * (i + 1)], 16) for i in range(4)]
            status, remaining = w[2], w[3]
            a["posted"] = a.get("posted") or w[1]
            pending = a["units"] - remaining if status == ST_CANCELLED else a["units"]
            if pending <= 0:
                del asks[h]  # cancelled unfilled: the shares are back in the Safe
                continue
            if status in (ST_FILLED, ST_CANCELLED):
                hit = next((r for r in receipts if r["units"] in (a["units"], pending)
                            and r["time"] >= a["posted"]), None)
                if hit:
                    receipts.remove(hit)
                    del asks[h]
                    self.log("INFO", f"reconcile: ask {h[:10]} of {a['units'] / 10 ** self.share_dec:,.6f} units "
                                     f"received on Stellar")
                    continue
            if a.pop("boot", False) and status == ST_FILLED:
                boot.append((h, a))
                continue
            if now > a["expiry"] + IN_FLIGHT_MAX:
                self.alert("recon.flight", f"reconcile: ask {h[:10]} of {pending / 10 ** self.share_dec:,.6f} units "
                                           f"(status {status}) is still in flight {(now - a['expiry']) // 3600} h "
                                           "past its expiry: check the order and the CCTP return")
            total += pending
        left = raw_gap - total
        for h, a in sorted(boot, key=lambda x: -x[1]["posted"]):
            if a["units"] <= left + 1:
                left -= a["units"]
                total += a["units"]
                self.log("INFO", f"reconcile: ask {h[:10]} filled before the first scan, not received yet: in flight")
            else:
                del asks[h]
                self.log("INFO", f"reconcile: ask {h[:10]} filled before the first scan and already settled: history")
        return total

    def in_flight(self, number, urls, raw_gap=0):
        """Units counted in flight: the keeper's cycle state when it has one (cross-checked against Ethereum),
        else (the watchdog) the asks read from Ethereum."""
        has_file = bool(self.cycle_state and os.path.exists(self.cycle_state))
        chain = None
        try:
            chain = self.chain_in_flight(number, urls, raw_gap=raw_gap)
        except Exception as e:
            if not has_file:
                raise
            self.log("WARN", f"reconcile: asks in flight not read from Ethereum ({str(e)[:160]}); cycle state only")
        if not has_file:
            return chain
        flight = self.in_flight_units()
        if chain is not None and chain != flight:
            self.log("WARN", f"reconcile: in flight per the cycle state {flight / 10 ** self.share_dec:,.6f} units, "
                             f"per Ethereum {chain / 10 ** self.share_dec:,.6f}")
        return flight

    def reconcile(self):
        self.recon_checked = False
        if not self.treasury:
            return
        safe = self.treasury["safe"]
        # Stellar first, then Ethereum: a subscription is filled on Ethereum before it is booked on Stellar, so
        # in this order a fill landing between the two reads shows as a surplus on the Safe, never as a gap.
        if self.t.get("engine"):
            try:
                self.update_receipts()
            except Exception as e:  # the asks filled stay in flight: a surplus at worst, never a false gap
                self.log("WARN", f"reconcile: redemption receipts not read ({str(e)[:160]})")
        units = int(self.view(self.c["privateCreditAdapter"], "units"))
        number, bts, _, urls, _ = self.pin_block()
        age = int(time.time()) - bts
        if age > BLOCK_MAX_AGE or number < self.s["last_block"]:
            # old state can show fewer shares (a false freeze) or more (a hidden gap): no verdict this round
            self.log("WARN", f"reconcile: pinned block {number} is {age} s old (last seen {self.s['last_block']}); "
                             f"skipped this round")
            return
        data = "0x" + SEL_BALANCE_OF + safe[2:].lower().rjust(64, "0")
        shares = int(self.eth_call(self.t["master_vault"], data, hex(number), urls), 16)
        try:
            flight = self.in_flight(number, urls, raw_gap=units - shares)
        except Exception as e:
            # an ask not counted would look like a gap (a false freeze): no verdict this round
            self.log("WARN", f"reconcile: asks in flight unknown ({str(e)[:200]}); no verdict this round")
            return
        self.recon_checked = True
        expected = units - flight
        gap = expected - shares
        self.status.update(safe_shares=shares / 10 ** self.share_dec, adapter_units=units / 10 ** self.share_dec,
                           in_flight=flight / 10 ** self.share_dec)
        what = (f"Safe holds {shares / 10 ** self.share_dec:,.6f} shares, adapter claims "
                f"{units / 10 ** self.share_dec:,.6f} units" + (f" ({flight / 10 ** self.share_dec:,.6f} in flight)"
                                                                 if flight else ""))
        if gap * BPS <= expected * self.recon_bps or gap <= 1:
            if -gap * BPS > max(expected, 1) * self.recon_bps:
                self.log("WARN", f"reconcile: {what}: surplus on the Safe (the adapter undervalues)")
            elif gap > 1 and gap * BPS > expected * RECON_NOTICE_BPS:
                # a pinned block can still predate a fill booked since: alert only when it lasts
                self.s["recon_small"] = self.s.get("recon_small", 0) + 1
                msg = (f"reconcile: {what}: small gap, under the freeze threshold "
                       f"(round {self.s['recon_small']})")
                if self.s["recon_small"] >= RECON_ALERT_ROUNDS:
                    self.alert("recon.small", msg)
                else:
                    self.log("WARN", msg + "; alerts if it lasts")
                self.s["recon"] = 0
                return
            else:
                self.log("INFO", f"reconcile: {what}: ok")
            self.s["recon"] = 0
            self.s["recon_small"] = 0
            return
        self.s["recon"] += 1
        self.s["recon_small"] = 0
        msg = (f"reconcile: {what}: the adapter claims {gap / 10 ** self.share_dec:,.6f} more "
               f"than the Safe holds (round {self.s['recon']}/{self.recon_rounds})")
        if self.s["recon"] >= min(RECON_ALERT_ROUNDS, self.recon_rounds):
            self.alert("recon.gap", msg)
        else:
            self.log("WARN", msg + "; alerts if it lasts")
        if self.s["recon"] >= self.recon_rounds:
            self.freeze(f"Safe/adapter gap {gap / 10 ** self.share_dec:,.6f} units")

    def freeze(self, why):
        """The guardian stops everything it can stop; it cannot resume anything."""
        if not self.guardian:
            self.alert("freeze.needed", f"freeze needed ({why}): the guardian watchdog freezes if the gap lasts; "
                              "else the owner pauses")
            return
        g = sh(["stellar", "keys", "address", self.guardian])
        steps = [(self.c["oracle"], "halt", "--guardian", g, "--asset", FSHARE),
                 (self.c["allocationEngine"], "guardian_pause", "--guardian", g),
                 (self.c["vault"], "guardian_pause", "--guardian", g)]
        for cid, fn, *args in steps:
            if self.dry:
                self.alert("freeze.dry", f"freeze: DRY-RUN would call {fn} on {cid[:8]}")
                continue
            try:
                self.call(self.guardian, cid, fn, *args)
                self.alert("freeze.done", f"freeze: {fn} on {cid[:8]} ({why}); the owner resumes")
            except RuntimeError as e:
                self.alert("freeze.failed", f"freeze: {fn} on {cid[:8]} failed: {str(e).strip()[-200:]}")

    def ttl(self):
        age = time.time() - self.s["last_ttl"]
        if age < 86_400:
            return
        # each pass leaves 60 days: while the network's rent is out of proportion, wait, down to 30 days left
        if age < TTL_DEFER:
            try:
                rate, _ = self.rent()
            except Exception as e:
                self.log("WARN", f"ttl: rent unknown, extending anyway: {str(e).strip()[-120:]}")
            else:
                if rate > RENT_HIGH:
                    self.log("INFO", f"ttl: rent {rate / RENT_FLOOR:,.0f}x the floor, extension put off")
                    return
        hashes = {}
        ok = True
        for name, cid in self.c.items():
            try:
                out = sh(["stellar", "ledger", "entry", "fetch", "contract-data", "--network", self.net,
                          "--contract", cid, "--instance"])
                e = json.loads(out)["entries"][0]
                wasm = e["val"]["contract_data"]["val"]["contract_instance"]["executable"]["wasm"]
                hashes.setdefault(wasm, []).append(name)
                if self.dry:
                    self.log("INFO", f"ttl: DRY-RUN would extend {name} instance (live until ledger "
                                     f"{e.get('liveUntilLedgerSeq')})")
                    continue
                sh(["stellar", "contract", "extend", "--network", self.net, "--source", self.caller,
                    "--id", cid, "--ledgers-to-extend", str(TTL_LEDGERS), "--ttl-ledger-only"])
                self.log("INFO", f"ttl: extended {name} instance by 60 days")
            except Exception as e:
                ok = False
                self.alert("ttl.failed", f"ttl: {name} instance: {str(e).strip()[-200:]}")
        for wasm, names in hashes.items():
            try:
                if self.dry:
                    self.log("INFO", f"ttl: DRY-RUN would extend Wasm {wasm[:12]}.. ({', '.join(names)})")
                    continue
                sh(["stellar", "contract", "extend", "--network", self.net, "--source", self.caller,
                    "--wasm-hash", wasm, "--ledgers-to-extend", str(TTL_LEDGERS), "--ttl-ledger-only"])
                self.log("INFO", f"ttl: extended Wasm {wasm[:12]}.. ({', '.join(names)}) by 60 days")
            except Exception as e:
                ok = False
                self.alert("ttl.failed", f"ttl: Wasm {wasm[:12]}..: {str(e).strip()[-200:]}")
        if ok and not self.dry:
            self.s["last_ttl"] = time.time()

    def liveness(self):
        """Watchdog: the keeper re-pushes the fund share price at least every --refresh, so a price older than
        --silent-after means the keeper (or its reporter key) has stopped, whatever the reason."""
        oracle = self.c["oracle"]
        if self.view(oracle, "is_halted", "--asset", FSHARE):
            self.alert("feed.halted", "watch: the fund share feed is halted: the vault is frozen until the owner acts")
            return
        last = self.view(oracle, "lastprice", "--asset", FSHARE)
        if not last:
            self.alert("feed.empty", "watch: the fund share feed has no price")
            return
        age = int(time.time()) - int(last["timestamp"])
        if age > self.silent_after:
            self.alert("keeper.down", f"watch: no fund share price for {age / 3600:.1f} h: the keeper looks down "
                              f"(check fly status -a agama-keeper-testnet)")
        else:
            self.log("INFO", f"watch: last fund share price {age // 60} min old: keeper alive")

    def price_check(self):
        """Watchdog: the Stellar price against the fund's NAV read on Ethereum (Ondo OUSG's external
        comparison, Morpho's oracle kill switch). The keeper relays the NAV within 1 bp, rises are only
        smoothed below it, so a Stellar price above the NAV is a forged rise or a real fall the keeper has
        not relayed yet: both pay exits too much. A price well below the NAV is a forged fall (deposits
        would mint cheap shares). Freezes when the gap is large or lasts past the keeper's two-round
        confirmation of falls."""
        oracle = self.c["oracle"]
        if self.view(oracle, "is_halted", "--asset", FSHARE):
            self.nav_checked = True  # frozen already: liveness reports it
            return
        last = self.view(oracle, "lastprice", "--asset", FSHARE)
        if not last:
            self.nav_checked = True  # liveness reports it
            return
        raw = int(last["price"])
        try:
            nav, _, nav_ts, number, bts = self.read_partner()
        except Disagreement as e:
            self.log("WARN", f"nav check: no consistent NAV read this round ({e})")
            return
        self.nav_checked = True
        self.nav = {"price": nav, "ts": nav_ts, "stale": nav_ts is None or bts - nav_ts > NAV_MAX_AGE}
        self.s["last_block"] = number
        gap = (raw - nav) * BPS / nav  # + : Stellar above the fund's NAV
        prev = self.s.get("last_nav")
        if prev and abs(nav - prev) * BPS > NAV_JUMP_BPS * prev:
            self.alert("nav.jump", f"nav check: the fund's NAV moved {(nav - prev) * BPS / prev:+.1f} bps between two "
                              f"reads ({prev / ONE:.7f} -> {nav / ONE:.7f}): check the source")
        self.s["last_nav"] = nav
        jumped = prev and abs(nav - prev) * BPS > NAV_JUMP_BPS * prev
        if not jumped:
            raw = self.confirm(nav, raw)
            gap = (raw - nav) * BPS / nav  # after a confirmed rise, against the price now in force
        now = int(time.time())
        what = f"Stellar {raw / ONE:.7f} vs fund NAV {nav / ONE:.7f} ({gap:+.1f} bps)"
        if gap > NAV_ABOVE_BPS:
            since = self.s.get("nav_above_since") or now
            self.s["nav_above_since"] = since
            lasted = now - since
            if gap > NAV_FREEZE_BPS or lasted >= NAV_GAP_SECS:
                self.freeze(f"price above the fund's NAV: {what}" +
                            (f" for {lasted // 60} min" if lasted else ""))
            else:
                self.alert("nav.above", f"nav check: {what}: above the NAV for {lasted // 60} min "
                                  f"(freeze at {NAV_FREEZE_BPS} bps or {NAV_GAP_SECS // 60} min)")
            return
        self.s["nav_above_since"] = None
        if -gap > NAV_FREEZE_BPS:
            self.freeze(f"price far below the fund's NAV: {what}")
            return
        if -gap > NAV_BELOW_BPS:
            since = self.s.get("nav_below_since") or now
            self.s["nav_below_since"] = since
            if now - since >= NAV_GAP_SECS:
                self.alert("nav.below", f"nav check: {what}: below the NAV for {(now - since) // 60} min "
                                  "(keeper not relaying, or a forged fall)")
            else:
                self.log("INFO", f"nav check: {what}: below the NAV (relay lag?)")
            return
        self.s["nav_below_since"] = None
        self.log("INFO", f"nav check: {what}: ok")

    def confirm(self, nav, raw):
        """Watchdog as the oracle's confirmer (docs/NAV_PROTECTION.md, measure 2): a rise the reporter
        proposed applies, and a fall reaches deposits, only once the price matches the fund's NAV this
        watchdog reads on its own RPCs. A stolen reporter key alone can then raise nothing, and a forged
        fall never sells cheap shares. Returns the price in force after it."""
        if not self.guardian:
            return raw
        oracle = self.c["oracle"]
        g = sh(["stellar", "keys", "address", self.guardian])
        near = lambda p: abs(p - nav) * BPS <= NAV_ABOVE_BPS * nav
        prop = self.view(oracle, "pending_price", "--asset", FSHARE)
        if prop:
            p = int(prop["price"])
            gap = (p - nav) * BPS / nav
            if not near(p):
                self.alert("confirm.mismatch", f"confirm: proposed rise {p / ONE:.7f} is {gap:+.1f} bps from the fund NAV "
                                  f"{nav / ONE:.7f}: not confirmed")
            elif self.dry:
                self.log("INFO", f"confirm: DRY-RUN would confirm the rise to {p / ONE:.7f}")
            else:
                try:
                    self.call(self.guardian, oracle, "confirm_price", "--confirmer", g, "--asset", FSHARE,
                              "--price", p)
                except RuntimeError as e:
                    self.alert("confirm.failed", f"confirm: rise to {p / ONE:.7f} failed: {str(e).strip()[-200:]}")
                    return raw
                self.log("INFO", f"confirm: rise to {p / ONE:.7f} confirmed ({gap:+.1f} bps from the NAV)")
                return p
        floor = self.view(oracle, "entry_floor", "--asset", FSHARE)
        if floor:
            f = int(floor["price"])
            if not near(raw):
                self.log("INFO", f"confirm: deposits held at {f / ONE:.7f} after a fall to {raw / ONE:.7f}, "
                                 f"which is not the fund NAV {nav / ONE:.7f}")
            elif self.dry:
                self.log("INFO", f"confirm: DRY-RUN would accept the fall to {raw / ONE:.7f} for deposits")
            else:
                try:
                    self.call(self.guardian, oracle, "confirm_price", "--confirmer", g, "--asset", FSHARE,
                              "--price", raw)
                    self.log("INFO", f"confirm: fall to {raw / ONE:.7f} accepted for deposits (was {f / ONE:.7f})")
                except RuntimeError as e:
                    self.alert("confirm.failed", f"confirm: accepting the fall failed: {str(e).strip()[-200:]}")
        return raw

    def round(self):
        self.s["round"] += 1
        self.codes, self.failed, self.price_hold = set(), set(), None
        self.recon_checked = self.nav_checked = False
        self.nav = self.req = self.owed = None
        self.proposal_open = True  # until the chain says otherwise
        watch_steps = ((self.reconcile, self.price_check, self.liveness, self.settle) if self.partner_ready
                       else (self.liveness, self.settle))
        steps = watch_steps if self.watch else (
            self.reconcile, self.partner, self.bond_relay, self.epochs, self.unwind, self.claims, self.propose,
            self.sweep, self.health, self.ttl)
        for step in steps:
            try:
                step()
            except Exception as e:  # keep the loop alive, report the step
                self.failed.add(step.__name__)
                self.alert("step.error", f"{step.__name__}: {str(e).strip()[-300:]}")
        if self.watch:
            self.blind_check()
        self.save()

    def blind_check(self):
        """Watchdog: rounds in a row without a reconciliation or NAV verdict. Each cause logs on its own (RPCs,
        asks in flight unknown, start-up), but a watchdog that never decides cannot freeze: report it."""
        blind = [w for w, ok in (("reconciliation", self.recon_checked or not self.treasury),
                                 ("NAV check", self.nav_checked)) if not ok]
        if not blind:
            self.s["blind"] = 0
            return
        self.s["blind"] = self.s.get("blind", 0) + 1
        msg = f"watch: no {' nor '.join(blind)} verdict for {self.s['blind']} rounds in a row"
        if self.s["blind"] >= WATCH_BLIND_ROUNDS:
            self.alert("watch.blind", msg + ": the watchdog cannot freeze on what it does not see")
        else:
            self.log("WARN", msg)

    def settle_hold(self):
        """Why no valuation may be proposed this round, or None. The keeper proposes only the NAV of a round whose own
        reconciliation and fund NAV read passed: a price being confirmed (a fall), an RPC disagreement or a
        Safe/adapter gap holds it."""
        failed = self.failed & {"reconcile", "partner"}
        if failed:
            return f"{', '.join(sorted(failed))} failed this round"
        if getattr(self, "price_hold", None):
            return self.price_hold
        held = sorted(c for c in self.codes if c in SETTLE_HOLD or c.startswith("recon."))
        if held:
            return "this round raised " + ", ".join(held)
        if self.treasury and not self.recon_checked:
            return "the Safe was not reconciled this round"
        return None


def disagreement(got):
    """Which RPC answered what, grouped, showing only the fields that differ: `hash 0x86ab12…: publicnode, drpc;
    hash 0x1f00e4…: tenderly`."""
    vals = list(got.values())
    keys = None
    if all(isinstance(v, dict) for v in vals):
        keys = [k for k in sorted(vals[0]) if len({json.dumps(v.get(k)) for v in vals}) > 1] or sorted(vals[0])
    groups = {}
    for u, v in got.items():
        shown = " ".join(f"{k} {str(v.get(k))[:12]}" for k in keys) if keys else str(v)[:40]
        groups.setdefault(shown, []).append(host(u))
    return "; ".join(f"{shown}: {', '.join(hosts)}" for shown, hosts in sorted(groups.items(), key=lambda g: -len(g[1])))


def host(url):
    return url.split("//", 1)[-1].split("/", 1)[0]


def allocation_targets(d):
    """{contract name: share of the value in bps} from the deployment's `allocation`; all to the partner without it.
    What the targets leave (under 100%) stays liquid in the vault."""
    targets = d.get("allocation") or {"privateCreditAdapter": BPS}
    for name, bps in targets.items():
        if name not in d["contracts"]:
            raise SystemExit(f"allocation: {name} is not in the deployment's contracts")
        if type(bps) is not int or bps < 0:
            raise SystemExit(f"allocation: {name}: {bps!r} is not a share in bps")
    if sum(targets.values()) > BPS:
        raise SystemExit("allocation: the shares add up to more than 100%")
    return targets


def rent_rate(settings):
    """(stroops per KB, state size / target) from `stellar network settings --internal`: linear up to the target,
    then growth_factor times steeper, which multiplies the rent by hundreds within 1% above it."""
    d = {k: v for e in settings["updated_entry"] for k, v in e.items()}
    c, window = d["contract_ledger_cost_v0"], [int(x) for x in d["live_soroban_state_size_window"]]
    low, high = int(c["rent_fee1_kb_soroban_state_size_low"]), int(c["rent_fee1_kb_soroban_state_size_high"])
    fill = sum(window) / len(window) / int(c["soroban_state_target_size_bytes"])
    if fill < 1:
        return max(RENT_FLOOR, low + (high - low) * fill), fill
    return high + (high - low) * int(c["soroban_state_rent_fee_growth_factor"]) * (fill - 1), fill


def check_nav_layout(out, block_ts):
    """weeklyFundNav returns the static tuple (uint256 week, uint256 timestamp,
    int/uint256 nav): exactly three words, a timestamp not after the block."""
    if not isinstance(out, str) or len(out) != 2 + 3 * 64:
        raise Disagreement(f"weeklyFundNav returned {len(out) if isinstance(out, str) else out} chars, "
                           "expected (week, timestamp, nav)")
    week, ts, nav = (int(out[2 + 64 * i:2 + 64 * (i + 1)], 16) for i in range(3))
    if week >= 2 ** 32 or not (1_500_000_000 <= ts <= block_ts):
        raise Disagreement(f"weeklyFundNav layout unexpected: week {week}, timestamp {ts}")
    return week, ts, nav


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--deployment", required=True, help="deployment JSON with a `partner` section")
    ap.add_argument("--reporter", default="agv-reporter")
    ap.add_argument("--caller", default="agv-keeper",
                    help="the vault's valuation manager: proposes, claims, pays fees; simulation source")
    ap.add_argument("--refresh", type=int, default=3600,
                    help="re-push an unchanged price after this many seconds (the watchdog reads it as the keeper "
                         "being alive)")
    ap.add_argument("--interval", type=int, default=300)
    ap.add_argument("--once", action="store_true")
    ap.add_argument("--dry-run", action="store_true", help="simulate only, send no transaction")
    ap.add_argument("--state", help="JSON file keeping round state across restarts")
    ap.add_argument("--webhook", help="POST alerts as JSON to this URL")
    ap.add_argument("--status", help="JSON file the round's key figures are written to (daily report)")
    ap.add_argument("--propose-every", type=int, default=86_400,
                    help="propose a valuation when a request has waited this many seconds since the last settlement")
    ap.add_argument("--exits-every", type=int, default=86_400,
                    help="with a longer --propose-every: settle redemptions whose USDC is all in the vault, at most this "
                         "often (seconds)")
    ap.add_argument("--repropose-every", type=int, default=900,
                    help="least seconds between two proposals when a new NAV overtakes the pending one")
    ap.add_argument("--settle-delay", type=int, default=3600,
                    help="alert when a proposed valuation is not settled after this many seconds")
    ap.add_argument("--redeem-wait-days", type=float, default=3,
                    help="alert when a redemption has waited for liquidity for more than this many days")
    ap.add_argument("--min-xlm", type=float, default=50.0, help="alert when a signing account holds less XLM")
    ap.add_argument("--allow-stale-nav", action="store_true",
                    help="relay even when the partner's fund NAV is older than 14 days (testnet staging)")
    ap.add_argument("--curator", help="identity allowed to allocate; enables the sweep with --operator")
    ap.add_argument("--operator", help="identity allowed to dispatch; enables the sweep with --curator")
    ap.add_argument("--sweep-min", type=float, default=1.0,
                    help="smallest USDC amount the sweep allocates or dispatches (mainnet: at least 1000)")
    ap.add_argument("--sweep-every", type=int, default=3600,
                    help="seconds between two investment decisions (each invests what waits if >= --sweep-min)")
    ap.add_argument("--sweep-max-wait", type=int, default=86_400,
                    help="seconds after which an amount under --sweep-min leaves too")
    ap.add_argument("--sweep-floor", type=float, default=10.0,
                    help="USDC under which nothing leaves, however long it waits (dust)")
    ap.add_argument("--settler", help="watch: identity of the vault's settler; settles the valuations it can verify")
    ap.add_argument("--max-picks", type=int, default=epochs.MAX_PICKS,
                    help="watch: most redemptions paid by one settlement")
    ap.add_argument("--tolerance-bps", type=float, default=10,
                    help="largest gap between a proposed valuation and the one computed here: past it the watchdog "
                         "does not settle, and the keeper replaces its proposal")
    ap.add_argument("--guardian", help="identity of the guardian: freezes on a Safe/adapter gap")
    ap.add_argument("--cycle-state", default="cycle-state.json",
                    help="partner_cycle state file (a redemption in flight is not a gap)")
    ap.add_argument("--recon-bps", type=int, default=200,
                    help="gap between the adapter's units and the Safe's shares that counts as a breach")
    ap.add_argument("--recon-rounds", type=int, default=2,
                    help="consecutive breaching rounds before the guardian freezes")
    ap.add_argument("--watch", action="store_true",
                    help="watchdog mode (separate machine, guardian and settler keys): reconciliation, NAV check, "
                         "keeper liveness, settlement, nothing else")
    ap.add_argument("--rpcs", help="comma-separated Ethereum RPCs replacing the deployment's (watchdog: its own set)")
    ap.add_argument("--silent-after", type=int, default=3 * 3600,
                    help="watch: alert when the fund share price is older than this (keeper down)")
    a = ap.parse_args()
    k = Keeper(a)
    if a.dry_run:
        k.log("INFO", "DRY-RUN: nothing will be sent")
    while True:
        k.round()
        if a.once:
            return 0
        time.sleep(a.interval)


if __name__ == "__main__":
    sys.exit(main())
