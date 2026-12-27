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
python3 scripts/beat.py serve &   # the other machines ask it how old the last round is
PEERS=(keeper=agama-keeper-mainnet.internal:900 settler=agama-settler-mainnet.internal:900 prix=agama-price-mainnet.internal:7500)
machines() { # $@: options
  { python3 -u scripts/beat.py check --state "$DATA/peers.json" "$@" "${PEERS[@]}" \
    || echo "ALERT [step.exit] machine check exited $?"; } 2>&1 | python3 -u scripts/alert.py tee machines
}
stop=0; trap 'stop=1' TERM INT
python3 scripts/alert.py info "Surveillance démarrée (un tour toutes les $((INTERVAL / 60)) min)"
while [ "$stop" = 0 ]; do
  python3 -u scripts/monitor.py --deployment "$DEP" --status "$DATA/status.json" > /tmp/monitor.log 2>&1
  seen=$?   # 3: something could not be read (health.error says what)
  { cat /tmp/monitor.log; [ "$seen" = 0 ] || [ "$seen" = 3 ] || echo "ALERT [step.exit] monitor exited $seen"; } \
    | python3 -u scripts/alert.py tee monitor
  { python3 -u scripts/activity.py --deployment "$DEP" --state "$DATA/activity-state.json" --status "$DATA/status.json" \
    || echo "ALERT [step.exit] activity feed exited $?"; } 2>&1 | python3 -u scripts/alert.py tee activity
  machines
  python3 scripts/alert.py summary "$DATA/status.json" >/dev/null   # last: it lists what every check found
  python3 scripts/beat.py done
  # no ping after a round that did not see everything, nor when Telegram takes no message: the outside check then says so
  [ "$seen" = 0 ] && python3 scripts/alert.py reachable && [ -n "${HEALTHCHECK_URL:-}" ] && python3 -c 'import sys,urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10)' \
    "$HEALTHCHECK_URL" >/dev/null 2>&1
  [ "$stop" = 1 ] && break
  # until the next round, the other machines are looked at every minute: the alert says for how long one has been silent
  next=$((SECONDS + INTERVAL))
  while [ "$stop" = 0 ] && [ "$SECONDS" -lt "$next" ]; do
    sleep 60 & wait $!
    [ "$stop" = 1 ] || machines --quiet
  done
done
