#!/usr/bin/env bash
# Settles the mainnet vault without people while the partner is not in production (scripts/auto.py). ROLE is keeper on one
# app and settler on another: each machine holds that one key (ROLE_KEY_TOML), so neither settles a value alone.
set -uo pipefail
: "${INTERVAL:=120}" "${ROLE:?keeper or settler}"
DATA=${DATA:-/data}; DEP=${DEP:-deployments/mainnet.json}; ID="$HOME/.config/stellar/identity"
mkdir -p "$DATA" "$ID" && chmod 700 "$ID"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama mainnet · $ROLE}"
export STELLAR_INCLUSION_FEE="${STELLAR_INCLUSION_FEE:-100000}"
# the public RPCs refuse bursts: each round starts on another one, and a refused call goes to the next (NETWORK_ALT)
RPCS=("${STELLAR_MAINNET_RPC:-https://mainnet.sorobanrpc.com}" https://rpc.lightsail.network https://soroban-rpc.mainnet.stellar.gateway.fm)
export NETWORK_ALT=mainnet,mainnet-b,mainnet-c
networks() { # $1: round number
  local i=0 n
  for n in mainnet mainnet-b mainnet-c; do
    stellar network add "$n" --rpc-url "${RPCS[$((($1 + i) % 3))]}" \
      --network-passphrase "Public Global Stellar Network ; September 2015" >/dev/null 2>&1
    i=$((i + 1))
  done
}
if [ -z "${ROLE_KEY_TOML:-}" ]; then
  python3 scripts/alert.py alert "[config.secret] missing secret ROLE_KEY_TOML: the mainnet $ROLE is not running"
  sleep 600; exit 1
fi
printf '%s\n' "$ROLE_KEY_TOML" > "$ID/role.toml" && chmod 600 "$ID/role.toml"
python3 scripts/beat.py serve &   # the other machines ask it how old the last round is
stop=0; trap 'stop=1' TERM INT
python3 scripts/alert.py info "$ROLE mainnet démarré (un tour toutes les $((INTERVAL / 60)) min)"
round=0
while [ "$stop" = 0 ]; do
  networks $round; round=$((round + 1))
  { python3 -u scripts/auto.py "$ROLE" --deployment "$DEP" --key role --state "$DATA/$ROLE-state.json" \
      --propose-every "${PROPOSE_EVERY:-300}" || echo "ALERT [step.exit] $ROLE round exited $?"; } 2>&1 \
    | python3 -u scripts/alert.py tee "$ROLE"
  if [ "$ROLE" = keeper ]; then   # the monitor watches the others; this one watches the monitor
    { python3 -u scripts/beat.py check --state "$DATA/peers.json" surveillance=agama-monitor-mainnet.internal:2700 \
      || echo "ALERT [step.exit] machine check exited $?"; } 2>&1 | python3 -u scripts/alert.py tee machines
  fi
  python3 scripts/beat.py done
  [ "$stop" = 1 ] && break
  sleep "$INTERVAL" & wait $!
done
