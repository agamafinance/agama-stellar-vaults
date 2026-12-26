"""The asynchronous vault's epochs (docs/ASYNC_VAULT.md): the steps the keeper and the watchdog add to a round.

Keeper (valuation manager): `epochs` reads the pending requests and writes the exit plan, `unwind` brings USDC back to
the vault, `claims` delivers settled requests to their controllers, `propose` proposes a valuation.
Watchdog (settler): `settle` recomputes the valuation on its own and settles it, oldest redemptions first, or refuses
and alerts. When the settler is a multisig account it prepares the transaction for the signers instead (settle_ms.py).
Each machine keeps its own state and reads the chain itself.

Who asked, in which epoch and when comes from the vault itself (`deposit_request_at`, `redeem_request_at`), amounts from
its `*_request(controller)` views: a redemption can wait for weeks, longer than any RPC keeps events. A redemption paid
whole leaves the vault's list before it is claimed, so the keeper also takes the controllers of the `redeem_picked`
events, and remembers every controller in its state until nothing is left to claim.
"""
import base64
import json
import os
import time
from concurrent.futures import ThreadPoolExecutor

import activity
import settle_ms

ONE = 10_000_000
BPS = 10_000
SIDES = ("deposit", "redeem")
PROPOSE_RETRY = 600  # a proposal sent and not on chain is sent again only after this (the transaction can still land)
CLAIMS_PER_ROUND = 40  # each claim is one transaction, about 6 s: the rest goes in the next round
CLAIM_FAIL_ROUNDS = 2  # a claim failing this many rounds in a row is reported
HOLD_ROUNDS = 4  # a valuation due but held more than this many rounds (1 h at 15 min) is reported
MAX_PICKS = 30  # default of --max-picks: redemptions paid by one `settle` (a transaction's resources are capped)
MIN_PICK = ONE  # USDC left under this pays no further part of a redemption
RECHECK_SECS = 15  # a mismatch is read again after this: a keeper transfer between two reads counts money twice
MAX_REPLACED = 3  # a proposal replaced more often than this without a settlement is reported
# The watchdog does not settle in a round that raised one of these (nor any recon.* or freeze.*)
WATCH_HOLD = {"nav.read", "nav.jump", "nav.above", "nav.below", "feed.halted", "feed.empty", "confirm.mismatch"}
SIGN_MARGIN = 3600  # a prepared settlement with less than this left is prepared again


