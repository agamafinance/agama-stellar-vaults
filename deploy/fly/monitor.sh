#!/usr/bin/env bash
# The closed mainnet launch's monitoring (scripts/monitor.py): reads only, no signing key. Replaced by run.sh and
# watch.sh once the partner is in production.
set -uo pipefail
: "${INTERVAL:=900}"
DATA=${DATA:-/data}; DEP=${DEP:-deployments/mainnet.json}
mkdir -p "$DATA"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama mainnet · surveillance}"
stellar network add mainnet --rpc-url "${STELLAR_MAINNET_RPC:-https://mainnet.sorobanrpc.com}" \
  --network-passphrase "Public Global Stellar Network ; September 2015" >/dev/null 2>&1
stop=0; trap 'stop=1' TERM INT
python3 scripts/alert.py info "Surveillance démarrée (un tour toutes les $((INTERVAL / 60)) min)"
while [ "$stop" = 0 ]; do
  python3 -u scripts/monitor.py --deployment "$DEP" --status "$DATA/status.json" > /tmp/monitor.log 2>&1
  seen=$?   # 3: something could not be read (health.error says what)
  { cat /tmp/monitor.log; [ "$seen" = 0 ] || [ "$seen" = 3 ] || echo "ALERT [step.exit] monitor exited $seen"; } \
    | python3 -u scripts/alert.py tee monitor
  { python3 -u scripts/activity.py --deployment "$DEP" --state "$DATA/activity-state.json" --status "$DATA/status.json" \
    || echo "ALERT [step.exit] activity feed exited $?"; } 2>&1 | python3 -u scripts/alert.py tee activity
  python3 scripts/alert.py summary "$DATA/status.json" >/dev/null
  # no ping after a round that did not see everything: the outside check then says so if it lasts
  [ "$seen" = 0 ] && [ -n "${HEALTHCHECK_URL:-}" ] && python3 -c 'import sys,urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10)' \
    "$HEALTHCHECK_URL" >/dev/null 2>&1
  [ "$stop" = 1 ] && break
  sleep "$INTERVAL" & wait $!
done
