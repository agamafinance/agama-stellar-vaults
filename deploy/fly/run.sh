#!/usr/bin/env bash
# The keeper loop on Fly.io (testnet). Each round, in order, as in the GitHub workflow:
#   1. keeper round: reconcile Safe/adapter (guardian freeze), price relay, queue, sweep, health, TTL
#   2. CCTP relay: completes the adapter's burns on Ethereum (to the treasury Safe)
#   3. partner cycle (testnet dedicated set): subscriptions and redemptions through the Safe's Roles
#   4. a second keeper round when a redemption came back, to pay the queue at once
# State lives on the /data volume. Signers come from Fly secrets; nothing is baked into the image.
set -uo pipefail

: "${INTERVAL:=900}"
DATA=${DATA:-/data}
DEP=deployments/testnet-app.json
ID="$HOME/.config/stellar/identity"
mkdir -p "$ID" "$DATA" && chmod 700 "$ID"

for role in reporter keeper curator operator guardian; do
  var="AGV_$(echo "$role" | tr a-z A-Z)_TOML"
  if [ -n "${!var:-}" ]; then
    printf '%s\n' "${!var}" > "$ID/agv-$role.toml"
    chmod 600 "$ID/agv-$role.toml"
  fi
done
for role in reporter keeper curator operator guardian; do
  [ -f "$ID/agv-$role.toml" ] || { echo "ALERT missing secret AGV_$(echo $role | tr a-z A-Z)_TOML"; exit 1; }
  echo "agv-$role $(stellar keys address agv-$role)"
done
for k in RELAYER_KEY PARTNER_OPERATOR_KEY TREASURY_BOT_KEY; do
  [ -n "${!k:-}" ] || { echo "ALERT missing secret $k"; exit 1; }
done

# Telegram (ALERT_TELEGRAM_TOKEN + ALERT_TELEGRAM_CHAT secrets): every ALERT line of every
# step goes through alert.py, which sends it (deduplicated, transient RPC errors only when
# they repeat). Without the secrets alert.py only echoes.
export ALERT_STATE="$DATA/alert-state.json"
notify() { python3 -u scripts/alert.py tee; }
keeper() {
  python3 -u scripts/keeper.py --deployment "$DEP" --once --state "$DATA/keeper-state.json" --allow-stale-nav \
    --curator agv-curator --operator agv-operator --sweep-min 1 --guardian agv-guardian \
    --cycle-state "$DATA/cycle-state.json"
}
python3 scripts/alert.py send "keeper started (machine ${FLY_MACHINE_ID:-local}, every ${INTERVAL} s)"

while true; do
  start=$(date +%s)
  echo "=== round $(date -u +%FT%TZ)"
  { keeper || echo "ALERT keeper round exited $?"; } 2>&1 | notify
  { python3 -u scripts/cctp_relay.py --deployment "$DEP" --state "$DATA/relay-state.json" \
    || echo "ALERT cctp relay exited $?"; } 2>&1 | notify
  { python3 -u scripts/partner_cycle.py --deployment "$DEP" --state "$DATA/cycle-state.json" \
    || echo "ALERT partner cycle exited $?"; } 2>&1 | tee /tmp/cycle.log | notify
  if grep -q "partner: redemption received" /tmp/cycle.log; then
    { keeper || echo "ALERT keeper round exited $?"; } 2>&1 | notify
  fi
  took=$(( $(date +%s) - start ))
  echo "=== round done in ${took} s; next in ${INTERVAL} s"
  python3 scripts/alert.py heartbeat "keeper alive; last round ${took} s, Safe/adapter reconcile every ${INTERVAL} s"
  sleep "$INTERVAL"
done