def cost(shares, total, supply):
    """USDC that `shares` are worth at a valuation, rounded up (OpenZeppelin's virtual offset)."""
    return -(-shares * (total + 1) // (supply + 1)) if shares else 0


def settle_ms_file(digest):
    """The file's name, which is also what tells two requests for signatures apart (alert.py)."""
    return f"settle-{digest[:8]}.xdr"


def last_line(e):
    return (str(e).strip().splitlines() or [type(e).__name__])[-1][-200:]


def address_key(strkey):
    """How Soroban orders addresses: accounts before contracts, then the raw key. Not the text order: base32 puts
    2-7 after Z, ASCII before A."""
    raw = base64.b32decode(strkey)
    return 0 if strkey.startswith("G") else 1, raw[1:33]


def choose_picks(frozen, budget, total, supply, most=MAX_PICKS):
    """Redemptions to pay from `budget` USDC: `frozen` = [(controller, shares, place in the list)], oldest
    first, the last one in part, at most `most`. Returns [(controller, shares)] in ascending address order, as `settle` wants them."""
    picks = []
    for who, shares, _ in sorted(frozen, key=lambda x: x[2])[:most]:
        need = cost(shares, total, supply)
        if need > budget:
            part = min(shares, budget * (supply + 1) // (total + 1)) if budget >= MIN_PICK else 0
            if part > 0:
                picks.append((who, part))
            break  # strictly in order: a smaller, younger one does not go first
        picks.append((who, shares))
        budget -= need
    return sorted(picks, key=lambda p: address_key(p[0]))


class Epochs:
    """Mixed into keeper.Keeper, which gives view/call/alert/log/save, the state `s` and the round's `nav`."""

    exits_every = 86_400  # --exits-every
    settler_account = sign_dir = None  # watchdog, multisig settler: its address, where its transactions are written

    # ------------------------------------------------------------ reads

    def listed(self):
        """{side: {controller: [(epoch, time, seq), ...]}}: the requests the vault lists, in order: increasing a
        request moves it to the back, a partial payment leaves it in place. Bounds are [first, next); None is a gap."""
        vault, jobs = self.c["vault"], []
        for side in SIDES:
            first, end = (int(x) for x in self.view(vault, f"{side}_request_bounds"))
            jobs += [(side, seq) for seq in range(first, end)]
        out = {side: {} for side in SIDES}
        with ThreadPoolExecutor(8) as pool:
            got = pool.map(lambda j: self.view(vault, f"{j[0]}_request_at", "--seq", j[1]), jobs)
            for (side, seq), e in zip(jobs, got):
                if e:
                    out[side].setdefault(e["controller"], []).append((int(e["epoch"]), int(e["requested_at"]), seq))
        return out

    def known(self, listed):
        """The controllers to ask about: those listed, and those seen before who may still have something to claim.
        Kept in the state."""
        st, vault = self.s.get("controllers"), self.c["vault"]
        if not st or st.get("vault") != vault:  # first run, or a redeployed vault
            st = {"vault": vault, "cursor": None, "deposit": [], "redeem": []}
        self.s["controllers"] = {**st, **{side: sorted({*st[side], *listed[side]}) for side in SIDES}}
        return self.s["controllers"]

    def track_picked(self):
        """Adds the controllers of the settlements since the last round (`redeem_picked` events): one whose request
        was made and paid between two rounds was never seen in the list. The cursor and the controllers are saved
        together. On a failed read the next round starts from the same place."""
        st = self.known({side: {} for side in SIDES})
        url, vault = activity.RPC[self.net], self.c["vault"]

        def oldest():
            return int(activity.rpc(url, "getHealth", {})["oldestLedger"]) + 100  # it moves while we read
        try:
            try:
                raw, cur, _ = activity.fetch(url, vault, oldest() if st["cursor"] is None else st["cursor"])
            except Exception as e:
                if st["cursor"] is None or ("startLedger" not in str(e) and "cursor" not in str(e).lower()):
                    raise
                self.log("WARN", f"claims: settlements older than the RPC's events not read ({last_line(e)}): their "
                                 "holders claim themselves if this keeper had not seen them")
                raw, cur, _ = activity.fetch(url, vault, oldest())
            names = activity.decode([e["topic"][0] for e in raw])
            picked = [e for n, e in zip(names, raw) if n.get("symbol") == "redeem_picked"]
            vals = activity.decode([b for e in picked for b in [*e["topic"][1:], e["value"]]])
            who = {a["address"] for v in vals for a in [v, *(kv["val"] for kv in v.get("map", []))]
                   if "address" in a}
            st["redeem"] = sorted({*st["redeem"], *who} - {vault})
            st["cursor"] = cur
        except Exception as e:
            self.log("WARN", f"claims: settlement events not read this round ({last_line(e)})")

    def read_requests(self):
        """{"pending": {side: {controller: {n, asked}}}, "claimable": {side: {controller: amount}}}: `n` what the
        controller's view says, `asked` its [(epoch, time, seq)]. Any failed read raises: a missing request must not look
        like no request."""
        listed, vault = self.listed(), self.c["vault"]
        st = self.known(listed)
        jobs = [(kind, side, who) for side in SIDES for who in st[side] for kind in ("pending", "claimable")]
        with ThreadPoolExecutor(8) as pool:
            got = dict(zip(jobs, pool.map(
                lambda j: int(self.view(vault, f"{j[0]}_{j[1]}_request", "--controller", j[2])), jobs)))
        out = {kind: {side: {} for side in SIDES} for kind in ("pending", "claimable")}
        empty, before = [], st.get("empty") or []
        for side in SIDES:
            for who in st[side]:
                if got["pending", side, who] > 0:
                    out["pending"][side][who] = {"n": got["pending", side, who], "asked": listed[side].get(who, [])}
                if got["claimable", side, who] > 0:
                    out["claimable"][side][who] = got["claimable", side, who]
                if who not in listed[side] and not got["pending", side, who] and not got["claimable", side, who]:
                    empty.append(f"{side}:{who}")
            # forgotten once empty two rounds in a row: right after a settlement, a node behind can read 0
            st[side] = [who for who in st[side] if f"{side}:{who}" not in empty or f"{side}:{who}" not in before]
        st["empty"] = empty
        return out

    @staticmethod
    def pending_sum(req, side):
        return sum(r["n"] for r in req["pending"][side].values())

    @staticmethod
    def oldest(req, *sides):
        """When the oldest pending request was made, None without any."""
        return min((t for side in sides for r in req["pending"][side].values() for _, t, _ in r["asked"]), default=None)

    def valuation(self, price):
        """The vault's value with the fund shares at `price` (7 dp, the partner's published NAV read on Ethereum this
        round, never the smoothed Stellar price): free vault USDC + the adapter's idle and in-transit USDC + units x
        NAV, plus the other adapters at their on-chain value."""
        a = self.c["privateCreditAdapter"]
        liquid = int(self.view(self.c["vault"], "liquid_assets"))
        held = int(self.view(self.d["usdc"], "balance", "--id", a))  # all the adapter's USDC, unbooked included
        total = (liquid + held - int(self.view(a, "unbooked")) + int(self.view(a, "in_transit"))
                 + int(self.view(a, "units")) * price // 10 ** self.share_dec)
        spare = 0  # what the other adapters can send back at once
        for other in self.other_adapters():
            total += int(self.view(other, "total_value"))
            spare += int(self.view(other, "available"))
        return {"total": total, "liquid": liquid, "held": held, "spare": spare}

    def other_adapters(self):
        """Every adapter registered in the engine but the partner's."""
        return [x for x in self.view(self.c["allocationEngine"], "adapters") if x != self.c["privateCreditAdapter"]]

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

    def exits_only(self):
        """Whether the pending proposal comes from `exits_due`: the settlements follow the NAV (--propose-every longer than
        a day), this one is not the first of its NAV and no request has waited that long."""
        last = self.s.get("settled") or {}
        if self.propose_every <= self.exits_every or not last.get("nav_ts") or not self.nav:
            return False
        return self.due(self.read_requests(), self.supply()) is None

    def exits_due(self, req, liquid):
        """With a long --propose-every (a weekly settlement), redemptions whose USDC is all here do not wait for the
        next NAV: a settlement --exits-every after the last one pays them."""
        oldest = self.oldest(req, "redeem")
        plan = self.s.get("exit_plan")
        if oldest is None or not plan or plan["need"] > liquid:  # deposits do not pay these: they are not settled now
            return None
        if time.time() - max(oldest, (self.s.get("settled") or {}).get("at") or 0) <= self.exits_every:
            return None
        return "redemptions waiting, their USDC is here"

    def track_proposal(self):
        """Compares the proposal in the state with the chain, which decides: pending, settled, or never landed.
        Returns the proposal on chain."""
        on_chain, p, now = self.proposed(), self.s.get("proposal"), time.time()
        self.proposal_open = on_chain is not None
        if on_chain is not None:
            if p and p.get("replaces") == on_chain and p["total"] != on_chain:
                if now - p["at"] < PROPOSE_RETRY:
                    return on_chain  # our replacement was sent and can still land
                self.log("WARN", "valuation: the replacement never landed; the first proposal stands")
                p.update(total=on_chain, nav_ts=p["old_nav_ts"], replaces=None)
            if not p or p["total"] != on_chain:  # made elsewhere: the owner, or a keeper whose state is lost
                p = self.s["proposal"] = {"total": on_chain, "at": now, "first": now, "again": 0, "mine": False,
                                          "epochs": None, "nav_ts": (self.nav or {}).get("ts") or 0}
            p.update(seen=True, replaces=None)
        elif p:
            total = int(self.view(self.c["vault"], "total_assets"))
            if p.get("replaces") is not None and total != p["total"]:  # settled before our replacement landed
                p.update(total=p["replaces"], nav_ts=p["old_nav_ts"], seen=True)
            if (p.get("seen") or p.get("replaces") is not None or self.epoch_ids() != p["epochs"]
                    or total == p["total"] != p.get("before")):  # the same value again proves nothing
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
            waited = now - p["first"]  # since the first one, however often it was replaced
            msg = f"valuation: {p['total'] / ONE:,.2f} USDC proposed, first {waited / 60:.0f} min ago, not settled yet"
            if waited > self.settle_delay:
                self.alert("valuation.pending", msg)
            else:
                self.log("INFO", msg)
            self.check_replaced(p)
        # the money before the requests: a settlement landing in between shows requests gone, never money gone
        v = self.valuation(self.nav["price"]) if self.nav else None
        self.track_picked()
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
        missing = max(0, self.owed - v["liquid"] - v["held"] - v["spare"])
        self.s["exit_plan"] = {
            "time": now, "need": need, "missing": missing,
            "requests": {who: x["n"] for who, x in req["pending"]["redeem"].items()}}
        self.log("INFO", f"epochs: pending {deposits / ONE:,.2f} USDC of deposits, {shares / ONE:,.2f} agUSD of redemptions "
                         f"needing {need / ONE:,.2f} USDC ({v['liquid'] / ONE:,.2f} free in the vault, "
                         f"{(v['held'] + v['spare']) / ONE:,.2f} on the adapters, {missing / ONE:,.2f} to redeem from the fund)")
        if self.owed > v["liquid"]:
            waited = now - (self.oldest(req, "redeem") or now)
            if waited > self.redeem_wait_days * 86_400:
                self.alert("redeem.waiting", f"epochs: redemptions of {shares / ONE:,.2f} agUSD wait for liquidity, the "
                                             f"oldest for {waited / 86_400:.1f} days ({need / ONE:,.2f} USDC needed, "
                                             f"{v['liquid'] / ONE:,.2f} free, {deposits / ONE:,.2f} in deposits)")

    def unwind(self):
        """Brings the adapters' withdrawable USDC back to the vault, up to what the redemptions still need: the
        partner's first, then the others'."""
        if not self.curator or not self.owed:
            return
        short = self.owed - int(self.view(self.c["vault"], "liquid_assets"))
        if short <= 0:
            return
        for a in [self.c["privateCreditAdapter"], *self.other_adapters()]:
            amount = min(short, int(self.view(a, "available")))
            if amount <= 0:
                continue
            if self.dry:
                self.log("INFO", f"unwind: DRY-RUN would deallocate {amount / ONE:,.2f} USDC from {self.adapter_name(a)}")
            else:
                self.call(self.curator, self.c["allocationEngine"], "deallocate", "--adapter", a, "--amount", amount,
                          once=True)
                self.log("INFO", f"unwind: deallocated {amount / ONE:,.2f} USDC from {self.adapter_name(a)} for the "
                                 "redemptions")
            short -= amount
            if short <= 0:
                return
        self.log("INFO", f"unwind: redemptions short of {short / ONE:,.2f} USDC, nothing more withdrawable on the adapters")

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
        redemptions are paid in part as the USDC comes back. A pending proposal the NAV has overtaken is replaced."""
        if self.proposal_open:
            self.s["held"] = 0
            self.replace()
            return
        if self.req is None or not self.nav:
            self.log("INFO", "valuation: NAV or requests unknown this round: nothing proposed")
            return
        v = self.valuation(self.nav["price"])
        why = self.due(self.req, self.supply()) or self.exits_due(self.req, v["liquid"])
        if not why:
            self.s["held"] = 0
            self.log("INFO", "valuation: nothing to propose (no new fund NAV, no request old enough)")
            return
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
        self.send_proposal(v["total"], why)

    def check_replaced(self, p):
        if p["again"] > MAX_REPLACED:
            self.alert("valuation.replaced", f"valuation: proposal replaced {p['again']} times since "
                                             f"{(time.time() - p['first']) / 60:.0f} min without a settlement")

    def replace(self):
        """Replaces this keeper's pending proposal when the watchdog would refuse it: the value computed now is
        further from it than the tolerance (the partner published a NAV in between). Never one made elsewhere: the
        owner's number stands."""
        p, now = self.s.get("proposal"), time.time()
        if not p or not p.get("seen") or not p.get("mine") or not self.nav:
            return
        total = self.valuation(self.nav["price"])["total"]
        if self.matches(p["total"], total):
            return
        gap = (p["total"] - total) * BPS / total if total else float("inf")
        msg = f"valuation: the pending {p['total'] / ONE:,.2f} USDC is {gap:+.1f} bps from {total / ONE:,.2f} computed now"
        hold = self.settle_hold()
        if hold or now - p["at"] < self.repropose_every:
            self.log("INFO", f"{msg}; replaced later ({hold or 'one replacement per %d min' % (self.repropose_every / 60)})")
            return
        if self.dry:
            self.log("INFO", f"{msg}: DRY-RUN would replace it")
            return
        self.log("INFO", f"{msg}: replacing it")
        self.send_proposal(total, "the pending one is out of date", p)

    def send_proposal(self, total, why, old=None):
        """Sends a proposal, `old` the pending one it replaces. The watchdog can settle `old` meanwhile: then ours is
        an ordinary new proposal if the vault takes it, and nothing to report if it refuses it."""
        vault, now = self.c["vault"], time.time()
        before = int(self.view(vault, "total_assets"))
        # saved before sending: a run killed here finds it again and asks the chain instead of proposing twice
        p = self.s["proposal"] = {"total": total, "at": now, "first": old["first"] if old else now,
                                  "again": old["again"] + 1 if old else 0, "mine": True, "epochs": self.epoch_ids(),
                                  "nav_ts": self.nav["ts"] or 0, "seen": False,
                                  "before": before, "replaces": old["total"] if old else None, "old_nav_ts": old["nav_ts"] if old else 0}
        self.proposal_open = True  # whatever the outcome, nothing is invested this round
        self.save()
        try:
            self.call(self.caller, vault, "propose_valuation", "--total_assets", total, once=True)
        except Exception as e:
            if "Error(Contract" not in str(e):
                raise  # it may still land: the next round asks the chain
            if not old:
                self.s["proposal"] = None  # refused: nothing was frozen
                self.refused(total, why, e)
            elif self.proposed() is None:
                self.s["proposal"] = None
                self.s["settled"] = {"at": time.time(), "nav_ts": old["nav_ts"], "total": old["total"]}
                self.log("INFO", f"valuation: {old['total'] / ONE:,.2f} USDC settled while it was being replaced")
            else:
                p.update(total=old["total"], nav_ts=old["nav_ts"], replaces=None, seen=True)  # the old one stands
                self.refused(total, why, e)
            return
        p.update(seen=True, replaces=None)
        if old and int(self.view(vault, "total_assets")) != before:  # only a settlement moves it meanwhile
            self.s["settled"] = {"at": now, "nav_ts": old["nav_ts"], "total": old["total"]}
            p.update(first=now, again=0)
            self.log("INFO", f"valuation: {old['total'] / ONE:,.2f} USDC was settled just before")
        self.save()
        self.log("INFO", f"valuation: proposed {total / ONE:,.7f} USDC ({why})")
        self.check_replaced(p)

    def refused(self, total, why, err):
        """Says which bound refused a proposal: the distance to the vault's live valuation, or something else."""
        what = f"valuation: {total / ONE:,.2f} USDC proposed ({why}) and refused by the vault ({last_line(err)})"
        try:
            live = int(self.view(self.c["vault"], "live_valuation"))
            bound = int(self.view(self.c["vault"], "max_nav_gap_bps"))
        except Exception as e:
            self.alert("valuation.refused", f"{what}; its live valuation or bound is unreadable ({last_line(e)})")
            return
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
        prop = self.track_proposal()
        if prop is None:
            self.s["to_sign"] = None
            self.expire()
            return
        what = f"settle: {prop / ONE:,.2f} USDC proposed"
        if not self.settler and not self.settler_account:
            self.alert("settle.failed", f"{what}: no settler key on this machine (SETTLER_KEY): not settled")
            return
        hold = self.watch_hold()
        if hold:
            self.alert("settle.failed", f"{what}: not verified ({hold}): not settled")
            if any(c.startswith(("recon.", "freeze.")) or c in ("nav.above", "confirm.mismatch") for c in self.codes):
                self.do_not_sign(hold)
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
                self.do_not_sign(f"{v['total'] / ONE:,.2f} USDC computed here, {prop / ONE:,.2f} in the file")
                return
            if self.settler_account and self.still_to_sign(prop):
                self.ask_signatures(v["total"])
                return
            mode, picks = self.settlement(prop, v["liquid"])
            if self.dry:
                self.log("INFO", f"{what}: DRY-RUN would settle ({mode}, {len(picks)} redemptions)")
                return
            if self.settler_account:
                self.prepare(prop, mode, picks)
                self.ask_signatures(v["total"])
                return
            self.call(self.settler, self.c["vault"], "settle", "--total_assets", prop, "--mode", json.dumps(mode),
                      "--redeem_picks", json.dumps([[who, str(n)] for who, n in picks]), once=True)
        except Exception as e:
            if self.overtaken(prop):
                self.log("INFO", f"{what}: replaced or settled meanwhile; next round")
            else:
                self.alert("settle.failed", f"{what}: {last_line(e)}")
            return
        self.log("INFO", f"{what}: settled ({mode}, {len(picks)} redemptions), {v['total'] / ONE:,.2f} computed here")

    # a settler that is a multisig account: this machine verifies and prepares, people sign (settle_ms.py)

    def still_to_sign(self, prop):
        """The transaction already sent to the signers can still settle this proposal. It is kept as it is: another one
        would make the signatures already given useless."""
        t = self.s.get("to_sign")
        return bool(t and t["total"] == prop and t["expires"] - time.time() > SIGN_MARGIN
                    and settle_ms.sequence(self.settler_account, self.net) + 1 == t["seq"])

    def prepare(self, prop, mode, picks):
        t = settle_ms.build(self.net, self.settler_account, self.c["vault"], prop, mode, picks, time.time())
        self.s["to_sign"] = {**t, "total": prop, "mode": mode, "picks": len(picks),
                             "shares": sum(n for _, n in picks)}
        if self.sign_dir:
            path = os.path.join(self.sign_dir, settle_ms_file(t["hash"]))
            with open(path + ".tmp", "w") as f:
                f.write(t["xdr"] + "\n")
            os.replace(path + ".tmp", path)

    def ask_signatures(self, mine):
        t = self.s["to_sign"]
        self.alert("settle.sign", f"{settle_ms_file(t['hash'])}: {t['total'] / ONE:,.2f} USDC proposed, {mine / ONE:,.2f} "
                                  f"computed here; {t['mode']}, {t['picks']} redemptions of {t['shares'] / ONE:,.2f} "
                                  f"agUSD; to send before {time.strftime('%d/%m %H:%M', time.gmtime(t['expires']))} UTC; "
                                  f"hash {t['hash']}")

    def do_not_sign(self, why):
        t = self.s.get("to_sign")
        if t:
            self.alert("settle.dont_sign", f"{settle_ms_file(t['hash'])}: {why}; hash {t['hash']}")

    def overtaken(self, prop):
        """The keeper replaced the proposal while it was being settled (`settle` then refuses the old number)."""
        try:
            return self.proposed() != prop
        except Exception:
            return False

    def matches(self, proposed, mine):
        return abs(proposed - mine) * BPS <= self.tolerance_bps * mine

    def settlement(self, total, liquid):
        """(mode, picks) for the frozen requests, those of the epochs before the ones now open: every frozen deposit,
        then the oldest redemptions up to the free USDC plus those deposits. Read again here, just before settling:
        "frozen" holds only while this proposal is pending. A controller who also asked after the freeze is left out
        (the vault gives one amount per controller), until the next settlement."""
        pending, open_ids = self.read_requests()["pending"], self.epoch_ids()

        def frozen(side):
            return [(who, x["n"], max(seq for _, _, seq in x["asked"])) for who, x in pending[side].items()
                    if x["asked"] and all(epoch < open_ids[side] for epoch, _, _ in x["asked"])]
        deposits, waiting = sum(n for _, n, _ in frozen("deposit")), frozen("redeem")
        some = any(epoch < open_ids["deposit"] for x in pending["deposit"].values() for epoch, _, _ in x["asked"])
        if self.exits_only():
            # between two NAVs: a deposit settled now would enter at last week's price just before the next one
            picks = choose_picks(waiting, liquid, total, self.supply(), self.max_picks)
            mode = "Redeem" if picks else "None"
        else:
            picks = choose_picks(waiting, liquid + deposits, total, self.supply(), self.max_picks)
            mode = "Both" if picks else "Deposit" if some else "None"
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
        self.call(self.settler, self.c["vault"], "expire_total_assets", "--caller",
                  self.address(self.settler), once=True)
        self.log("INFO", f"settle: the settled valuation is expired ({why}): the keeper can propose")
