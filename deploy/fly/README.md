# Machines on Fly.io

| App | Network | Role |
| --- | --- | --- |
| `agama-keeper-testnet` | testnet | keeper, below |
| `agama-guardian-testnet` | testnet | guardian watchdog and settler, below |
| `agama-monitor-mainnet` | **mainnet** | monitoring of the closed launch: [`monitor.sh`](monitor.sh), [`monitor.mainnet.toml`](monitor.mainnet.toml), `scripts/monitor.py`. It reads owners, roles, Wasm, deposit cap, balances, multisigs and the Safe every 15 minutes and alerts. It holds no key and sends no transaction |
| `agama-keeper-mainnet`, `agama-settler-mainnet` | **mainnet** | settle the vault without people while the partner is not in production: [`auto.sh`](auto.sh), `auto-keeper.mainnet.toml`, `auto-settler.mainnet.toml`, `scripts/auto.py`. One key each (`ROLE_KEY_TOML`) |
| `agama-price-mainnet` | **mainnet** | publishes the CETES price once a day while the vault holds some: [`price.sh`](price.sh), [`price.mainnet.toml`](price.mainnet.toml), `scripts/bond_price.py`. Its one key, `AGV_REPORTER_TOML`, can only push prices, bounded by the oracle |

`fly.mainnet.toml` and `watch.mainnet.toml` are the mainnet keeper and watchdog for the partner's fund. They are not deployed: they start with the
partner ([docs/MAINNET.md](../../docs/MAINNET.md)).

## Keeper (testnet)

One machine (`agama-keeper-testnet`, Frankfurt, shared-cpu-1x, 512 MB) runs [`run.sh`](run.sh) in a loop, every
`INTERVAL` seconds (900):

1. `keeper.py --once`: Safe/adapter reconciliation (alerts on a gap; the watchdog freezes on a lasting one), fund share price relay,
   epochs (USDC back for redemptions, claims, valuation proposal), sweep to the partner, health checks, daily TTL
   extension;
2. `cctp_relay.py`: completes the adapter's CCTP burns on Ethereum (minted to the treasury Safe);
3. `partner_cycle.py`: subscriptions and redemptions on the partner's dedicated testnet set, through the Safe's
   Zodiac Roles;
4. a second keeper round when a redemption came back, so its USDC is in the vault for the next settlement.

Round state (`keeper-state.json`, `relay-state.json`, `cycle-state.json`) lives on the `keeper_state` volume at
`/data`. The image holds no key: signers are Fly secrets.

| Secret | What |
| --- | --- |
| `AGV_REPORTER_TOML`, `AGV_KEEPER_TOML`, `AGV_CURATOR_TOML`, `AGV_OPERATOR_TOML` | stellar-cli identity files (`~/.config/stellar/identity/agv-*.toml`) |
| `HEALTHCHECK_URL` | healthchecks.io ping after every round (dead-man switch, check `agama-keeper-testnet`) |
| `RELAYER_KEY` | Sepolia relayer, no role, a little ETH |
| `TREASURY_BOT_KEY` | the Safe's Roles member (holds nothing) |
| `PARTNER_OPERATOR_KEY` | testnet only: the partner's side of the dedicated set |
| `ALERT_TELEGRAM_TOKEN`, `ALERT_TELEGRAM_CHAT` (optional) | Telegram bot token and chat id for the alerts |

| Variable (`fly.toml`, `fly.mainnet.toml`) | Default | What |
| --- | --- | --- |
| `PROPOSE_EVERY` | 86400 (testnet 1800, mainnet 691200) | propose a valuation when a request has waited this long (s); same value on the watchdog |
| `SETTLE_DELAY` | 3600 (mainnet 43200) | alert when a proposal is not settled after this (s) |
| `REPROPOSE_EVERY`, `TOLERANCE_BPS` | 900, 10 | a pending proposal further than this (bps) from the value computed now is replaced, at most this often (s); same tolerance on the watchdog |
| `REDEEM_WAIT_DAYS` | 3 (mainnet 8) | alert when a redemption has waited for USDC for this many days |
| `SWEEP_MIN`, `SWEEP_EVERY` | 1000, 3600 | USDC invested at once, and time between two decisions (s) |
| `SWEEP_MAX_WAIT`, `SWEEP_FLOOR` | 86400, 10 | a smaller amount leaves after this wait (s), never under the floor (USDC) |

## Alerts (Telegram)

Every step's output goes through [`alert.py`](../../scripts/alert.py) `tee`: lines are logged as before, and each
`ALERT [code] ...` line becomes a French message saying how serious it is, what is happening and what to do, with
the technical line under it. [docs/ALERTS.md](../../docs/ALERTS.md) explains the levels, the reminders, the
"Résolu" messages and the daily report, and lists every code.

