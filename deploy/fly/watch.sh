#!/usr/bin/env bash
# The guardian watchdog on Fly.io (testnet, or mainnet with DEP=deployments/mainnet.json), a separate app from the keeper (agama-guardian-testnet). It holds
# only the guardian key, which can freeze and never move or price anything, so a compromised keeper machine
# cannot both cause a Safe/adapter gap and suppress the freeze. Every INTERVAL seconds:
#   - reconciliation: Safe fund shares (Ethereum RPC quorum) against the adapter's units less the asks in flight,
#     read from the matching engine's OrderPosted events and the adapter's redemption_received (an ask waiting
#     days for the partner's window is not a gap); a gap above 2% for RECON_ROUNDS rounds in a row (2 h) makes
#     the guardian halt the feed and pause the engine and the vault;
#   - NAV check: the Stellar price against the fund's NAV read on Ethereum (WATCH_RPCS: the watchdog's own
#     providers); above the NAV for 45 min, or 50 bps either way, freezes at once;
#   - keeper liveness: the keeper re-pushes the fund share price every hour, so a price older than 3 h means the
#     keeper is down, whatever the reason.
# ALERT lines go to Telegram; HEALTHCHECK_URL (optional) is pinged after every round, so this machine dying
# alerts too.
set -uo pipefail

: "${INTERVAL:=300}"
: "${RECON_ROUNDS:=24}"   # 24 rounds of 5 min: 2 h
: "${SILENT_AFTER:=10800}"
DATA=${DATA:-/tmp/watch}
DEP=${DEP:-deployments/testnet-app.json}
NET=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["network"])' "$DEP")
ID="$HOME/.config/stellar/identity"
mkdir -p "$ID" "$DATA" && chmod 700 "$ID"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama $NET · watchdog}"

if [ -z "${AGV_GUARDIAN_TOML:-}" ]; then
  echo "ALERT [config.secret] missing secret AGV_GUARDIAN_TOML"
  python3 scripts/alert.py alert "[config.secret] missing secret AGV_GUARDIAN_TOML: the guardian watchdog is not running"
  sleep 600; exit 1
fi
printf '%s\n' "$AGV_GUARDIAN_TOML" > "$ID/agv-guardian.toml" && chmod 600 "$ID/agv-guardian.toml"
echo "agv-guardian $(stellar keys address agv-guardian)"

stop=0
trap 'stop=1' TERM INT
python3 scripts/alert.py info "Watchdog démarré (machine ${FLY_MACHINE_ID:-local}, un tour toutes les $((INTERVAL / 60)) min)"
while [ "$stop" = 0 ]; do
  echo "=== watch $(date -u +%FT%TZ)"
  { python3 -u scripts/keeper.py --deployment "$DEP" --once --watch --caller agv-guardian --guardian agv-guardian \
      --state "$DATA/watch-state.json" --cycle-state /nonexistent --recon-rounds "$RECON_ROUNDS" \
      --silent-after "$SILENT_AFTER" ${WATCH_RPCS:+--rpcs "$WATCH_RPCS"} || echo "ALERT [step.exit] watch round exited $?"; } 2>&1 | python3 -u scripts/alert.py tee watch
  [ -n "${HEALTHCHECK_URL:-}" ] && python3 -c 'import sys,urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10)' \
    "$HEALTHCHECK_URL" >/dev/null 2>&1
  [ "$stop" = 1 ] && break
  sleep "$INTERVAL" & wait $!
done
echo "=== stopped cleanly"
