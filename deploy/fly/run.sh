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

hook=()
[ -n "${ALERT_WEBHOOK:-}" ] && hook=(--webhook "$ALERT_WEBHOOK")
keeper() {
  python3 scripts/keeper.py --deployment "$DEP" --once --state "$DATA/keeper-state.json" --allow-stale-nav \
    --curator agv-curator --operator agv-operator --sweep-min 1 --guardian agv-guardian \
    --cycle-state "$DATA/cycle-state.json" "${hook[@]}"
}

while true; do
  start=$(date +%s)
  echo "=== round $(date -u +%FT%TZ)"
  keeper || echo "ALERT keeper round exited $?"
  python3 scripts/cctp_relay.py --deployment "$DEP" --state "$DATA/relay-state.json" \
    || echo "ALERT cctp relay exited $?"
  python3 scripts/partner_cycle.py --deployment "$DEP" --state "$DATA/cycle-state.json" | tee /tmp/cycle.log \
    || echo "ALERT partner cycle exited $?"
  if grep -q "partner: redemption received" /tmp/cycle.log; then
    keeper || echo "ALERT keeper round exited $?"
  fi
  echo "=== round done in $(( $(date +%s) - start )) s; next in ${INTERVAL} s"
  sleep "$INTERVAL"
done
