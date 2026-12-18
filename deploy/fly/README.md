# Keeper on Fly.io (testnet)

One machine (`agama-keeper-testnet`, Frankfurt, shared-cpu-1x, 512 MB) runs [`run.sh`](run.sh) in a loop, every
`INTERVAL` seconds (900):

1. `keeper.py --once`: Safe/adapter reconciliation (the guardian freezes on a lasting gap), fund share price relay,
   redemption queue, sweep of new deposits to the partner, health checks, daily TTL extension;
2. `cctp_relay.py`: completes the adapter's CCTP burns on Ethereum (minted to the treasury Safe);
3. `partner_cycle.py`: subscriptions and redemptions on the partner's dedicated testnet set, through the Safe's
   Zodiac Roles;
4. a second keeper round when a redemption came back, so the queue is paid in the same round.

Round state (`keeper-state.json`, `relay-state.json`, `cycle-state.json`) lives on the `keeper_state` volume at
`/data`. The image holds no key: signers are Fly secrets.

| Secret | What |
| --- | --- |
| `AGV_REPORTER_TOML`, `AGV_KEEPER_TOML`, `AGV_CURATOR_TOML`, `AGV_OPERATOR_TOML`, `AGV_GUARDIAN_TOML` | stellar-cli identity files (`~/.config/stellar/identity/agv-*.toml`) |
| `RELAYER_KEY` | Sepolia relayer, no role, a little ETH |
| `TREASURY_BOT_KEY` | the Safe's Roles member (holds nothing) |
| `PARTNER_OPERATOR_KEY` | testnet only: the partner's side of the dedicated set |
| `ALERT_TELEGRAM_TOKEN`, `ALERT_TELEGRAM_CHAT` (optional) | Telegram bot token and chat id for the alerts |

## Alerts (Telegram)

Every step's output goes through [`alert.py`](../../scripts/alert.py) `tee`: lines are logged as before, and each
`ALERT` line is also sent to Telegram, prefixed `Agama testnet`. That covers a guardian freeze, a Safe/adapter
gap, a stuck redemption, a failed step. To keep it quiet:

- `WARN` lines (stale NAV relayed, one RPC out of six down) stay in the logs only;
- the same alert (numbers ignored) is sent again at most every 6 h (`ALERT_REPEAT_SECS`);
- a transient RPC error (rate limit, queue full, timeout) is sent only if it comes back the next round, together
  with its "step exited 1" follow-up;
- a start-up message, and a daily `keeper alive` heartbeat: no heartbeat for a day means the machine is down.

```sh
printf 'ALERT_TELEGRAM_TOKEN=%s\nALERT_TELEGRAM_CHAT=%s\n' "$TOKEN" "$CHAT" | fly secrets import -a agama-keeper-testnet
python3 scripts/alert.py send "test"          # locally, with the two variables exported
```

Token: create a bot with @BotFather. Chat id: send the bot a message, then read `chat.id` from
`https://api.telegram.org/bot<token>/getUpdates`.

## Deploy

```sh
# from the repository root
fly deploy . --config deploy/fly/fly.toml --dockerfile deploy/fly/Dockerfile --ha=false
fly logs -a agama-keeper-testnet
fly machine restart <id> -a agama-keeper-testnet     # a round now instead of waiting
```

The GitHub `keeper` workflow is the manual fallback (no schedule). Never run both at once: they share nonces and
state. Mainnet keeps the curator, operator and partner keys off this machine.

**Validated 2026-12-18**, Fly alone: 150 USDC deposited, swept, burned to the Safe, subscribed (150.688860 units);
150 agUSD queued, 150.280035 units redeemed through Roles, burned back, received, queue paid, 149.9753399 USDC
claimed. Reconciliation Safe = adapter at every round.
