"""The asynchronous vault's rounds, keeper and watchdog, against a fake vault that enforces docs/ASYNC_VAULT.md:
python3 -m unittest discover -s scripts/tests"""
import base64
import copy
import json
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import activity  # noqa: E402
import epochs  # noqa: E402
import keeper as kp  # noqa: E402
import partner_cycle as pc  # noqa: E402

ONE = 10 ** 7
DAY = 86_400
T0 = 1_800_000_000
ME = "GKEEPER"


def account(n, version=6):
    """A strkey-shaped address whose raw key starts with byte `n` (the checksum is not checked)."""
    return base64.b32encode(bytes([version << 3, n]) + bytes(31) + b"\0\0").decode()


ALICE, BOB, CAROL = account(1), account(2), account(3)


class Crash(BaseException):
    """The machine dies: nothing after it runs, not even the step's error handling."""


class Chain:
    """The vault, engine and private-credit adapter, with the spec's rules. Amounts in USDC / agUSD units (7 dp)."""

    def __init__(self, liquid=0, units=0, supply=None, idle=0):
        self.now, self.nav, self.nav_ts = T0, ONE, T0 - 3600
        self.liquid, self.idle, self.units, self.transit, self.unbooked = liquid, idle, units, 0, 0
        self.supply = supply if supply is not None else liquid + idle + units * 10
        self.settled_total, self.proposal, self.valid = 0, None, False
        self.epoch = {"deposit": 1, "redeem": 2}
        self.req = {"deposit": {}, "redeem": {}}  # controller -> [[epoch, amount]]
        self.claimable = {"deposit": {}, "redeem": {}}
        self.events = []
        self.log = {"deposit": [], "redeem": []}  # the vault's request list: sequence number -> entry or None
        self.sent, self.refuse, self.after, self.before = [], {}, {}, {}
        self.bond, self.bond_idle = 0, 0  # a second adapter: invested, and withdrawable at once
        self.oracle_gap = 0  # the vault's live valuation less the one at the NAV

    # what users do
    def request(self, side, who, amount):
        old = sum(n for _, n in self.req[side].get(who, []))
        self.log[side] = [None if e and e["controller"] == who else e for e in self.log[side]]
        self.req[side][who] = [[self.epoch[side], old + amount]]  # increased: moved to the back, no longer frozen
        self.log[side].append({"controller": who, "epoch": self.epoch[side], "requested_at": self.now})

    def total(self):
        return self.liquid + self.idle - self.unbooked + self.transit + self.units * self.nav // 10 ** 6 \
            + self.bond + self.bond_idle

    def frozen(self, side, who):
        return sum(n for e, n in self.req[side].get(who, []) if e < self.epoch[side])

    # what the scripts read
    def view(self, contract, fn, *a):
        arg = a[-1] if a else None
        for side, log in self.log.items():
            if fn == f"{side}_request_bounds":
                first = next((i for i, e in enumerate(log) if e), len(log))
                return [first, len(log)]
            if fn == f"{side}_request_at":
                return copy.deepcopy(log[arg])
        for kind in ("pending", "claimable"):
            for side in ("deposit", "redeem"):
                if fn == f"{kind}_{side}_request":
                    return str(sum(n for _, n in self.req[side].get(arg, [])) if kind == "pending"
                               else self.claimable[side].get(arg, 0))
        if fn == "total_value":
            bond = self.bond + self.bond_idle
            return str({"ENGINE": self.total() - self.liquid, "BOND": bond}.get(contract, self.total() - self.liquid - bond))
        if fn == "available" and contract == "BOND":
            return str(self.bond_idle)
        return {"liquid_assets": str(self.liquid), "balance": str(self.idle), "unbooked": str(self.unbooked),
                "in_transit": str(self.transit), "units": str(self.units), "available": str(self.idle - self.unbooked),
                "adapters": ["ADAPTER", "BOND"], "total_supply": str(self.supply), "epoch_ids":
                [self.epoch["deposit"], self.epoch["redeem"]], "total_assets": str(self.settled_total),
                "proposed_valuation": None if self.proposal is None else str(self.proposal),
                "is_total_assets_valid": self.valid, "live_valuation": str(self.total() + self.oracle_gap),
                "reserve_floor_bps": 0, "is_sync_deposit_allowed": False, "is_sync_redeem_allowed": False,
                "total_assets_expiration": 0, "max_nav_gap_bps": 50}[fn]

    # what the scripts send
    def call(self, who, contract, fn, *a, send=True, once=False):
        kw = {a[i].lstrip("-"): a[i + 1] for i in range(0, len(a), 2)}
        if fn in self.refuse:
            raise RuntimeError(self.refuse[fn])
        if not send:
            return None
        if fn in self.before:
            self.before.pop(fn)()  # what another machine does just before this lands
        assert once or fn in ("allocate", "dispatch"), f"{fn} must not be retried blindly"
        getattr(self, "do_" + fn)(who, kw)
        self.sent.append((who, fn, kw))
        if fn in self.after:
            raise self.after.pop(fn)

    def do_propose_valuation(self, who, kw):
        assert who == "agv-keeper"
        if self.valid:
            raise RuntimeError("Error(Contract, #3030) fresh")
        if abs(self.oracle_gap) * 10_000 > 50 * self.total():
            raise RuntimeError("Error(Contract, #3031) gap")
        self.proposal = kw["total_assets"]
        for side in self.epoch:
            self.epoch[side] += 2

    def do_expire_total_assets(self, who, kw):
        assert who == "agv-settler" and kw == {"caller": ME}
        self.valid = False

    def do_settle(self, who, kw):
        assert who == "agv-settler"
        if self.proposal != kw["total_assets"]:
            raise RuntimeError("Error(Contract, #3033) not the proposal")
        mode, picks = json.loads(kw["mode"]), json.loads(kw["redeem_picks"])
        keys = [epochs.address_key(p[0]) for p in picks]
        assert keys == sorted(set(keys)), "picks not strictly ascending"
        total, supply = self.proposal, self.supply
        if mode in ("Deposit", "Both"):
            for c in list(self.req["deposit"]):
                n = self.frozen("deposit", c)
                self.take("deposit", c, n)
                self.claimable["deposit"][c] = self.claimable["deposit"].get(c, 0) + n
                self.liquid += n
                self.supply += n * (supply + 1) // (total + 1)
        assert not picks or mode in ("Redeem", "Both")
        for c, shares in picks:
            shares = int(shares)
            assert 0 < shares <= self.frozen("redeem", c)
            assets = shares * (total + 1) // (supply + 1)
            if assets > self.liquid:
                raise RuntimeError("Error(Contract, #3032) InsufficientSafeAssets")
            self.take("redeem", c, shares)
            self.claimable["redeem"][c] = self.claimable["redeem"].get(c, 0) + shares
            self.liquid -= assets
            self.supply -= shares
            self.events.append({"topic": [json.dumps({"symbol": "redeem_picked"}), json.dumps({"address": c})],
                                "value": json.dumps({"map": []})})
        self.settled_total, self.proposal = self.total(), None

    def take(self, side, who, n):
        for r in self.req[side].get(who, []):
            cut = min(n, r[1])
            r[1] -= cut
            n -= cut
        self.req[side][who] = [r for r in self.req[side].get(who, []) if r[1]]
        left = {e for e, _ in self.req[side][who]}
        if side == "deposit":  # stays listed until claimed
            return
        self.log[side] = [None if e and e["controller"] == who and e["epoch"] not in left else e
                          for e in self.log[side]]

    def do_deposit(self, who, kw):
        assert kw["receiver"] == kw["from"] and kw["operator"] == ME
        assert self.claimable["deposit"].pop(kw["from"]) == kw["assets"]
        if not self.req["deposit"].get(kw["from"]):
            self.log["deposit"] = [None if e and e["controller"] == kw["from"] else e for e in self.log["deposit"]]

    def do_redeem(self, who, kw):
        assert kw["receiver"] == kw["owner"] and kw["operator"] == ME
        assert self.claimable["redeem"].pop(kw["owner"]) == kw["shares"]

    def do_deallocate(self, who, kw):
        pot = "bond_idle" if kw["adapter"] == "BOND" else "idle"
        setattr(self, pot, getattr(self, pot) - kw["amount"])
        assert getattr(self, pot) >= 0
        self.liquid += kw["amount"]

    def do_allocate(self, who, kw):
        self.liquid -= kw["amount"]
        pot = "bond_idle" if kw["adapter"] == "BOND" else "idle"
        setattr(self, pot, getattr(self, pot) + kw["amount"])
        assert self.liquid >= 0

    def do_dispatch(self, who, kw):
        self.idle -= kw["amount"]
        self.transit += kw["amount"]

    def fns(self):
        return [fn for _, fn, _ in self.sent]