```sh
printf 'ALERT_TELEGRAM_TOKEN=%s\nALERT_TELEGRAM_CHAT=%s\n' "$TOKEN" "$CHAT" | fly secrets import -a agama-keeper-testnet
python3 scripts/alert.py alert "[keeper.down] test"   # locally, with the two variables exported
```

Token: create a bot with @BotFather. Chat id: send the bot a message, then read `chat.id` from
`https://api.telegram.org/bot<token>/getUpdates`.

## Guardian watchdog (separate app)

`agama-guardian-testnet` (London) runs [`watch.sh`](watch.sh) from the same image with `AGV_GUARDIAN_TOML`,
`SETTLER_KEY`, the Telegram secrets and its own `HEALTHCHECK_URL`: Safe/adapter reconciliation with the power to freeze (24 rounds
of 5 min, 2 h) and keeper liveness (fund share price older than 3 h). The keeper machine has neither key.
It also settles valuations (docs/RUNBOOK.md, "Epochs"): `SETTLER_KEY` is the `agv-settler` identity, as an identity file
like the others or the bare `S...` secret key; it needs a few XLM and must be the vault's `set_settler` address. Without
it the watchdog still guards, and a proposal raises `settle.failed`. `TOLERANCE_BPS` (10) is the largest gap it accepts, `MAX_PICKS`
(30) the most redemptions one settlement pays.
Its state (`watch-state.json` with the freeze counter, `alert-state.json`) lives on the `guardian_state` volume at
`/data`, so a redeploy neither restarts the 2 h count nor repeats or loses an alert. Like the keeper, the machine is
then tied to its host: if the host dies, healthchecks.io reports the missing pings and the machine is recreated by
hand (`fly volumes create guardian_state -a agama-guardian-testnet -r lhr -s 1`, then deploy).

The watchdog cannot see the keeper's cycle state, so it reads the redemptions in flight from Ethereum itself: every
ask the Safe posted on the matching engine (`OrderPosted`, scanned incrementally into `watch-state.json`) counts in
full while it is open, filled or part-filled, until the adapter's `redemption_received` for its units shows on
Stellar. An ask held for days by the partner's weekly window is therefore never a gap. If that read fails, the round
gives no verdict (never a count of 0, which would be a false freeze); 6 such rounds in a row raise `watch.blind`.
The first deploy scans back ~11 days (80,000 blocks in 1,000-block chunks: 10 to 15 minutes on free RPCs, once).
Asks it finds already filled, with no receipt in view (older than the Soroban RPC's 7-day event window, or settled
by a retired adapter), count only as far as the Safe/adapter gap seen then explains them, newest first; the rest are
history. After a migration to a new adapter, delete `asks`, `ask_block`, `ask_boot_done`, `receipts` and
`receipt_cursor` from `watch-state.json` so the watchdog starts this way again.
The watchdog also goes with a clear majority of its RPCs (at least `minRpcs`, more than half) and names the odd one,
where the keeper's price relay needs them all; it caches the partner's decimals so one RPC hiccup at start-up does
not cost the round.

```sh
fly volumes create guardian_state -a agama-guardian-testnet -r lhr -s 1 -y   # once
fly deploy . --config deploy/fly/watch.toml --dockerfile deploy/fly/Dockerfile --ha=false
{ printf 'AGV_GUARDIAN_TOML="""\n'; cat ~/.config/stellar/identity/agv-guardian.toml; printf '"""\n'; } \
  | fly secrets import -a agama-guardian-testnet      # multi-line secrets: triple quotes
{ printf 'SETTLER_KEY="""\n'; cat ~/.config/stellar/identity/agv-settler.toml; printf '"""\n'; } \
  | fly secrets import -a agama-guardian-testnet
```

## Deploy

```sh
# from the repository root
fly deploy . --config deploy/fly/fly.toml --dockerfile deploy/fly/Dockerfile --ha=false
fly logs -a agama-keeper-testnet
fly machine restart <id> -a agama-keeper-testnet     # a round now instead of waiting
```

The GitHub `keeper` workflow is the manual fallback (no schedule). Its signers are secrets of the protected `keeper`
environment (none at repository level): a run waits for a maintainer's approval, only from `main`, and refuses to
send unless the Fly keeper is confirmed stopped (they share nonces, not state).

**Validated 2026-12-18**, Fly alone: 150 USDC deposited, swept, burned to the Safe, subscribed (150.688860 units);
150 agUSD queued, 150.280035 units redeemed through Roles, burned back, received, queue paid, 149.9753399 USDC
claimed. Reconciliation Safe = adapter at every round.
