"""The asynchronous vault's epochs (docs/ASYNC_VAULT.md): the steps the keeper and the watchdog add to a round.

Keeper (valuation manager): `epochs` reads the pending requests and writes the exit plan, `unwind` brings USDC back to
the vault, `claims` delivers settled requests to their controllers, `propose` proposes a valuation.
Watchdog (settler): `settle` recomputes the valuation on its own and settles it, oldest redemptions first, or refuses
and alerts. Each machine keeps its own state and reads the chain itself.

The vault has no view listing its controllers, so they come from its request events (Soroban RPC, about 7 days kept),
remembered in the state file until nothing is pending nor claimable. Amounts are always the vault's views; the events
only say whom to ask about, and when each part of a pending amount was requested.
"""
import base64
import calendar
import json
import time
from concurrent.futures import ThreadPoolExecutor

import activity

ONE = 10_000_000
BPS = 10_000
SIDES = ("deposit", "redeem")
FORGET_AFTER = 3600  # a request seen less than this ago is kept even if it reads 0 (an RPC node behind)
PROPOSE_RETRY = 600  # a proposal sent and not on chain is sent again only after this (the transaction can still land)
CLAIMS_PER_ROUND = 40  # each claim is one transaction, about 6 s: the rest goes in the next round
CLAIM_FAIL_ROUNDS = 2  # a claim failing this many rounds in a row is reported
HOLD_ROUNDS = 4  # a valuation due but held more than this many rounds (1 h at 15 min) is reported
MAX_PICKS = 30  # redemptions paid by one `settle` (a transaction's ledger entries and events are capped)
MIN_PICK = ONE  # USDC left under this pays no further part of a redemption
RECHECK_SECS = 15  # a mismatch is read again after this: a keeper transfer between two reads counts money twice
NAV_GAP_BPS = 50  # the vault's launch max_nav_gap_bps, to name the cause when it refuses a proposal
# The watchdog does not settle in a round that raised one of these (nor any recon.* or freeze.*)
WATCH_HOLD = {"nav.read", "nav.jump", "nav.above", "nav.below", "feed.halted", "feed.empty", "confirm.mismatch"}