class Machine:
    """One machine: its state survives a restart, everything else is rebuilt each round."""

    def __init__(self, chain, watch=False, **over):
        self.chain, self.watch, self.over, self.disk = chain, watch, over, {}

    def round(self, codes=(), nav=True, price=None):
        k = object.__new__(kp.Keeper)
        c = self.chain
        k.s = {"round": 0, **copy.deepcopy(self.disk)}
        k.codes, k.failed, k.price_hold, k.recon_checked = set(codes), set(), None, True
        k.watch, k.dry, k.status, k.treasury, k.allow_stale_nav = self.watch, False, {}, {"safe": "0x"}, False
        k.net, k.caller, k.curator, k.operator, k.settler = "testnet", "agv-keeper", "agv-curator", "agv-operator", None
        k.c = {"vault": "VAULT", "allocationEngine": "ENGINE", "privateCreditAdapter": "ADAPTER",
               "etherfuseAdapter": "BOND", "oracle": "O"}
        k.targets = {"privateCreditAdapter": 10_000}
        k.d, k.share_dec = {"usdc": "USDC"}, 6
        k.repropose_every, k.max_picks = 900, 30
        k.propose_every, k.settle_delay, k.redeem_wait_days, k.tolerance_bps = DAY, 3600, 3, 10
        k.sweep_min, k.sweep_floor, k.sweep_every, k.sweep_max_wait = 1000 * ONE, 10 * ONE, 3600, DAY
        if self.watch:
            k.settler = "agv-settler"
        k.logs = []
        k.log = lambda level, msg: k.logs.append((level, msg))
        k.view, k.call, k.address = c.view, c.call, lambda alias: ME
        k.save = lambda: self.disk.update(copy.deepcopy(k.s))
        k.nav = {"price": price or c.nav, "ts": c.nav_ts, "stale": False} if nav else None
        k.req = k.owed = None
        k.proposal_open = True
        for name, v in self.over.items():
            setattr(k, name, v)
        steps = (k.settle,) if self.watch else (k.epochs, k.unwind, k.claims, k.propose, k.sweep)
        for step in steps:
            try:
                step()
            except Exception as e:
                k.failed.add(step.__name__)
                k.alert("step.error", f"{step.__name__}: {e}")
        k.save()
        return k


class Base(unittest.TestCase):
    def setup(self, **kw):
        self.chain = c = Chain(**kw)
        self.keeper, self.dog = Machine(c), Machine(c, watch=True)
        def fetch(url, vault, cursor):
            return c.events[0 if cursor >= 10 ** 6 else cursor:], len(c.events), None
        for p in (mock.patch.object(activity, "fetch", side_effect=fetch),
                  mock.patch.object(activity, "rpc", return_value={"oldestLedger": 10 ** 6}),
                  mock.patch.object(activity, "decode", side_effect=lambda bs: [json.loads(b) for b in bs]),
                  mock.patch.object(epochs.time, "time", side_effect=lambda: c.now),
                  mock.patch.object(epochs.time, "sleep")):
            p.start()
            self.addCleanup(p.stop)
        return c

    def settled(self):
        """A vault settled an hour ago on the current NAV, so only old requests make a valuation due."""
        for m in (self.keeper, self.dog):
            m.disk["settled"] = {"at": self.chain.now - 3600, "nav_ts": self.chain.nav_ts, "total": 0}


