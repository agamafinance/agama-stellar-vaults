#!/usr/bin/env bash
# Deploys the Agama contracts to Stellar testnet and wires them together:
# vault (agUSD), allocation engine, oracle (TKUSD feed) and the Tenka adapter,
# which takes 100% of the capital.
#
#   SOURCE=<stellar keys alias> USDC=<USDC SAC id> \
#   [CURATOR=<G..>] [OPERATOR=<G..>] [REPORTER=<G..>] [OUT=deployments/x.json] \
#   [RESERVE_BPS=0] [TKUSD_MAX_AGE=<s>] [TKUSD_MAX_DEV_BPS=50] [TKUSD_UNLOCK_SECS=604800] \
#   [CANCEL_DELAY=<ledgers, default 720>] \
#   [CCTP_MESSENGER=<C..> CCTP_DOMAIN=0 CCTP_RECIPIENT=<0x 20-byte EVM address> \
#    CCTP_TRANSMITTER=<C.. MessageTransmitter>] \
#   ./scripts/deploy-testnet.sh
#
# SOURCE is the owner. Roles default to the owner; on mainnet the owner is a
# multisig and every role is a dedicated account. With CCTP_* set, `dispatch`
# burns USDC through Circle CCTP to CCTP_RECIPIENT on the given domain (0 =
# Ethereum Sepolia) at standard finality and no fee; without them it hands
# USDC to the operator. Addresses are written to $OUT (default
# deployments/testnet.json).
set -euo pipefail

NET=testnet
: "${SOURCE:?set SOURCE to a stellar keys alias}"
: "${USDC:?set USDC to the testnet USDC contract id}"
ME=$(stellar keys address "$SOURCE")
CURATOR=${CURATOR:-$ME}
OPERATOR=${OPERATOR:-$ME}
REPORTER=${REPORTER:-$ME}
W=target/wasm32v1-none/release
DAY=86400
OUT=${OUT:-deployments/testnet.json}
RESERVE_BPS=${RESERVE_BPS:-0}
TKUSD_MAX_AGE=${TKUSD_MAX_AGE:-$((14*DAY))}
# tkUSD moves about 0.1% a week; a tight bound limits what a stolen reporter
# key can do before the feed halts (each window is one day).
TKUSD_MAX_DEV_BPS=${TKUSD_MAX_DEV_BPS:-50}
# tkUSD's NAV steps once a week and the step is public on Ethereum before the
# push: the vault's valuation releases each rise over a week, so a deposit
# timed around the push earns only the share of the step it held through.
TKUSD_UNLOCK_SECS=${TKUSD_UNLOCK_SECS:-$((7*DAY))}

stellar contract build --quiet 2>/dev/null || stellar contract build

# Testnet RPC submissions occasionally time out; retry, and treat a retry that
# fails only because the first attempt landed as success (checked by callers).
retry() { local n; for n in 1 2 3 4; do "$@" && return 0; echo "retry $n: $*" >&2; sleep 5; done; return 1; }
deploy() {
  local id
  id=$(retry stellar contract deploy --quiet --network "$NET" --source "$SOURCE" --wasm "$W/$1.wasm" -- "${@:2}")
  echo "$1 $id" >&2
  echo "$id"
}
invoke() { retry stellar contract invoke --quiet --network "$NET" --source "$SOURCE" --id "$1" -- "${@:2}" >/dev/null; }

VAULT=$(deploy agama_vault --owner "$ME" --asset "$USDC" --name "Agama USD" --symbol agUSD)
ENGINE=$(deploy agama_allocation_engine --owner "$ME" --curator "$CURATOR" --vault "$VAULT" --asset "$USDC")
ORACLE=$(deploy agama_oracle --owner "$ME" --base "{\"Stellar\":\"$USDC\"}" --decimals 7 --resolution $DAY)

invoke "$ORACLE" set_reporter --reporter "$REPORTER" --allowed true
invoke "$ORACLE" add_feed --asset '{"Other":"TKUSD"}' --max_deviation_bps "$TKUSD_MAX_DEV_BPS" \
  --unlock_secs "$TKUSD_UNLOCK_SECS"

TENKA=$(deploy agama_private_credit_adapter --owner "$ME" --config "{
  \"engine\":\"$ENGINE\",\"asset\":\"$USDC\",\"operator\":\"$OPERATOR\",\"oracle\":\"$ORACLE\",
  \"feed\":{\"Other\":\"TKUSD\"},\"unit_decimals\":6,\"max_age\":$TKUSD_MAX_AGE,\"max_slippage_bps\":100}")

BRIDGE=null
if [ -n "${CCTP_RECIPIENT:-}" ]; then
  : "${CCTP_MESSENGER:?set CCTP_MESSENGER to the CCTP TokenMessengerMinter contract id}"
  R=$(echo "$CCTP_RECIPIENT" | tr 'A-F' 'a-f' | sed 's/^0x//')
  BRIDGE="{\"token_messenger\":\"$CCTP_MESSENGER\",\"domain\":${CCTP_DOMAIN:-0},\"mint_recipient\":\"000000000000000000000000$R\",\"max_fee_bps\":0,\"min_finality\":2000}"
  invoke "$TENKA" set_bridge --bridge "$BRIDGE"
  # Redemptions come back minted to the adapter itself (receive_redemption).
  if [ -n "${CCTP_TRANSMITTER:-}" ]; then
    invoke "$TENKA" set_transmitter --transmitter "\"$CCTP_TRANSMITTER\""
  fi
fi

invoke "$VAULT" set_engine --engine "$ENGINE"
# Ledgers before a queued request can be cancelled (contract default 720, ~1 h).
if [ -n "${CANCEL_DELAY:-}" ]; then
  invoke "$VAULT" set_cancel_delay --ledgers "$CANCEL_DELAY"
fi
invoke "$ENGINE" register_adapter --adapter "$TENKA" --originator TENKA --jurisdiction LU --cap_bps 10000
invoke "$ENGINE" set_reserve_floor --bps "$RESERVE_BPS"

mkdir -p deployments
cat > "$OUT" <<JSON
{
  "network": "testnet",
  "usdc": "$USDC",
  "owner": "$ME",
  "curator": "$CURATOR",
  "operator": "$OPERATOR",
  "reporter": "$REPORTER",
  "reserveFloorBps": $RESERVE_BPS,
  "tenkaBridge": $BRIDGE,
  "contracts": {
    "vault": "$VAULT",
    "allocationEngine": "$ENGINE",
    "oracle": "$ORACLE",
    "privateCreditAdapter": "$TENKA"
  }
}
JSON
cat "$OUT"
echo "Next: the owner opens the TKUSD feed (force_price), then seeds the vault with a first deposit that is never redeemed."
