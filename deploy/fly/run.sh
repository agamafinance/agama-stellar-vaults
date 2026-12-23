#!/usr/bin/env bash
# The keeper loop on Fly.io (testnet, or mainnet with DEP=deployments/mainnet.json: docs/MAINNET.md). Each round, in order, as in the GitHub workflow:
#   1. keeper round: reconcile Safe/adapter (alerts; the separate guardian watchdog freezes), price relay
#      (pushed again at least every 2 h: the watchdog reads that as the keeper being alive), epochs (docs/ASYNC_VAULT.md: unwind for the
#      redemptions, claims, valuation proposal; the watchdog settles it), sweep, health, TTL
#   2. CCTP relay: completes the adapter's burns on Ethereum (to the treasury Safe)
#   3. partner cycle (testnet dedicated set): subscriptions and redemptions through the Safe's Roles
#   1b. activity feed: deposits and exit requests on Telegram (large ones at once, an hourly summary)
#   4. a second keeper round when a redemption came back, to bring its USDC to the vault at once
# State lives on the /data volume. Signers come from Fly secrets; nothing is baked into the image.
set -uo pipefail

: "${INTERVAL:=900}"
DATA=${DATA:-/data}
DEP=${DEP:-deployments/testnet-app.json}
NET=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["network"])' "$DEP")
ID="$HOME/.config/stellar/identity"
# mainnet: stellar-cli ships no RPC for it; a paid one in STELLAR_MAINNET_RPC (secret)
[ "$NET" = mainnet ] && stellar network add mainnet --rpc-url "${STELLAR_MAINNET_RPC:-https://mainnet.sorobanrpc.com}" \
  --network-passphrase "Public Global Stellar Network ; September 2015" >/dev/null 2>&1
mkdir -p "$ID" "$DATA" && chmod 700 "$ID"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama $NET · keeper}"
die() { echo "ALERT [config.secret] $1"; python3 scripts/alert.py alert "[config.secret] $1: the keeper is not running"; sleep 600; exit 1; }

# A stop (deploy, restart) lands between steps: the step in progress finishes and saves its state.
# The scripts also write their state after every on-chain step, so even a hard kill resumes cleanly.
stop=0
trap 'stop=1; echo "=== stop requested: finishing the current step"' TERM INT
stopping() { [ "$stop" = 1 ] && { echo "=== stopped cleanly"; exit 0; }; return 0; }

for role in reporter keeper curator operator; do
  var="AGV_$(echo "$role" | tr a-z A-Z)_TOML"
  if [ -n "${!var:-}" ]; then
    printf '%s\n' "${!var}" > "$ID/agv-$role.toml"
    chmod 600 "$ID/agv-$role.toml"
  fi
done
# reporter (price relay) and keeper (valuation manager, fee payer) always; curator + operator (sweep, booking the partner's fills)
# are required on testnet and optional on mainnet, where without them a person allocates and books.
need="reporter keeper"
[ "$NET" = testnet ] && need="$need curator operator"
for role in $need; do
  [ -f "$ID/agv-$role.toml" ] || die "missing secret AGV_$(echo $role | tr a-z A-Z)_TOML"
done
for role in reporter keeper curator operator; do
  [ -f "$ID/agv-$role.toml" ] && echo "agv-$role $(stellar keys address agv-$role)"
done
SWEEP=()
if [ -f "$ID/agv-curator.toml" ] && [ -f "$ID/agv-operator.toml" ]; then
  # once an hour, invest what waits above the reserve if it is SWEEP_MIN (1,000 USDC) or more; less, down to
  # SWEEP_FLOOR, leaves after SWEEP_MAX_WAIT (docs/MAINNET.md)
  SWEEP=(--curator agv-curator --operator agv-operator --sweep-min "${SWEEP_MIN:-1000}" --sweep-every "${SWEEP_EVERY:-3600}"
         --sweep-max-wait "${SWEEP_MAX_WAIT:-86400}" --sweep-floor "${SWEEP_FLOOR:-10}")
fi
# testnet: the partner's Sepolia set publishes no weekly NAV, its price is relayed anyway; never on mainnet
STALE=()
[ "$NET" = testnet ] && STALE=(--allow-stale-nav)
for k in RELAYER_KEY TREASURY_BOT_KEY; do
  [ -n "${!k:-}" ] || die "missing secret $k"