class Propose(Base):
    def test_new_nav_is_proposed_at_the_partner_nav(self):
        c = self.setup(liquid=100 * ONE, units=900 * 10 ** 6)
        c.nav = ONE + 20_000  # +20 bps, not released yet on the Stellar side
        c.oracle_gap = -(900 * 20_000)
        self.keeper.round()
        self.assertEqual(c.proposal, 100 * ONE + 900 * (ONE + 20_000))

    def test_nothing_due(self):
        c = self.setup(liquid=100 * ONE)
        self.settled()
        c.request("deposit", ALICE, 50 * ONE)
        self.keeper.round()
        self.assertIsNone(c.proposal)

    def test_a_request_a_day_old_is_due(self):
        c = self.setup(liquid=100 * ONE)
        self.settled()
        c.request("deposit", ALICE, 50 * ONE)
        c.now += DAY + 1
        self.keeper.round()
        self.assertEqual(c.proposal, 100 * ONE)  # the pending deposit is not part of it

    def test_illiquid_redemptions_do_not_hold_back_deposits(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        self.settled()
        c.request("redeem", ALICE, 500 * ONE)
        c.request("deposit", BOB, 50 * ONE)
        c.now += DAY + 1
        self.keeper.round()
        self.assertIsNotNone(c.proposal)

    def test_redemptions_alone_without_a_cent_are_not_settled(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        self.settled()
        c.request("redeem", ALICE, 500 * ONE)
        c.now += DAY + 1
        k = self.keeper.round()
        self.assertIsNone(c.proposal)
        self.assertNotIn("valuation.held", k.codes)

    def test_held_while_the_nav_or_the_safe_is_not_verified(self):
        c = self.setup(liquid=100 * ONE)
        for _ in range(epochs.HOLD_ROUNDS):
            k = self.keeper.round(codes={"recon.gap"})
            self.assertNotIn("valuation.held", k.codes)
        self.assertIn("valuation.held", self.keeper.round(codes={"recon.gap"}).codes)
        self.assertIn("nothing proposed", str(self.keeper.round(nav=False).logs))
        self.assertIsNone(c.proposal)

    def test_never_twice_while_one_is_pending(self):
        c = self.setup(liquid=100 * ONE)
        for _ in range(4):
            self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation"])

    def test_pending_too_long_alerts(self):
        c = self.setup(liquid=100 * ONE)
        self.keeper.round()
        c.now += 3000
        self.assertNotIn("valuation.pending", self.keeper.round().codes)
        c.now += 700
        self.assertIn("valuation.pending", self.keeper.round().codes)

    def test_the_cross_check_bound_is_named(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        c.oracle_gap = -10 * ONE  # 100 bps under
        k = self.keeper.round()
        self.assertIn("valuation.gap", k.codes)
        self.assertIn("max_nav_gap_bps 50", str(k.logs))
        self.assertIsNone(self.keeper.disk["proposal"])

    def test_another_refusal_is_not_blamed_on_it(self):
        c = self.setup(liquid=100 * ONE)
        c.refuse["propose_valuation"] = "Error(Contract, #3040) guardrails"
        k = self.keeper.round()
        self.assertIn("valuation.refused", k.codes)
        self.assertNotIn("valuation.gap", k.codes)


class ProposeCrash(Base):
    def test_killed_after_it_landed(self):
        c = self.setup(liquid=100 * ONE)
        c.after["propose_valuation"] = Crash()
        with self.assertRaises(Crash):
            self.keeper.round()
        self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation"])

    def test_killed_after_it_landed_and_was_settled(self):
        c = self.setup(liquid=100 * ONE)
        c.after["propose_valuation"] = Crash()
        with self.assertRaises(Crash):
            self.keeper.round()
        self.dog.round()
        k = self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation", "settle"])
        self.assertEqual(k.s["settled"]["total"], 100 * ONE)

    def test_killed_before_it_landed(self):
        c = self.setup(liquid=100 * ONE)
        c.request("deposit", ALICE, 5 * ONE)
        c.refuse["propose_valuation"] = "connection reset"  # unknown outcome, and it did not land
        self.keeper.round()
        c.refuse.clear()
        self.keeper.round()  # it could still land: not sent again yet
        self.assertEqual(c.fns(), [])
        c.now += epochs.PROPOSE_RETRY + 1
        self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation"])

    def test_lost_state_adopts_the_pending_one(self):
        c = self.setup(liquid=100 * ONE)
        self.keeper.round()
        self.keeper.disk.clear()
        self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation"])


class Settle(Base):
    def proposed(self, **kw):
        c = self.setup(**kw)
        return c

    def test_mismatch_is_refused(self):
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1002 * ONE  # 20 bps
        k = self.dog.round()
        self.assertIn("valuation.mismatch", k.codes)
        self.assertEqual(c.sent, [])

    def test_within_tolerance_settles(self):
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1000 * ONE + 9 * ONE // 10
        self.dog.round()
        self.assertEqual(c.fns(), ["settle"])

    def test_the_watchdog_uses_its_own_nav(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.keeper.round(price=ONE + 30_000)  # a compromised keeper: 30 bps too high, inside the vault's bound
        self.assertIsNotNone(c.proposal)
        self.assertIn("valuation.mismatch", self.dog.round().codes)
        self.assertIsNotNone(c.proposal)

    def test_missing_quorum_never_settles(self):
        c = self.setup(liquid=1000 * ONE)
        self.keeper.round()
        for kw in ({"nav": False}, {"codes": {"nav.read"}}, {"codes": {"recon.gap"}}, {"codes": {"freeze.done"}}):
            self.assertIn("settle.failed", self.dog.round(**kw).codes, kw)
        self.assertEqual(c.fns(), ["propose_valuation"])

    def test_quorum_is_enforced_by_the_nav_read(self):
        """The real read: with fewer agreeing RPCs than required, price_check leaves no NAV to settle on."""
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1000 * ONE

        def no_quorum():
            raise kp.Disagreement("only 2 RPCs answered, need 3")
        k = object.__new__(kp.Keeper)
        k.nav, k.codes, k.failed, k.nav_checked, k.logs = None, set(), set(), False, []
        k.c, k.log = {"oracle": "O"}, lambda *a: k.logs.append(a)
        k.view = lambda contract, fn, *a: {"is_halted": False, "lastprice": {"price": ONE}}[fn]
        k.read_partner = no_quorum
        k.price_check()
        self.assertIsNone(k.nav)
        k.allow_stale_nav, k.treasury = False, None
        self.assertIn("no fund NAV", k.watch_hold())

    def test_stale_nav_and_missing_key(self):
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        self.dog.over = {"nav": {"price": ONE, "ts": 1, "stale": True}}
        self.assertIn("settle.failed", self.dog.round().codes)
        self.dog.over = {"settler": None}
        self.assertIn("settle.failed", self.dog.round().codes)
        self.assertEqual(c.sent, [])

    def test_a_refused_settlement_alerts(self):
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        c.refuse["settle"] = "Error(Contract, #1000)"
        self.assertIn("settle.failed", self.dog.round().codes)

    def test_a_keeper_transfer_between_two_reads_is_read_again(self):
        c = self.setup(liquid=1000 * ONE)
        c.proposal = 1000 * ONE
        views, real = iter([1100 * ONE]), c.view

        def view(contract, fn, *a):
            return str(next(views, c.liquid)) if fn == "liquid_assets" else real(contract, fn, *a)
        c.view = view
        self.assertEqual(self.dog.round().codes, set())
        self.assertEqual(c.fns(), ["settle"])

    def run_mode(self, liquid, deposits=(), redeems=()):
        c = self.setup(liquid=liquid, units=1000 * 10 ** 6)
        for who, n in deposits:
            c.request("deposit", who, n * ONE)
        for who, n in redeems:
            c.now += 1
            c.request("redeem", who, n * ONE)
        self.keeper.round()
        self.dog.round()
        kw = c.sent[-1][2]
        return json.loads(kw["mode"]), {a: int(n) for a, n in json.loads(kw["redeem_picks"])}

    def test_modes(self):
        self.assertEqual(self.run_mode(100 * ONE, redeems=[(ALICE, 60)]), ("Both", {ALICE: 60 * ONE}))
        self.assertEqual(self.run_mode(0, deposits=[(BOB, 5)]), ("Deposit", {}))
        self.assertEqual(self.run_mode(0), ("None", {}))
        self.assertEqual(self.run_mode(0, redeems=[(ALICE, 60)]), ("None", {}))

    def test_deposits_fund_redemptions(self):
        self.assertEqual(self.run_mode(10 * ONE, [(BOB, 50)], [(ALICE, 60)]), ("Both", {ALICE: 60 * ONE}))

    def test_oldest_first_the_last_in_part(self):
        mode, picks = self.run_mode(100 * ONE, redeems=[(CAROL, 70), (ALICE, 50), (BOB, 5)])
        self.assertEqual((mode, picks), ("Both", {CAROL: 70 * ONE, ALICE: 30 * ONE}))

    def test_a_request_after_the_freeze_is_not_picked(self):
        c = self.setup(liquid=100 * ONE)
        c.request("redeem", ALICE, 20 * ONE)
        self.keeper.round()
        c.request("redeem", ALICE, 30 * ONE)
        c.request("redeem", BOB, 10 * ONE)
        self.dog.round()
        self.assertEqual(json.loads(c.sent[-1][2]["redeem_picks"]), [])  # increased: Alice waits for the next one
        self.keeper.round()
        c.now += DAY + 1
        self.keeper.round()
        self.dog.round()
        self.assertEqual(json.loads(c.sent[-1][2]["redeem_picks"]), [[ALICE, str(50 * ONE)], [BOB, str(10 * ONE)]])

    def test_a_deposit_after_the_freeze_is_not_counted_on(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        c.request("deposit", BOB, 10 * ONE)
        c.request("redeem", ALICE, 60 * ONE)
        self.keeper.round()
        c.request("deposit", BOB, 50 * ONE)
        self.assertEqual(self.dog.round().codes, set())
        self.assertEqual(json.loads(c.sent[-1][2]["mode"]), "None")  # Bob's increase unfroze it all

    def test_requests_older_than_any_event_retention(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        self.settled()
        c.request("redeem", ALICE, 60 * ONE)
        c.now += 40 * DAY
        c.liquid = 60 * ONE
        c.units -= 60 * 10 ** 6
        self.keeper.disk.clear()  # and both machines start from nothing
        self.dog.disk.clear()
        self.keeper.round()
        self.dog.round()
        self.assertEqual(c.claimable["redeem"], {ALICE: 60 * ONE})

    def test_crash_after_settling_does_not_settle_again(self):
        c = self.setup(liquid=100 * ONE)
        c.request("deposit", ALICE, 5 * ONE)
        self.keeper.round()
        c.after["settle"] = Crash()
        with self.assertRaises(Crash):
            self.dog.round()
        self.dog.round()
        self.assertEqual(c.fns(), ["propose_valuation", "settle"])

    def test_a_fresh_valuation_is_expired_only_when_one_is_due(self):
        c = self.setup(liquid=100 * ONE)
        self.settled()
        c.valid = True
        c.request("deposit", ALICE, 5 * ONE)
        self.dog.round()
        self.assertEqual(c.sent, [])
        c.now += DAY + 1
        self.assertIsNone(c.proposal)
        self.keeper.round()
        self.assertEqual(c.sent, [])  # the vault would refuse: held, not sent
        self.dog.round()
        self.keeper.round()
        self.assertEqual(c.fns(), ["expire_total_assets", "propose_valuation"])


class Picks(unittest.TestCase):
    def test_soroban_address_order_is_not_text_order(self):
        # the same place in the text reads 'B' (1) for the low key and '2' (26) for the high one: '2' < 'B' in ASCII
        low, high, contract = account(2), account(52), account(0, version=2)
        self.assertLess(high, low)
        picks = epochs.choose_picks([(contract, 1, 1), (high, 1, 2), (low, 1, 3)], 10 * ONE, 10, 10)
        self.assertEqual([p[0] for p in picks], [low, high, contract])

    def test_never_above_the_budget(self):
        for total, supply in ((1003, 1000), (999, 1000), (7 * ONE + 3, 5 * ONE)):
            for budget in (ONE, 3 * ONE + 1, 12 * ONE):
                picks = epochs.choose_picks([(ALICE, 5 * ONE, 1), (BOB, 9 * ONE, 2)], budget, total, supply)
                self.assertLessEqual(sum(n * (total + 1) // (supply + 1) for _, n in picks), budget)

    def test_batch_is_capped(self):
        frozen = [(account(n), ONE, n) for n in range(epochs.MAX_PICKS + 5)]
        self.assertEqual(len(epochs.choose_picks(frozen, 10 ** 12, 10, 10)), epochs.MAX_PICKS)
        self.assertEqual([p[0] for p in epochs.choose_picks(frozen, 10 ** 12, 10, 10, 2)], [account(0), account(1)])


class Claims(Base):
    def both(self):
        c = self.setup(liquid=100 * ONE)
        c.claimable = {"deposit": {ALICE: 5 * ONE}, "redeem": {BOB: 7 * ONE}}
        # settled: the vault no longer lists them, the keeper saw them while they were pending
        self.keeper.disk["controllers"] = {"vault": "VAULT", "cursor": 0, "deposit": [ALICE], "redeem": [BOB]}
        self.settled()
        return c

    def test_claimed_for_the_controller(self):
        c = self.both()
        self.keeper.round()
        self.assertEqual(c.fns(), ["deposit", "redeem"])  # do_* check receiver == controller

    def paid_unseen(self):
        """Carol asked and was paid whole between two keeper rounds: she is in no list any more."""
        c = self.setup(liquid=100 * ONE)
        c.request("redeem", CAROL, 5 * ONE)
        c.proposal, c.epoch["redeem"] = 100 * ONE, 4
        self.dog.round()
        self.assertEqual(c.view("VAULT", "redeem_request_bounds"), [1, 1])
        c.sent.clear()
        return c

    def test_a_redemption_paid_unseen_is_claimed_from_the_event(self):
        c = self.paid_unseen()
        self.settled()
        self.keeper.round()
        self.assertEqual(c.fns(), ["redeem"])
        self.keeper.round()
        self.keeper.round()
        self.assertEqual(self.keeper.disk["controllers"]["redeem"], [])

    def test_a_node_behind_does_not_make_the_keeper_forget(self):
        c = self.paid_unseen()
        self.settled()
        owed, c.claimable["redeem"] = c.claimable["redeem"], {}
        self.keeper.round()
        c.claimable["redeem"] = owed
        self.keeper.round()
        self.assertEqual(c.fns(), ["redeem"])

    def test_the_picked_controller_survives_a_restart_and_the_event_retention(self):
        c = self.paid_unseen()
        self.settled()
        c.refuse["redeem"] = "Error(Contract, #13) trustline missing"
        self.keeper.round()
        c.refuse.clear()
        c.events.clear()  # aged out
        with mock.patch.object(activity, "fetch", side_effect=RuntimeError("startLedger must be within range")):
            k = self.keeper.round()
        self.assertEqual(c.fns(), ["redeem"])
        self.assertIn("WARN", [level for level, _ in k.logs])

    def test_unreadable_events_do_not_stop_the_round(self):
        c = self.both()
        with mock.patch.object(activity, "fetch", side_effect=RuntimeError("rpc down")):
            k = self.keeper.round()
        self.assertEqual((c.fns(), k.failed), (["deposit", "redeem"], set()))
        self.assertEqual(self.keeper.disk["controllers"]["cursor"], 0)

    def test_crash_between_two_claims(self):
        c = self.both()
        c.after["deposit"] = Crash()
        with self.assertRaises(Crash):
            self.keeper.round()
        self.keeper.round()
        self.assertEqual(c.fns(), ["deposit", "redeem"])

    def test_one_failing_does_not_block_the_other_and_alerts_if_it_lasts(self):
        c = self.both()
        c.refuse["deposit"] = "Error(Contract, #13) trustline missing"
        k = self.keeper.round()
        self.assertEqual(c.fns(), ["redeem"])
        self.assertNotIn("claim.failed", k.codes)
        self.assertIn("claim.failed", self.keeper.round().codes)
        c.refuse.clear()
        self.keeper.round()
        self.assertEqual(self.keeper.disk["claim_fails"], {})


class ExitPlan(Base):
    def test_nets_deposits_free_and_adapter_usdc(self):
        c = self.setup(liquid=10 * ONE, idle=20 * ONE, units=970 * 10 ** 6)
        self.settled()
        c.request("deposit", BOB, 30 * ONE)
        c.request("redeem", ALICE, 100 * ONE)
        self.keeper.round()
        self.assertEqual(self.keeper.disk["exit_plan"]["missing"], 40 * ONE)
        self.assertEqual((c.liquid, c.idle), (30 * ONE, 0))  # the adapter's idle came back

    def test_waiting_too_long_alerts(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.settled()
        c.request("redeem", ALICE, 100 * ONE)
        c.now += 2 * DAY
        self.assertNotIn("redeem.waiting", self.keeper.round().codes)
        c.now += 2 * DAY
        self.assertIn("redeem.waiting", self.keeper.round().codes)

    def test_unreadable_requests_leave_no_plan_and_move_nothing(self):
        c = self.setup(liquid=5000 * ONE)
        self.keeper.disk["exit_plan"] = {"time": c.now, "missing": 5, "need": 5, "requests": {"x": 5}}
        real = c.view

        def view(contract, fn, *a):
            if fn == "redeem_request_bounds":
                raise RuntimeError("rpc down")
            return real(contract, fn, *a)
        c.view = view
        self.keeper.round()
        self.assertIsNone(self.keeper.disk["exit_plan"])
        self.assertEqual(c.sent, [])


def cycle(chain, plan):
    """The partner cycle's redemption leg, its Ethereum side replaced by an instant sale at NAV."""
    c = object.__new__(pc.Cycle)
    c.redeem_all, c.dry, c.plan, c.cap, c.ttl = False, False, plan, None, 3600
    c.p, c.net, c.adapter = {"masterVault": "0x"}, "testnet", "ADAPTER"
    c.stellar = lambda fn, *a, send=True: chain.view("ADAPTER", fn)
    c.call = lambda *a: chain.nav // 10
    return c


class Unwind(Base):
    """keeper round -> partner cycle -> keeper round, over the same state files."""

    def setup_exit(self, **kw):
        c = self.setup(units=1000 * 10 ** 6, **kw)
        self.settled()
        c.request("redeem", ALICE, 100 * ONE)
        self.st, self.asks = {}, []
        return c

    def run_cycle(self, crash_at=None, finish=True, land=True, budget=None):
        chain, disk = self.chain, copy.deepcopy(self.st)
        cy = cycle(chain, self.keeper.disk.get("exit_plan"))
        cy.save = lambda: self.st.update(copy.deepcopy(disk))
        if budget:
            cy.within_budget = lambda st, units, per: (min(units, budget), min(units, budget) * per // 10 ** 6)

        def post(side, r, token, amount):
            if crash_at == "post":
                raise Crash()
            if not r.get("posted"):
                self.asks.append(r["units"])
                r["posted"] = True
                cy.save()
            return (pc.POSTED if finish else None), None
        cy.post = post
        cy.settle = lambda side, r, signed: (r["units"], r["units"])

        def swap_out(r):
            r.update(usdc=r["units"], burnOk=True, burnTx="0xburn", received=True)
            if land:
                chain.units -= r["units"]
                chain.idle += r["units"] * 10
            cy.save()
            if crash_at == "received":
                raise Crash()
            return True
        cy.swap_out = swap_out
        with mock.patch.object(pc, "log"), mock.patch.object(pc.time, "time", side_effect=lambda: chain.now):
            cy.redeem(disk)
        cy.save()
        self.st = disk

    def test_sold_once_for_the_same_request(self):
        c = self.setup_exit()
        for _ in range(4):
            self.keeper.round()
            self.run_cycle()
            c.now += 900
        self.assertEqual(self.asks, [100_300_000])  # 100 USDC and the 30 bps margin
        self.assertGreaterEqual(c.liquid, 100 * ONE)

    def test_an_order_in_progress_is_not_doubled(self):
        c = self.setup_exit()
        for _ in range(5):  # the partner's window stays closed
            self.keeper.round()
            self.run_cycle(finish=False)
            c.now += 900
        self.assertEqual(len(self.asks), 1)

    def test_the_same_plan_is_not_used_twice(self):
        self.setup_exit()
        self.keeper.round()
        self.run_cycle()
        self.run_cycle()  # no keeper round in between
        self.assertEqual(len(self.asks), 1)

    def test_a_node_behind_does_not_sell_again(self):
        c = self.setup_exit()
        self.keeper.round()
        self.run_cycle(land=False)  # received, but the adapter's balance still reads the old one
        c.now += 900
        self.keeper.round()
        self.run_cycle()
        self.assertEqual(len(self.asks), 1)

    def test_only_the_new_request_is_sold_for(self):
        c = self.setup_exit()
        self.keeper.round()
        self.run_cycle()
        c.now += 900
        c.request("redeem", BOB, 50 * ONE)
        self.keeper.round()
        self.run_cycle()
        self.assertEqual(len(self.asks), 2)
        self.assertAlmostEqual(self.asks[1] / 1e6, 50, delta=0.5)

    def test_the_same_holder_asking_again_after_a_payment(self):
        c = self.setup_exit()
        self.keeper.round()
        self.run_cycle()
        c.now += DAY + 1
        self.keeper.round()
        self.dog.round()
        self.keeper.round()
        self.run_cycle()  # paid: nothing covered any more
        c.request("redeem", ALICE, 80 * ONE)
        c.now += 900
        self.keeper.round()
        self.run_cycle()
        self.assertEqual(len(self.asks), 2)

    def test_the_rest_after_the_daily_limit(self):
        c = self.setup_exit()
        self.keeper.round()
        self.run_cycle(budget=60 * 10 ** 6)
        c.now += 900
        self.keeper.round()
        self.run_cycle()
        self.assertEqual(self.asks[0], 60 * 10 ** 6)
        self.assertAlmostEqual(self.asks[1] / 1e6, 40, delta=0.5)

    def test_crash_before_posting_resumes_the_same_order(self):
        self.setup_exit()
        self.keeper.round()
        with self.assertRaises(Crash):
            self.run_cycle(crash_at="post")
        salt = self.st["redeem"]["salt"]
        self.run_cycle()
        self.assertEqual(len(self.asks), 1)
        self.assertEqual(self.st["done"][0]["salt"], salt)

    def test_a_settlement_after_the_plan_does_not_look_like_a_shortfall(self):
        c = self.setup_exit(liquid=200 * ONE)
        c.now += DAY + 1
        self.keeper.round()  # plan: nothing missing; proposed
        self.dog.round()  # settled before the cycle runs: the free USDC is reserved for Alice
        self.assertEqual(c.claimable["redeem"], {ALICE: 100 * ONE})
        self.run_cycle()
        self.assertEqual(self.asks, [])

    def test_old_or_missing_plan(self):
        c = self.setup_exit()
        self.run_cycle()
        self.keeper.round()
        c.now += pc.PLAN_MAX_AGE + 1
        self.run_cycle()
        self.assertEqual(self.asks, [])


class Sweep(Base):
    def rounds(self, seconds, step=900):
        for _ in range(0, seconds, step):
            self.keeper.round()
            self.chain.now += step

    def test_small_amount_leaves_after_the_maximum_wait(self):
        c = self.setup(liquid=500 * ONE)
        self.settled()
        self.rounds(DAY)
        self.assertEqual(c.sent, [])
        self.rounds(2 * 3600)
        self.assertEqual(c.fns(), ["allocate", "dispatch"])
        self.assertEqual(c.transit, 500 * ONE)

    def test_the_log_says_when(self):
        self.setup(liquid=500 * ONE)
        self.settled()
        text = str(self.keeper.round().logs)
        self.assertIn("in 24.0 h at most", text)
        self.assertNotIn("next hour", text)

    def test_dust_never_leaves(self):
        c = self.setup(liquid=9 * ONE)
        self.settled()
        self.rounds(3 * DAY, 3600)
        self.assertEqual(c.sent, [])
        self.assertEqual(self.keeper.disk["sweep_since"], {})

    def test_enough_leaves_at_once(self):
        c = self.setup(liquid=1000 * ONE)
        self.settled()
        self.keeper.round()
        self.assertEqual(c.fns(), ["allocate", "dispatch"])

    def test_the_next_small_amount_waits_again(self):
        c = self.setup(liquid=500 * ONE)
        self.settled()
        self.rounds(DAY + 2 * 3600)
        c.liquid += 400 * ONE
        self.rounds(6 * 3600)
        self.assertEqual(c.fns(), ["allocate", "dispatch"])

    def test_crash_between_the_two_legs(self):
        c = self.setup(liquid=500 * ONE)
        self.settled()
        self.rounds(DAY)
        c.now += 3600
        c.after["allocate"] = Crash()
        with self.assertRaises(Crash):
            self.keeper.round()
        self.keeper.round()
        self.assertEqual(c.fns(), ["allocate", "dispatch"])

    def test_what_redemptions_need_stays(self):
        c = self.setup(liquid=3000 * ONE)
        self.settled()
        c.request("redeem", ALICE, 1200 * ONE)
        self.keeper.round()
        self.assertEqual(c.liquid, 1200 * ONE)

    def test_nothing_moves_while_a_valuation_is_pending(self):
        c = self.setup(liquid=3000 * ONE)
        self.keeper.round()
        self.keeper.round()
        self.assertEqual(c.fns(), ["propose_valuation"])

    def test_mainnet_minimum_is_kept(self):
        a = mock.Mock(rpcs=None, dry_run=False, watch=True, state=None, curator="c", operator="o", sweep_min=500,
                      sweep_floor=10, allow_stale_nav=False)
        a.deployment = "x.json"
        d = {"network": "mainnet", "contracts": {"privateCreditAdapter": "A"}, "partner": {}}
        with mock.patch("builtins.open", mock.mock_open(read_data=json.dumps(d))), \
                mock.patch.object(kp, "load_partner", return_value={}), mock.patch.dict(os.environ, clear=True):
            with self.assertRaisesRegex(SystemExit, "at least 1000"):
                kp.Keeper(a)


class SeveralAdapters(Base):
    SHARES = {"privateCreditAdapter": 8000, "etherfuseAdapter": 2000}

    def setup(self, targets=None, **kw):
        c = super().setup(**kw)
        self.keeper.over["targets"] = targets or self.SHARES
        self.settled()
        return c

    def allocated(self):
        return [(kw["adapter"], kw["amount"]) for _, fn, kw in self.chain.sent if fn == "allocate"]

    def test_a_deposit_is_split_by_share(self):
        self.setup(liquid=10_000 * ONE)
        self.keeper.round()
        self.assertEqual(self.allocated(), [("ADAPTER", 8000 * ONE), ("BOND", 2000 * ONE)])

    def test_new_deposits_close_the_gap_nothing_is_sold(self):
        c = self.setup(liquid=1000 * ONE, units=9000 * 10 ** 6)
        self.keeper.round()
        self.assertEqual(self.allocated(), [("BOND", 1000 * ONE)])
        self.assertNotIn("deallocate", c.fns())

    def test_the_rest_stays_liquid(self):
        c = self.setup({"privateCreditAdapter": 7000}, liquid=10_000 * ONE)
        self.keeper.round()
        self.assertEqual(self.allocated(), [("ADAPTER", 7000 * ONE)])
        self.chain.now += 2 * 3600
        self.keeper.round()
        self.assertEqual(c.liquid, 3000 * ONE)

    def test_without_shares_all_to_the_partner(self):
        self.setup({"privateCreditAdapter": 10_000}, liquid=5000 * ONE)
        self.chain.bond = 500 * ONE
        self.keeper.round()
        self.assertEqual(self.allocated(), [("ADAPTER", 5000 * ONE)])

    def test_redemptions_use_every_adapters_idle_usdc_before_a_sale(self):
        c = self.setup(units=900 * 10 ** 6, idle=20 * ONE)
        c.bond_idle = 80 * ONE
        c.supply = c.total()
        c.request("redeem", ALICE, 150 * ONE)
        self.keeper.round()
        self.assertEqual((c.idle, c.bond_idle, c.liquid), (0, 0, 100 * ONE))
        self.assertEqual(self.keeper.disk["exit_plan"]["missing"], 50 * ONE)

    def test_no_more_than_needed_is_taken_back(self):
        c = self.setup(units=900 * 10 ** 6)
        c.bond_idle = 100 * ONE
        c.supply = c.total()
        c.request("redeem", ALICE, 30 * ONE)
        self.keeper.round()
        self.assertEqual((c.bond_idle, c.liquid), (70 * ONE, 30 * ONE))
        self.assertEqual(self.keeper.disk["exit_plan"]["missing"], 0)

    def test_keeper_and_watchdog_value_both_adapters(self):
        c = self.setup(units=900 * 10 ** 6)
        c.bond, c.bond_idle, c.supply = 70 * ONE, 30 * ONE, 1000 * ONE
        c.request("deposit", BOB, 100 * ONE)
        c.now += 2 * DAY
        self.keeper.round()
        self.assertEqual(c.proposal, 1000 * ONE)
        self.dog.round()
        self.assertEqual(c.claimable["deposit"][BOB], 100 * ONE)

    def test_bad_shares_are_refused(self):
        d = {"contracts": {"privateCreditAdapter": "A", "etherfuseAdapter": "B"}}
        self.assertEqual(kp.allocation_targets(d), {"privateCreditAdapter": 10_000})
        for bad in ({"nope": 100}, {"privateCreditAdapter": 9000, "etherfuseAdapter": 2000},
                    {"privateCreditAdapter": -1}, {"privateCreditAdapter": 0.8}):
            with self.assertRaises(SystemExit):
                kp.allocation_targets({**d, "allocation": bad})

    def test_unknown_adapter_and_cap_alert(self):
        k = object.__new__(kp.Keeper)
        k.c, k.targets, k.codes, k.log = ({"allocationEngine": "E", "privateCreditAdapter": "A", "etherfuseAdapter": "B"},
                                          self.SHARES, set(), lambda *a: None)
        listed, caps = ["A", "B"], {"A": 10_000, "B": 2000}
        k.view = lambda c, fn, *a: listed if fn == "adapters" else {"cap_bps": caps[a[-1]]}
        k.check_adapters()
        self.assertEqual(k.codes, set())
        caps["B"] = 0
        k.check_adapters()
        self.assertEqual(k.codes, {"adapter.cap"})
        listed.append("X")
        k.check_adapters()
        self.assertEqual(k.codes, {"adapter.cap", "adapter.unknown"})


class WholeCycle(Base):
    def test_deposit_and_partial_redemption_to_the_end(self):
        c = self.setup(liquid=0, units=1000 * 10 ** 6)
        self.settled()
        c.request("redeem", ALICE, 100 * ONE)
        c.request("deposit", BOB, 40 * ONE)
        c.now += DAY + 1
        self.keeper.round()
        self.dog.round()
        self.assertEqual(c.claimable, {"deposit": {BOB: 40 * ONE}, "redeem": {ALICE: 40 * ONE}})
        self.keeper.round()
        self.assertEqual(c.claimable, {"deposit": {}, "redeem": {}})
        self.assertEqual(c.view("VAULT", "pending_redeem_request", "--controller", ALICE), str(60 * ONE))
        self.assertEqual(self.keeper.disk["exit_plan"]["missing"], 60 * ONE)


class Replace(Base):
    """A NAV published between the proposal and the settlement."""

    def overtaken(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.keeper.round()
        c.now += 60
        c.nav, c.nav_ts = ONE + 20_000, c.now  # +20 bps
        self.assertIn("valuation.mismatch", self.dog.round().codes)
        return c

    def test_replaced_then_settled_without_the_multisig(self):
        c = self.overtaken()
        c.now += 900
        self.keeper.round()
        self.assertEqual(self.dog.round().codes, set())
        self.assertEqual(c.fns(), ["propose_valuation", "propose_valuation", "settle"])
        self.assertEqual(c.settled_total, 1000 * (ONE + 20_000))
        self.keeper.round()
        self.assertEqual(len(c.sent), 3)  # the new NAV is the settled one: nothing more is due

    def test_not_more_often_than_the_limit_even_after_a_restart(self):
        c = self.overtaken()
        for _ in range(3):  # a new Keeper from the state file each time
            c.now += 200
            self.keeper.round()
        self.assertEqual(len(c.sent), 1)
        c.now += 300
        self.keeper.round()
        self.assertEqual(len(c.sent), 2)
        c.nav += 20_000
        c.now += 800
        self.keeper.round()
        self.assertEqual(len(c.sent), 2)

    def test_within_tolerance_it_stands(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.keeper.round()
        c.nav += 5_000
        c.now += 900
        self.keeper.round()
        self.assertEqual(len(c.sent), 1)

    def test_held_like_a_first_proposal(self):
        c = self.overtaken()
        c.now += 900
        self.keeper.round(codes={"price.held"})
        self.assertEqual(len(c.sent), 1)

    def test_more_than_three_times_alerts_and_the_delay_runs_from_the_first(self):
        c = self.overtaken()
        for i in range(4):
            c.now += 900
            c.nav += 20_000
            k = self.keeper.round()
            self.assertEqual("valuation.replaced" in k.codes, i == 3, i)
        self.assertEqual(len(c.sent), 5)
        c.now += 300
        self.assertLessEqual({"valuation.replaced", "valuation.pending"}, self.keeper.round().codes)
        self.dog.round()
        self.assertEqual(self.keeper.round().codes, set())

    def test_the_owners_number_stands(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.settled()
        c.proposal = 900 * ONE  # a credit loss, by owner_propose_valuation
        self.keeper.round()
        c.now += 5000
        self.keeper.round()
        self.assertEqual(c.proposal, 900 * ONE)

    def test_settled_just_before_the_replacement_lands(self):
        c = self.overtaken()
        c.now += 900
        c.before["propose_valuation"] = lambda: c.do_settle("agv-settler", {
            "total_assets": c.proposal, "mode": '"None"', "redeem_picks": "[]"})
        k = self.keeper.round()
        self.assertEqual(k.codes, set())
        self.assertEqual(k.s["settled"]["total"], 1000 * ONE)
        self.assertEqual((k.s["proposal"]["again"], k.s["proposal"]["first"]), (0, c.now))  # a proposal of its own
        self.dog.round()
        self.assertIsNone(c.proposal)

    def test_settled_just_before_and_the_vault_refuses_ours(self):
        c = self.overtaken()
        c.now += 900

        def settle():
            c.do_settle("agv-settler", {"total_assets": c.proposal, "mode": '"None"', "redeem_picks": "[]"})
            c.valid = True  # a lifespan is set: no proposal while it is fresh
        c.before["propose_valuation"] = settle
        k = self.keeper.round()
        self.assertEqual(k.codes, set())
        self.assertIsNone(k.s["proposal"])
        self.assertEqual(k.s["settled"]["total"], 1000 * ONE)

    def test_replaced_while_the_watchdog_settles(self):
        c = self.setup(units=1000 * 10 ** 6)
        self.keeper.round()
        c.before["settle"] = lambda: c.do_propose_valuation("agv-keeper", {"total_assets": 1000 * ONE + 1})
        self.assertEqual(self.dog.round().codes, set())  # refused by the vault, and no alert
        self.dog.round()
        self.assertIsNone(c.proposal)

    def test_a_refused_replacement_leaves_the_first(self):
        c = self.overtaken()
        c.now += 900
        c.oracle_gap = -10 * ONE
        self.assertIn("valuation.gap", self.keeper.round().codes)
        c.oracle_gap = 0
        c.now += 900
        self.keeper.round()
        self.assertEqual(c.proposal, 1000 * (ONE + 20_000))

    def test_crash_once_it_landed(self):
        c = self.overtaken()
        c.now += 900
        c.after["propose_valuation"] = Crash()
        with self.assertRaises(Crash):
            self.keeper.round()
        k = self.keeper.round()
        self.assertEqual((len(c.sent), k.s["proposal"]["again"], k.s["proposal"]["mine"]), (2, 1, True))

    def test_crash_and_it_never_landed(self):
        c = self.overtaken()
        c.now += 900
        c.refuse["propose_valuation"] = "connection reset"
        self.keeper.round()
        c.refuse.clear()
        c.now += 60
        self.keeper.round()  # it can still land
        self.assertEqual(len(c.sent), 1)
        c.now += 900
        self.keeper.round()
        self.assertEqual(c.proposal, 1000 * (ONE + 20_000))

    def test_crash_and_it_landed_late(self):
        c = self.overtaken()
        c.now += 900
        c.refuse["propose_valuation"] = "connection reset"
        self.keeper.round()
        c.now += 60
        self.keeper.round()
        c.proposal = 1000 * (ONE + 20_000)
        self.assertTrue(self.keeper.round().s["proposal"]["mine"])


if __name__ == "__main__":
    unittest.main()