def cost(shares, total, supply):
    """USDC that `shares` are worth at a valuation, rounded up (OpenZeppelin's virtual offset)."""
    return -(-shares * (total + 1) // (supply + 1)) if shares else 0


def last_line(e):
    return (str(e).strip().splitlines() or [type(e).__name__])[-1][-200:]


def address_key(strkey):
    """How Soroban orders addresses: accounts before contracts, then the raw key. Not the text order: base32 puts
    2-7 after Z, ASCII before A."""
    raw = base64.b32decode(strkey)
    return 0 if strkey.startswith("G") else 1, raw[1:33]


def request_events(raw, vault):
    """Raw vault events -> [(side, address, event id, {id, n, t})] of the requests (`id` the epoch, `n` the amount),
    cancellations left out. Every address an event names is returned: one that controls nothing reads 0 and is
    forgotten."""
    names = [v.get("symbol", "") for v in activity.decode([e["topic"][0] for e in raw])]
    kept = [(n, e) for n, e in zip(names, raw) if "request" in n and "cancel" not in n
            and ("deposit" in n or "redeem" in n)]
    vals = iter(activity.decode([b for _, e in kept for b in [*e["topic"][1:], e["value"]]]))
    out = []
    for name, e in kept:
        side = "deposit" if "deposit" in name else "redeem"
        topics = [next(vals) for _ in e["topic"][1:]]
        fields = {kv["key"].get("symbol"): kv["val"] for kv in next(vals).get("map", [])}

        def number(*keys):
            return next((int(next(iter(fields[k].values()))) for k in keys if k in fields), None)
        epoch = number("request_id", "epoch_id", "epoch", "id")
        if epoch is None:
            epoch = next((int(t["u64"]) for t in topics if "u64" in t), None)
        rec = {"id": epoch, "n": number("assets" if side == "deposit" else "shares", "amount"),
               "t": calendar.timegm(time.strptime(e["ledgerClosedAt"], "%Y-%m-%dT%H:%M:%SZ"))}
        for who in dict.fromkeys(v["address"] for v in [*topics, *fields.values()] if "address" in v):
            if who != vault:
                out.append((side, who, e["id"], dict(rec)))
    return out


def lots(pending, events):
    """The pending amount split by request, newest first: [(event id, epoch, amount, time)]. What was settled or
    cancelled left from the past, so the newest requests explain what is pending now: a new request never inherits the
    age of one already paid, and a large addition never that of an old small one."""
    out, left = [], pending
    for key, e in sorted(events.items(), key=lambda kv: (kv[1]["t"], kv[0]), reverse=True):
        if left <= 0:
            break
        n = left if e["n"] is None else min(left, e["n"])
        out.append((key, e["id"], n, e["t"]))
        left -= n
    if left > 0:  # requested before the events we could read: older than all of them
        out.append((None, None, left, min((e["t"] for e in events.values()), default=1) - 1))
    return out


def choose_picks(frozen, budget, total, supply):
    """Redemptions to pay from `budget` USDC: `frozen` = [(controller, shares, time)], oldest first, the last one in
    part. Returns [(controller, shares)] in ascending address order, as `settle` wants them."""
    picks = {}
    for who, shares, _ in sorted(frozen, key=lambda x: (x[2], address_key(x[0]))):
        if who not in picks and len(picks) == MAX_PICKS:
            break
        need = cost(shares, total, supply)
        if need > budget:
            if budget >= MIN_PICK:
                part = min(shares, budget * (supply + 1) // (total + 1))
                if part > 0:
                    picks[who] = picks.get(who, 0) + part
            break  # strictly in order: a smaller, younger one does not go first
        picks[who] = picks.get(who, 0) + shares
        budget -= need
    return sorted(picks.items(), key=lambda p: address_key(p[0]))


class Epochs:
    """Mixed into keeper.Keeper, which gives view/call/alert/log/save, the state `s` and the round's `nav`."""

    # ------------------------------------------------------------ reads

    def track_requests(self):
        """Adds the vault's request events since the last round to the state."""
        url, vault = activity.RPC[self.net], self.c["vault"]
        st = self.s.get("requests")
        if not st or st.get("vault") != vault:  # first run, or a redeployed vault
            st = self.s["requests"] = {"vault": vault, "cursor": None, "deposit": {}, "redeem": {}}

        def oldest():
            return int(activity.rpc(url, "getHealth", {})["oldestLedger"]) + 100  # it moves while we read
        cur = st["cursor"]
        try:
            raw, cur, _ = activity.fetch(url, vault, oldest() if cur is None else cur)
        except Exception as e:
            if st["cursor"] is None or ("startLedger" not in str(e) and "cursor" not in str(e).lower()):
                raise
            self.log("WARN", f"requests: events lost past the RPC's retention ({last_line(e)}); reading what is left")
            raw, cur, _ = activity.fetch(url, vault, oldest())
        for side, who, key, rec in request_events(raw, vault) if raw else []:
            st[side].setdefault(who, {})[key] = rec  # by event id: reading an event twice changes nothing
        st["cursor"] = cur

    def read_requests(self):
        """{"pending": {side: {controller: lots}}, "claimable": {side: {controller: amount}}}, amounts from the
        vault's views. Any failed read raises: a missing request must not look like no request."""
        self.track_requests()
        st, vault, now = self.s["requests"], self.c["vault"], time.time()
        jobs = [(kind, side, who) for side in SIDES for who in st[side] for kind in ("pending", "claimable")]
        with ThreadPoolExecutor(8) as pool:
            got = dict(zip(jobs, pool.map(
                lambda j: int(self.view(vault, f"{j[0]}_{j[1]}_request", "--controller", j[2])), jobs)))
        out = {kind: {side: {} for side in SIDES} for kind in ("pending", "claimable")}
        for side in SIDES:
            for who in list(st[side]):
                events, pending = st[side][who], got["pending", side, who]
                claimable = got["claimable", side, who]
                parts = lots(pending, events)
                if pending > 0:
                    out["pending"][side][who] = parts
                if claimable > 0:
                    out["claimable"][side][who] = claimable
                used = {key for key, _, _, _ in parts}
                for key in [k for k, e in events.items() if k not in used and now - e["t"] > FORGET_AFTER]:
                    if len(events) > 1 or not claimable:  # the last one keeps the controller known until it claims
                        del events[key]
                if not events:
                    del st[side][who]
        return out

    @staticmethod
    def pending_sum(req, side):
        return sum(n for parts in req["pending"][side].values() for _, _, n, _ in parts)

    @staticmethod
    def oldest(req, *sides):
        """When the oldest pending request was made, None without any."""
        return min((t for side in sides for parts in req["pending"][side].values() for _, _, _, t in parts), default=None)

    def valuation(self, price):
        """The vault's value with the fund shares at `price` (7 dp, the partner's published NAV read on Ethereum this
        round, never the smoothed Stellar price): free vault USDC + the adapter's idle and in-transit USDC + units x
        NAV, plus the other adapters at their on-chain value."""
        a = self.c["privateCreditAdapter"]
        liquid = int(self.view(self.c["vault"], "liquid_assets"))
        held = int(self.view(self.d["usdc"], "balance", "--id", a))  # all the adapter's USDC, unbooked included
        total = (liquid + held - int(self.view(a, "unbooked")) + int(self.view(a, "in_transit"))
                 + int(self.view(a, "units")) * price // 10 ** self.share_dec)
        for other in self.view(self.c["allocationEngine"], "adapters"):
            if other != a:
                total += int(self.view(other, "total_value"))
        return {"total": total, "liquid": liquid, "held": held}

    def supply(self):
        return int(self.view(self.c["vault"], "total_supply"))

    def proposed(self):
        p = self.view(self.c["vault"], "proposed_valuation")
        return None if p is None else int(p)

    def epoch_ids(self):
        return dict(zip(SIDES, (int(x) for x in self.view(self.c["vault"], "epoch_ids"))))

    def fresh(self):
        """The settled valuation is still valid: the vault refuses a proposal until it expires."""
        return bool(self.view(self.c["vault"], "is_total_assets_valid"))

    def due(self, req, supply):
        """Why a valuation is due (a fund NAV newer than the last settlement, or a request waiting for more than
        --propose-every), or None."""
        last = self.s.get("settled") or {}
        oldest = self.oldest(req, *SIDES)
        if self.nav and (self.nav["ts"] or 0) > (last.get("nav_ts") or 0) and (supply or oldest is not None):
            return "new fund NAV"
        if oldest is not None and time.time() - max(oldest, last.get("at") or 0) > self.propose_every:
            return f"requests older than {self.propose_every / 3600:.0f} h"
        return None

    def track_proposal(self):
        """Compares the proposal in the state with the chain, which decides: pending, settled, or never landed.
        Returns the proposal on chain."""
        on_chain, p, now = self.proposed(), self.s.get("proposal"), time.time()
        self.proposal_open = on_chain is not None
        if on_chain is not None:
            if not p or p["total"] != on_chain:  # made elsewhere: the owner, or a keeper whose state is lost
                p = self.s["proposal"] = {"total": on_chain, "at": now, "epochs": None,
                                          "nav_ts": (self.nav or {}).get("ts") or 0}
            p["seen"] = True
        elif p:
            if (p.get("seen") or self.epoch_ids() != p["epochs"]
                    or int(self.view(self.c["vault"], "total_assets")) == p["total"]):
                self.s["settled"] = {"at": now, "nav_ts": p["nav_ts"], "total": p["total"]}
                self.s["proposal"] = None
                self.log("INFO", f"valuation: {p['total'] / ONE:,.2f} USDC settled")
            elif now - p["at"] < PROPOSE_RETRY:
                self.proposal_open = True
                self.log("INFO", "valuation: proposal sent, not on chain yet")
            else:
                self.s["proposal"] = None
                self.log("WARN", "valuation: the proposal never landed; it can be proposed again")
        return on_chain

    # ------------------------------------------------------------ keeper

    def epochs(self):
        """The state of the epochs, and the exit plan: what the pending redemptions need at the current price, what
        the pending deposits, the vault and the adapter already cover, and what the partner cycle must bring back."""
        self.req = self.owed = None
        self.s["exit_plan"] = None  # a round that does not get to the end leaves no plan: nothing is sold on it
        if self.track_proposal() is not None:
            p, now = self.s["proposal"], time.time()
            msg = f"valuation: {p['total'] / ONE:,.2f} USDC proposed {(now - p['at']) / 60:.0f} min ago, not settled yet"
            if now - p["at"] > self.settle_delay:
                self.alert("valuation.pending", msg)
            else:
                self.log("INFO", msg)
        # the money before the requests: a settlement landing in between shows requests gone, never money gone
        v = self.valuation(self.nav["price"]) if self.nav else None
        req = self.read_requests()
        now = time.time()
        shares, deposits = self.pending_sum(req, "redeem"), self.pending_sum(req, "deposit")
        self.status.update(queue_shares=shares / ONE, pending_deposits=deposits / ONE)
        self.req = req
        if v is None:
            self.log("INFO", f"epochs: {deposits / ONE:,.2f} USDC and {shares / ONE:,.2f} agUSD pending; no fund NAV this "
                             "round: nothing unwound, proposed or invested")
            return
        need = cost(shares, v["total"], self.supply()) if shares else 0
        self.owed = max(0, need - deposits)  # the settling deposits pay redemptions first
        missing = max(0, self.owed - v["liquid"] - v["held"])
        self.s["exit_plan"] = {
            "time": now, "need": need, "missing": missing,
            "requests": {f"{who}:{key}": n for who, parts in req["pending"]["redeem"].items() for key, _, n, _ in parts}}
        self.log("INFO", f"epochs: pending {deposits / ONE:,.2f} USDC of deposits, {shares / ONE:,.2f} agUSD of redemptions "
                         f"needing {need / ONE:,.2f} USDC ({v['liquid'] / ONE:,.2f} free in the vault, "
                         f"{v['held'] / ONE:,.2f} on the adapter, {missing / ONE:,.2f} to redeem from the fund)")
        if self.owed > v["liquid"]:
            waited = now - self.oldest(req, "redeem")
            if waited > self.redeem_wait_days * 86_400:
                self.alert("redeem.waiting", f"epochs: redemptions of {shares / ONE:,.2f} agUSD wait for liquidity, the "
                                             f"oldest for {waited / 86_400:.1f} days ({need / ONE:,.2f} USDC needed, "
                                             f"{v['liquid'] / ONE:,.2f} free, {deposits / ONE:,.2f} in deposits)")

    def unwind(self):
        """Brings the adapter's withdrawable USDC back to the vault, up to what the redemptions still need."""
        if not self.curator or not self.owed:
            return
        a = self.c["privateCreditAdapter"]
        short = self.owed - int(self.view(self.c["vault"], "liquid_assets"))
        if short <= 0:
            return
        amount = min(short, int(self.view(a, "available")))
        if amount <= 0:
            self.log("INFO", f"unwind: redemptions short of {short / ONE:,.2f} USDC, nothing withdrawable on the adapter")
            return
        if self.dry:
            self.log("INFO", f"unwind: DRY-RUN would deallocate {amount / ONE:,.2f} USDC")
            return
        self.call(self.curator, self.c["allocationEngine"], "deallocate", "--adapter", a, "--amount", amount, once=True)
        self.log("INFO", f"unwind: deallocated {amount / ONE:,.2f} USDC for the redemptions")

    def claims(self):
        """Delivers every settled request to its controller. What is claimable is read again each round, so a claim
        that landed before a crash is not sent again."""
        if self.req is None:
            return
        old, fails, broken = self.s.get("claim_fails") or {}, {}, []
        todo = [(side, who, n) for side in SIDES for who, n in self.req["claimable"][side].items()]
        todo.sort(key=lambda j: old.get(f"{j[0]}:{j[1]}", 0))  # the failing ones last: they must not use up the round
        me = self.address(self.caller) if todo else None
        for i, (side, who, amount) in enumerate(todo):
            key = f"{side}:{who}"
            if i >= CLAIMS_PER_ROUND:  # not tried this round: its count is kept
                fails.update({key: old[key]} if key in old else {})
                continue
            if side == "deposit":
                fn, args = "deposit", ("--assets", amount, "--receiver", who, "--from", who, "--operator", me)
            else:
                fn, args = "redeem", ("--shares", amount, "--receiver", who, "--owner", who, "--operator", me)
            what = f"{amount / ONE:,.2f} {'USDC deposited' if side == 'deposit' else 'agUSD redeemed'} by {who}"
            if self.dry:
                self.log("INFO", f"claims: DRY-RUN would claim {what}")
                continue
            try:
                self.call(self.caller, self.c["vault"], fn, *args, once=True)
                self.log("INFO", f"claims: claimed {what}")
            except Exception as e:  # one controller (a missing trustline) must not block the others
                fails[key] = old.get(key, 0) + 1
                self.log("WARN", f"claims: {what} failed (round {fails[key]}): {last_line(e)}")
                if fails[key] >= CLAIM_FAIL_ROUNDS:
                    broken.append(f"{what}: {last_line(e)}")
        self.s["claim_fails"] = fails
        if broken:
            self.alert("claim.failed", f"claims: {len(broken)} failing: " + "; ".join(broken[:5]))

    def propose(self):
        """Proposes the valuation when one is due. It does not wait for the redemptions' USDC: deposits settle, and
        redemptions are paid in part as the USDC comes back."""
        if self.proposal_open:
            self.s["held"] = 0
            return
        if self.req is None or not self.nav:
            self.log("INFO", "valuation: NAV or requests unknown this round: nothing proposed")
            return
        why = self.due(self.req, self.supply())
        if not why:
            self.s["held"] = 0
            self.log("INFO", "valuation: nothing to propose (no new fund NAV, no request old enough)")
            return
        v = self.valuation(self.nav["price"])
        if why != "new fund NAV" and not self.req["pending"]["deposit"] and v["liquid"] < MIN_PICK:
            self.s["held"] = 0  # redeem.waiting reports this one
            self.log("INFO", f"valuation: {why}, but no USDC to pay redemptions yet: nothing to settle")
            return
        hold = self.settle_hold()
        if not hold and self.fresh():
            hold = "the settled valuation is still fresh; the watchdog (settler) must expire it"
        if hold:
            self.s["held"] = self.s.get("held", 0) + 1
            msg = f"valuation: due ({why}), held: {hold} (round {self.s['held']})"
            if self.s["held"] > HOLD_ROUNDS:
                self.alert("valuation.held", msg)
            else:
                self.log("WARN", msg)
            return
        self.s["held"] = 0
        if self.dry:
            self.log("INFO", f"valuation: DRY-RUN would propose {v['total'] / ONE:,.7f} USDC ({why})")
            return
        # saved before sending: a run killed here finds it again and asks the chain instead of proposing twice
        self.s["proposal"] = {"total": v["total"], "at": time.time(), "epochs": self.epoch_ids(),
                              "nav_ts": self.nav["ts"] or 0, "seen": False}
        self.proposal_open = True  # whatever the outcome, nothing is invested this round
        self.save()
        try:
            self.call(self.caller, self.c["vault"], "propose_valuation", "--total_assets", v["total"], once=True)
        except Exception as e:
            if "Error(Contract" not in str(e):
                raise  # it may still land: the next round asks the chain
            self.s["proposal"] = None  # refused: nothing was frozen
            self.refused(v["total"], why, e)
            return
        self.s["proposal"]["seen"] = True
        self.save()
        self.log("INFO", f"valuation: proposed {v['total'] / ONE:,.7f} USDC ({why})")

    def refused(self, total, why, err):
        """Says which bound refused a proposal: the distance to the vault's live valuation, or something else."""
        what = f"valuation: {total / ONE:,.2f} USDC proposed ({why}) and refused by the vault ({last_line(err)})"
        try:
            live = int(self.view(self.c["vault"], "live_valuation"))
        except Exception as e:
            self.alert("valuation.refused", f"{what}; its live valuation is unreadable ({last_line(e)})")
            return
        try:
            bound = int(self.view(self.c["vault"], "max_nav_gap_bps"))
        except Exception:
            bound = NAV_GAP_BPS
        gap = (total - live) * BPS / live if live else float("inf" if total else 0)
        detail = f"{what}; {gap:+.1f} bps from its live valuation of {live / ONE:,.2f} (max_nav_gap_bps {bound})"
        self.alert("valuation.gap" if abs(gap) > bound else "valuation.refused", detail)

    def check_mode(self):
        """The synchronous paths and the settled valuation's expiry, for the round's log."""
        v = self.c["vault"]
        on = [side for side in SIDES if self.view(v, f"is_sync_{side}_allowed")]
        left = int(self.view(v, "total_assets_expiration") or 0) - time.time()
        self.log("INFO", f"mode: {'synchronous ' + ' and '.join(on) + ' open' if on else 'requests only'}; settled "
                         f"valuation {f'fresh for {left / 3600:.1f} h' if left > 0 else 'expired'}")

    # ------------------------------------------------------------ watchdog

    def watch_hold(self):
        """Why the watchdog cannot vouch for a valuation this round, or None."""
        failed = self.failed & {"reconcile", "price_check"}
        if failed:
            return f"{', '.join(sorted(failed))} failed this round"
        codes = sorted(c for c in self.codes if c in WATCH_HOLD or c.startswith(("recon.", "freeze.")))
        if codes:
            return "this round raised " + ", ".join(codes)
        if not self.nav:
            return "no fund NAV agreed by the watchdog's own RPCs"
        if self.nav["stale"] and not self.allow_stale_nav:
            return "the partner's last fund NAV is missing or too old"
        if self.treasury and not self.recon_checked:
            return "the Safe was not reconciled"
        if self.s.get("recon") or self.s.get("recon_small"):
            return "the Safe holds fewer shares than the adapter claims"
        return None

    def settle(self):
        """Settles a pending proposal that matches the valuation computed here, from this machine's own Ethereum RPCs
        and the chain; else alerts and leaves it."""
        self.track_requests()  # every round, proposal or not: the RPC keeps events about 7 days
        prop = self.track_proposal()
        if prop is None:
            self.expire()
            return
        what = f"settle: {prop / ONE:,.2f} USDC proposed"
        if not self.settler:
            self.alert("settle.failed", f"{what}: no settler key on this machine (SETTLER_KEY): not settled")
            return
        hold = self.watch_hold()
        if hold:
            self.alert("settle.failed", f"{what}: not verified ({hold}): not settled")
            return
        try:
            v = self.valuation(self.nav["price"])
            if not self.matches(prop, v["total"]):
                time.sleep(RECHECK_SECS)
                if self.proposed() != prop:
                    self.log("INFO", f"{what}: replaced or settled meanwhile; next round")
                    return
                v = self.valuation(self.nav["price"])
            if not self.matches(prop, v["total"]):
                gap = (prop - v["total"]) * BPS / v["total"] if v["total"] else float("inf")
                self.alert("valuation.mismatch", f"{what}, {v['total'] / ONE:,.2f} computed here ({gap:+.1f} bps, tolerance "
                                                 f"{self.tolerance_bps}): not settled")
                return
            mode, picks = self.settlement(prop, v["liquid"])
            if self.dry:
                self.log("INFO", f"{what}: DRY-RUN would settle ({mode}, {len(picks)} redemptions)")
                return
            self.call(self.settler, self.c["vault"], "settle", "--total_assets", prop, "--mode", json.dumps(mode),
                      "--redeem_picks", json.dumps([[who, str(n)] for who, n in picks]), once=True)
        except Exception as e:
            self.alert("settle.failed", f"{what}: {last_line(e)}")
            return
        self.log("INFO", f"{what}: settled ({mode}, {len(picks)} redemptions), {v['total'] / ONE:,.2f} computed here")

    def matches(self, proposed, mine):
        return abs(proposed - mine) * BPS <= self.tolerance_bps * mine

    def settlement(self, total, liquid):
        """(mode, picks) for the frozen requests, those of the epochs before the ones now open: every frozen deposit,
        then the oldest redemptions up to the free USDC plus those deposits."""
        pending, open_ids = self.read_requests()["pending"], self.epoch_ids()

        def frozen(side):
            return [(who, n, t) for who, parts in pending[side].items() for _, epoch, n, t in parts
                    if epoch is None or epoch < open_ids[side]]
        deposits, waiting = sum(n for _, n, _ in frozen("deposit")), frozen("redeem")
        picks = choose_picks(waiting, liquid + deposits, total, self.supply())
        mode = "Both" if picks else "Deposit" if deposits else "None"
        self.log("INFO", f"settle: frozen {deposits / ONE:,.2f} USDC of deposits, {sum(w[1] for w in waiting) / ONE:,.2f} "
                         f"agUSD of redemptions; {liquid / ONE:,.2f} USDC free: {mode}, paying "
                         f"{sum(n for _, n in picks) / ONE:,.2f} agUSD of {len(picks)} controllers")
        return mode, picks

    def expire(self):
        """The vault refuses a proposal while the last valuation is fresh, and only the settler (or the owner) can end
        it: done here when this machine finds a new valuation due, whatever the keeper says."""
        if not self.settler or not self.fresh():
            self.log("INFO", "settle: no valuation proposed")
            return
        why = self.due(self.read_requests(), self.supply())
        if not why:
            self.log("INFO", "settle: no valuation proposed, the settled one is fresh")
            return
        if self.dry:
            self.log("INFO", f"settle: DRY-RUN would expire the settled valuation ({why})")
            return
        self.call(self.settler, self.c["vault"], "expire_total_assets", once=True)
        self.log("INFO", f"settle: the settled valuation is expired ({why}): the keeper can propose")
