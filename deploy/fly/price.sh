#!/usr/bin/env bash
# Publishes the CETES price on mainnet while the keeper does not run there (scripts/bond_price.py). One key: the oracle's
# reporter, which can only push prices, bounded by the oracle.
set -uo pipefail
: "${INTERVAL:=3600}"
DATA=${DATA:-/data}; DEP=${DEP:-deployments/mainnet.json}; ID="$HOME/.config/stellar/identity"
mkdir -p "$DATA" "$ID" && chmod 700 "$ID"
export ALERT_STATE="$DATA/alert-state.json" ALERT_PREFIX="${ALERT_PREFIX:-Agama mainnet · prix}" STELLAR_INCLUSION_FEE=100000
stellar network add mainnet --rpc-url "${STELLAR_MAINNET_RPC:-https://mainnet.sorobanrpc.com}" \
  --network-passphrase "Public Global Stellar Network ; September 2015" >/dev/null 2>&1
if [ -z "${AGV_REPORTER_TOML:-}" ]; then
  python3 scripts/alert.py alert "[config.secret] missing secret AGV_REPORTER_TOML: the bond price is not published"
  sleep 600; exit 1
fi
printf '%s\n' "$AGV_REPORTER_TOML" > "$ID/reporter.toml" && chmod 600 "$ID/reporter.toml"
python3 scripts/beat.py serve &   # the other machines ask it how old the last round is
stop=0; trap 'stop=1' TERM INT
while [ "$stop" = 0 ]; do
  { python3 -u scripts/bond_price.py --deployment "$DEP" --reporter reporter --refresh "${REFRESH:-86400}" \
      --move-bps "${MOVE_BPS:-50}" || echo "ALERT [step.exit] bond price exited $?"; } 2>&1 | python3 -u scripts/alert.py tee price
  python3 scripts/beat.py done
  [ "$stop" = 1 ] && break
  sleep "$INTERVAL" & wait $!
done