done
# PARTNER_OPERATOR_KEY plays the partner's side (NAV, window, matching) on the testnet dedicated set only
if [ "$NET" = testnet ]; then
  [ -n "${PARTNER_OPERATOR_KEY:-}" ] || die "missing secret PARTNER_OPERATOR_KEY"
elif [ -n "${PARTNER_OPERATOR_KEY:-}" ]; then
  die "PARTNER_OPERATOR_KEY must not be set on mainnet"
fi

# Telegram (ALERT_TELEGRAM_TOKEN + ALERT_TELEGRAM_CHAT secrets): every ALERT line of every step goes
# through alert.py, which turns its code into a readable message (docs/ALERTS.md), reminds while it lasts
# and says when it is resolved. Without the secrets alert.py only echoes.
notify() { python3 -u scripts/alert.py tee "$1"; }
# An unchanged price is pushed again every REFRESH seconds (each push is a Soroban write, about 0.12 XLM):
# the watchdog takes a price over 3 h old for a dead keeper.
REFRESH=${REFRESH:-7200}
keeper() {
  python3 -u scripts/keeper.py --deployment "$DEP" --once --state "$DATA/keeper-state.json" "${STALE[@]}" \
    "${SWEEP[@]}" --min-xlm "${MIN_XLM:-50}" --refresh "$REFRESH" --propose-every "${PROPOSE_EVERY:-86400}" \
    --exits-every "${EXITS_EVERY:-86400}" \
    --repropose-every "${REPROPOSE_EVERY:-900}" --tolerance-bps "${TOLERANCE_BPS:-10}" \
    --settle-delay "${SETTLE_DELAY:-3600}" --redeem-wait-days "${REDEEM_WAIT_DAYS:-3}" \
    --cycle-state "$DATA/cycle-state.json" --status "$DATA/status.json"
}
python3 scripts/alert.py info "Keeper démarré (machine ${FLY_MACHINE_ID:-local}, un tour toutes les $((INTERVAL / 60)) min)"

while true; do
  start=$(date +%s)
  echo "=== round $(date -u +%FT%TZ)"
  { keeper || echo "ALERT [step.exit] keeper round exited $?"; } 2>&1 | notify keeper
  # deposits and exits on Telegram: large ones at once, the hour's summary silently (docs/ALERTS.md)
  { python3 -u scripts/activity.py --deployment "$DEP" --state "$DATA/activity-state.json" --status "$DATA/status.json" \
    || echo "ALERT [step.exit] activity feed exited $?"; } 2>&1 | notify activity
  stopping
  { python3 -u scripts/cctp_relay.py --deployment "$DEP" --state "$DATA/relay-state.json" \
    || echo "ALERT [step.exit] cctp relay exited $?"; } 2>&1 | notify cctp
  stopping
  : > /tmp/cycle.log
  if [ -f "$ID/agv-operator.toml" ]; then
    # the cycle books fills on Stellar with the operator key; without it (mainnet, by choice) a person does
    { python3 -u scripts/partner_cycle.py --deployment "$DEP" --state "$DATA/cycle-state.json" \
        --keeper-state "$DATA/keeper-state.json" || echo "ALERT [step.exit] partner cycle exited $?"; } 2>&1 | tee /tmp/cycle.log | notify partner
  fi
  stopping
  if grep -q "partner: redemption received" /tmp/cycle.log; then
    { keeper || echo "ALERT [step.exit] keeper round exited $?"; } 2>&1 | notify keeper
  fi
  took=$(( $(date +%s) - start ))
  echo "=== round done in ${took} s; next in ${INTERVAL} s"
  python3 scripts/alert.py summary "$DATA/status.json" >/dev/null  # the daily report (once a day)
  # dead-man switch (optional): an outside monitor that alerts when these pings stop, e.g. healthchecks.io
  [ -n "${HEALTHCHECK_URL:-}" ] && python3 -c 'import sys,urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10)' \
    "$HEALTHCHECK_URL" >/dev/null 2>&1
  stopping
  sleep "$INTERVAL" & wait $!   # a stop during the sleep exits at once
  stopping
done
