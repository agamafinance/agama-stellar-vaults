#!/usr/bin/env bash
# Settles the mainnet vault without people while the partner is not in production (scripts/auto.py). ROLE is keeper on one
# app and settler on another: each machine holds that one key (ROLE_KEY_TOML), so neither settles a value alone.
set -uo pipefail
: "${INTERVAL:=300}" "${ROLE:?keeper or settler}"
DATA=${DATA:-/data}; DEP=${DEP:-deployments/mainnet.json}; ID="$HOME/.config/stellar/identity"
mkdir -p "$DATA" "$ID" && chmod 700 "$ID"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama mainnet · $ROLE}"
export STELLAR_INCLUSION_FEE="${STELLAR_INCLUSION_FEE:-100000}"
stellar network add mainnet --rpc-url "${STELLAR_MAINNET_RPC:-https://mainnet.sorobanrpc.com}" \
  --network-passphrase "Public Global Stellar Network ; September 2015" >/dev/null 2>&1
if [ -z "${ROLE_KEY_TOML:-}" ]; then
  python3 scripts/alert.py alert "[config.secret] missing secret ROLE_KEY_TOML: the mainnet $ROLE is not running"
  sleep 600; exit 1
fi
printf '%s\n' "$ROLE_KEY_TOML" > "$ID/role.toml" && chmod 600 "$ID/role.toml"
stop=0; trap 'stop=1' TERM INT
python3 scripts/alert.py info "$ROLE mainnet démarré (un tour toutes les $((INTERVAL / 60)) min)"
while [ "$stop" = 0 ]; do
  { python3 -u scripts/auto.py "$ROLE" --deployment "$DEP" --key role --state "$DATA/$ROLE-state.json" \
      --propose-every "${PROPOSE_EVERY:-600}" || echo "ALERT [step.exit] $ROLE round exited $?"; } 2>&1 \
    | python3 -u scripts/alert.py tee "$ROLE"
  [ "$stop" = 1 ] && break
  sleep "$INTERVAL" & wait $!
done
