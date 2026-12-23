#!/usr/bin/env bash
# Deploys the Agama contracts to Stellar testnet and wires them together:
# vault (agUSD), allocation engine, oracle (FSHARE feed), the private-credit adapter,
# which takes 100% of the capital, and (with BOND set) the Etherfuse Stablebond
# adapter, registered at a 0% cap that the owner can raise.
#
#   SOURCE=<stellar keys alias> USDC=<USDC SAC id> \
#   [CURATOR=<G..>] [OPERATOR=<G..>] [REPORTER=<G..>] [GUARDIAN=<G..>] [CONFIRMER=<G..>] \
#   [VALUATION_MANAGER=<G..>] [SETTLER=<G..>] [FEE_RECEIVER=<G.. or C..>] [OUT=deployments/x.json] \
#   [FEE_MANAGEMENT_BPS=0 FEE_PERFORMANCE_BPS=0 FEE_ENTRY_BPS=0 FEE_EXIT_BPS=0 FEE_HAIRCUT_BPS=0] \
#   [RESERVE_BPS=0] [LOSS_BUDGET_BPS=10] [ORACLE_RESOLUTION=172800] \
#   [FSHARE_MAX_AGE=<s>] [FSHARE_MAX_DEV_BPS=30] [FSHARE_UNLOCK_SECS=604800] \
#   [BOND=<Stablebond SAC id, e.g. CETES> BOND_CAP_BPS=0 BOND_OPERATOR=<G..> BOND_MAX_DEV_BPS=300] \
#   [CCTP_MESSENGER=<C..> CCTP_DOMAIN=0 CCTP_RECIPIENT=<0x 20-byte EVM address> \
#    CCTP_TRANSMITTER=<C.. MessageTransmitter>] \
#   [PARTNER_JSON=<the deployment's "partner" section; default: Sepolia staging>] \
#   ./scripts/deploy-testnet.sh
#
# SOURCE is the owner. Roles default to the owner; on mainnet the owner is a
# multisig and every role is a dedicated account; the valuation manager (the
# keeper's key) and the settler (the watchdog's) must be two different ones.
# FEE_EXIT_BPS is final: the exit rate can only decrease after deployment, so
# deployed at 0 it stays 0. The other rates can be set later, within their
# caps. With CCTP_* set, `dispatch`
# burns USDC through Circle CCTP to CCTP_RECIPIENT on the given domain (0 =
# Ethereum Sepolia) at standard finality and no fee; without them it hands
# USDC to the operator. Addresses are written to $OUT (default
# deployments/testnet.json).
#
# $OUT is rewritten after every step with "deployStatus": "partial"; running
# the script again with the same OUT resumes: contracts already deployed are
# reused and each wiring step checks the on-chain state before invoking. The
# final file has no deployStatus. Contracts are deployed with salts derived
# from a per-run seed kept in $OUT, so a deploy that landed but timed out is
# found again instead of deployed twice.
set -euo pipefail

NET=${NET:-testnet}
: "${SOURCE:?set SOURCE to a stellar keys alias}"
: "${USDC:?set USDC to the USDC contract id}"
if [ "$NET" = mainnet ]; then
  # docs/MAINNET.md: the deployer hands ownership to the multisig right after; every role is its own
  # account, the guardian (also the oracle's confirmer) included, and the partner section is explicit.
  [ "${I_MEAN_MAINNET:-}" = yes ] || { echo "mainnet: set I_MEAN_MAINNET=yes" >&2; exit 1; }
  : "${OUT:?mainnet: set OUT (deployments/mainnet.json)}"
  : "${CURATOR:?mainnet: set CURATOR}" "${OPERATOR:?mainnet: set OPERATOR}" "${REPORTER:?mainnet: set REPORTER}"
  : "${GUARDIAN:?mainnet: set GUARDIAN}" "${PARTNER_JSON:?mainnet: set PARTNER_JSON}"
  : "${CCTP_RECIPIENT:?mainnet: set CCTP_RECIPIENT (the treasury Safe)}"
  : "${VALUATION_MANAGER:?mainnet: set VALUATION_MANAGER (the keeper key)}" "${SETTLER:?mainnet: set SETTLER (the watchdog key)}"
  : "${FEE_RECEIVER:?mainnet: set FEE_RECEIVER}" "${FEE_EXIT_BPS:?mainnet: set FEE_EXIT_BPS (it can only decrease later)}"
  [ "$VALUATION_MANAGER" != "$SETTLER" ] || { echo "mainnet: the valuation manager and the settler must differ" >&2; exit 1; }
  [ "$USDC" = CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75 ] \
    || { echo "mainnet: USDC is not Circle's USDC contract" >&2; exit 1; }
  echo "$PARTNER_JSON" | jq -e '.evmChainId == 1' >/dev/null || { echo "mainnet: partner.evmChainId must be 1" >&2; exit 1; }
elif [ "$NET" != testnet ]; then
  echo "NET must be testnet or mainnet" >&2; exit 1
fi
ME=$(stellar keys address "$SOURCE")
CURATOR=${CURATOR:-$ME}
OPERATOR=${OPERATOR:-$ME}
REPORTER=${REPORTER:-$ME}
W=target/wasm32v1-none/release
DAY=86400
OUT=${OUT:-deployments/testnet.json}
RESERVE_BPS=${RESERVE_BPS:-0}
# Fills settle at the NAV, but ERC-4626 rounding and the AUSD/USDC pool (~2.5 bps each way)
# make every real fill lose a few bps: 0 would refuse them all. 10 bps of value a week.
LOSS_BUDGET_BPS=${LOSS_BUDGET_BPS:-10}
FSHARE_MAX_AGE=${FSHARE_MAX_AGE:-$((14*DAY))}
# The oracle bounds each push against the price at the start of the current
# window and of the previous one, so a stolen reporter key gains at most the
# bound every two windows. The fund's NAV steps once a week by APY/52 (8-12%:
# 15-23 bps). Two-day windows and a 30 bps bound: any honest step up to ~15%
# a year passes (even two steps 5 days apart), a thief gets ~0.6% a week before
# monitoring halts the feed (one-day windows and 50 bps allowed ~2%).
ORACLE_RESOLUTION=${ORACLE_RESOLUTION:-$((2*DAY))}
FSHARE_MAX_DEV_BPS=${FSHARE_MAX_DEV_BPS:-30}
BOND=${BOND:-}
BOND_CAP_BPS=${BOND_CAP_BPS:-0}
# The Etherfuse operator is its own account (it holds bonds and USDC in transit for that adapter
# only). A Stablebond priced in USD moves with its currency (CETES: MXN, ~1% on a bad day), so its
# feed gets a wider bound than the fund share's weekly NAV step.
BOND_OPERATOR=${BOND_OPERATOR:-$OPERATOR}
BOND_MAX_DEV_BPS=${BOND_MAX_DEV_BPS:-300}
GUARDIAN=${GUARDIAN:-}
# docs/ASYNC_VAULT.md: the valuation manager proposes the total assets, the settler recomputes and settles them.
# Neither can do the other's part.
VALUATION_MANAGER=${VALUATION_MANAGER:-$ME}
SETTLER=${SETTLER:-$ME}
FEE_RECEIVER=${FEE_RECEIVER:-$ME}
FEE_RATES=$(jq -cn --argjson m "${FEE_MANAGEMENT_BPS:-0}" --argjson p "${FEE_PERFORMANCE_BPS:-0}" \
  --argjson n "${FEE_ENTRY_BPS:-0}" --argjson x "${FEE_EXIT_BPS:-0}" --argjson h "${FEE_HAIRCUT_BPS:-0}" \
  '{management: $m, performance: $p, entry: $n, exit: $x, haircut: $h}')
# the fund share's NAV steps once a week and the step is public on Ethereum before the
# push: the vault's valuation releases each rise over a week, so a deposit
# timed around the push earns only the share of the step it held through.
FSHARE_UNLOCK_SECS=${FSHARE_UNLOCK_SECS:-$((7*DAY))}
# Where the keeper reads the partner (see scripts/keeper.py): Sepolia staging.
PARTNER_JSON=${PARTNER_JSON:-'{
    "evmChainId": 11155111,
    "rpcs": ["https://ethereum-sepolia-rpc.publicnode.com", "https://sepolia.drpc.org",
             "https://sepolia.gateway.tenderly.co", "https://sepolia.rpc.thirdweb.com"],
    "minRpcs": 3, "confirmations": 3,
    "masterVault": "0x1EF979B3b1fFA92b86Ea10125a70462C4380eDab",
    "oracle": "0xba503703F84d9f55402e3F83Cd814288032d17B0"}'}
# "pending": the partner is not in production. Everything is deployed, the fund share feed stays closed (no price, so
# nothing can be invested) until the owner opens it.
echo "$PARTNER_JSON" | jq -e '.status == "pending" or (.evmChainId and .rpcs and .masterVault and .oracle)' >/dev/null \
  || { echo "PARTNER_JSON must have evmChainId, rpcs, masterVault and oracle" >&2; exit 1; }

BRIDGE=null
if [ -n "${CCTP_RECIPIENT:-}" ]; then
  : "${CCTP_MESSENGER:?set CCTP_MESSENGER to the CCTP TokenMessengerMinter contract id}"
  [[ "$CCTP_RECIPIENT" =~ ^0x[0-9a-fA-F]{40}$ ]] \
    || { echo "CCTP_RECIPIENT must be a 0x-prefixed 20-byte hex address" >&2; exit 1; }
  CCTP_DOMAIN=${CCTP_DOMAIN:-0}
  [[ "$CCTP_DOMAIN" =~ ^[0-9]+$ ]] || { echo "CCTP_DOMAIN must be a number" >&2; exit 1; }
  R=$(echo "$CCTP_RECIPIENT" | tr 'A-F' 'a-f' | sed 's/^0x//')
  BRIDGE="{\"token_messenger\":\"$CCTP_MESSENGER\",\"domain\":$CCTP_DOMAIN,\"mint_recipient\":\"000000000000000000000000$R\",\"max_fee_bps\":0,\"min_finality\":2000}"
fi

# ---------------------------------------------------------------- progress file
VAULT="" ENGINE="" ORACLE="" PARTNER="" BONDS="" SEED=""
if [ -f "$OUT" ] && [ "$(jq -r '.deployStatus // empty' "$OUT")" = partial ]; then
  [ "$(jq -r .usdc "$OUT")" = "$USDC" ] || { echo "$OUT is a partial deploy for another USDC" >&2; exit 1; }
  VAULT=$(jq -r '.contracts.vault // empty' "$OUT")
  ENGINE=$(jq -r '.contracts.allocationEngine // empty' "$OUT")
  ORACLE=$(jq -r '.contracts.oracle // empty' "$OUT")
  PARTNER=$(jq -r '.contracts.privateCreditAdapter // empty' "$OUT")
  BONDS=$(jq -r '.contracts.etherfuseAdapter // empty' "$OUT")
  SEED=$(jq -r '.deploySeed // empty' "$OUT")
  echo "resuming partial deploy from $OUT" >&2
fi
SEED=${SEED:-$(openssl rand -hex 16)}

save() { # $1 = partial | complete
  mkdir -p "$(dirname "$OUT")"
  jq -n --arg usdc "$USDC" --arg me "$ME" --arg cur "$CURATOR" --arg op "$OPERATOR" --arg rep "$REPORTER" \
    --argjson reserve "$RESERVE_BPS" --argjson bridge "$BRIDGE" --argjson partner "$PARTNER_JSON" \
    --arg vault "$VAULT" --arg engine "$ENGINE" --arg oracle "$ORACLE" --arg adapter "$PARTNER" \
    --arg bonds "$BONDS" --arg bond "$BOND" --arg guardian "$GUARDIAN" --argjson res "$ORACLE_RESOLUTION" \
    --arg settler "$SETTLER" --arg vm "$VALUATION_MANAGER" --arg feer "$FEE_RECEIVER" --argjson fees "$FEE_RATES" \
    --arg bop "$BOND_OPERATOR" --arg status "$1" --arg seed "$SEED" --arg net "$NET" '
    {network: $net, usdc: $usdc, owner: $me, curator: $cur, operator: $op, reporter: $rep,
     guardian: (if $guardian == "" then null else $guardian end), oracleResolution: $res,
     valuationManager: $vm, settler: $settler, feeReceiver: $feer, feeRates: $fees,
     bond: (if $bond == "" then null else $bond end),
     bondOperator: (if $bond == "" then null else $bop end),
     reserveFloorBps: $reserve, partnerBridge: $bridge,
     contracts: ({vault: $vault, allocationEngine: $engine, oracle: $oracle, privateCreditAdapter: $adapter,
                  etherfuseAdapter: $bonds}
                 | with_entries(select(.value != ""))),
     partner: $partner}
    + (if $status == "partial" then {deployStatus: "partial", deploySeed: $seed} else {} end)' > "$OUT.tmp"
  # keep what else the file holds (mainnet: treasury, bondSymbol, the bridge's transmitter): this script's keys win
  if [ -f "$OUT" ]; then
    jq -s '(.[0] | del(.deployStatus, .deploySeed)) * .[1]' "$OUT" "$OUT.tmp" > "$OUT.merged" && mv "$OUT.merged" "$OUT.tmp"
  fi
  mv "$OUT.tmp" "$OUT"
}

stellar contract build --quiet 2>/dev/null || stellar contract build

# Testnet RPC submissions occasionally time out. `check` (a command) tells
# whether the step already landed: it is run before the first attempt and
# before each retry, so a retry never repeats a step that went through.
step() { # step <check-cmd or ""> <cmd...>
  local check=$1 n; shift
  for n in 1 2 3 4; do
    if [ -n "$check" ] && eval "$check" >/dev/null 2>&1; then return 0; fi
    "$@" && return 0
    echo "retry $n: ${*:1:12}" >&2; sleep 5
  done
  return 1
}
view() { stellar contract invoke --quiet --network "$NET" --source "$SOURCE" --send no --id "$1" -- "${@:2}"; }
invoke() { stellar contract invoke --quiet --network "$NET" --source "$SOURCE" --id "$1" -- "${@:2}" >/dev/null; }
exists() { stellar ledger entry fetch contract-data --network "$NET" --contract "$1" --instance 2>/dev/null \
  | jq -e '.entries | length > 0' >/dev/null; }

deploy() { # deploy <var> <wasm> <ctor args...>
  local var=$1 wasm=$2 salt id; shift 2
  if [ -n "${!var}" ]; then echo "$wasm ${!var} (already deployed)" >&2; return; fi
  salt=$(printf '%s:%s' "$SEED" "$wasm" | shasum -a 256 | cut -c1-64)
  id=$(stellar contract id wasm --network "$NET" --source "$SOURCE" --salt "$salt")
  step "exists $id" stellar contract deploy --quiet --network "$NET" --source "$SOURCE" --salt "$salt" \
    --wasm "$W/$wasm.wasm" -- "$@" >/dev/null
  exists "$id" || { echo "$wasm: deploy did not land at $id" >&2; exit 1; }
  printf -v "$var" '%s' "$id"
  echo "$wasm $id" >&2
  save partial
}

save partial
deploy VAULT agama_vault --owner "$ME" --asset "$USDC" --name "Agama USD" --symbol agUSD \
  --valuation_manager "$VALUATION_MANAGER" --settler "$SETTLER" --fee_receiver "$FEE_RECEIVER" --fee_rates "$FEE_RATES"
deploy ENGINE agama_allocation_engine --owner "$ME" --curator "$CURATOR" --vault "$VAULT" --asset "$USDC"
deploy ORACLE agama_oracle --owner "$ME" --base "{\"Stellar\":\"$USDC\"}" --decimals 7 --resolution "$ORACLE_RESOLUTION"

step "[ \"\$(view $ORACLE is_reporter --reporter $REPORTER)\" = true ]" \
  invoke "$ORACLE" set_reporter --reporter "$REPORTER" --allowed true
step "view $ORACLE feed_config --asset '{\"Other\":\"FSHARE\"}'" \
  invoke "$ORACLE" add_feed --asset '{"Other":"FSHARE"}' --max_deviation_bps "$FSHARE_MAX_DEV_BPS" \
  --unlock_secs "$FSHARE_UNLOCK_SECS"
save partial

deploy PARTNER agama_private_credit_adapter --owner "$ME" --config "{
  \"engine\":\"$ENGINE\",\"asset\":\"$USDC\",\"operator\":\"$OPERATOR\",\"oracle\":\"$ORACLE\",
  \"feed\":{\"Other\":\"FSHARE\"},\"unit_decimals\":6,\"max_age\":$FSHARE_MAX_AGE,\"max_slippage_bps\":100}"

if [ "$BRIDGE" != null ]; then
  # set_bridge / set_transmitter overwrite: repeating them is harmless.
  step "" invoke "$PARTNER" set_bridge --bridge "$BRIDGE"
  # Redemptions come back minted to the adapter itself (receive_redemption).
  if [ -n "${CCTP_TRANSMITTER:-}" ]; then
    step "" invoke "$PARTNER" set_transmitter --transmitter "\"$CCTP_TRANSMITTER\""
  fi
fi

step "[ \"\$(view $VAULT engine)\" = '\"$ENGINE\"' ]" invoke "$VAULT" set_engine --engine "$ENGINE"
# The constructor sets the launch settings of docs/ASYNC_VAULT.md; check them rather than trust the build.
is() { # is <view> <expected JSON>
  local got; got=$(view "$VAULT" "$1" | jq -cS .)
  [ "$got" = "$(jq -cnS "$2")" ] || { echo "vault $1 is $got, expected $2" >&2; exit 1; }
}
is valuation_manager "\"$VALUATION_MANAGER\""
is settler "\"$SETTLER\""
is fee_receiver "\"$FEE_RECEIVER\""
is fee_rates "$FEE_RATES"
is sync_mode '"None"'
is total_assets_lifespan 0
is redeem_cherry_pick true
is guardrails_active true
is guardrails '{"upper_rate": 10000, "lower_rate": -5000}'
is max_nav_gap_bps 50
# 1 USDC and 1 agUSD (7 decimals)
is min_deposit '"10000000"'
is min_redeem '"10000000"'
step "view $ENGINE adapter_info --adapter $PARTNER" \
  invoke "$ENGINE" register_adapter --adapter "$PARTNER" --originator PARTNER --jurisdiction LU --cap_bps 10000
step "" invoke "$ENGINE" set_reserve_floor --bps "$RESERVE_BPS"
step "" invoke "$PARTNER" set_loss_budget --loss_budget_bps "$LOSS_BUDGET_BPS"

if [ -n "$BOND" ]; then
  # Etherfuse Stablebonds for Stellar-side partners: registered at BOND_CAP_BPS
  # (0 = no capital until the owner raises the cap with set_adapter_cap). The
  # bond feed is created but not opened: an empty adapter needs no price, the
  # owner opens it (force_price) before raising the cap. The adapter's transit cap
  # (set_max_transit) is 0 too: the operator holds nothing until the owner sets it.
  BOND_FEED="{\"Stellar\":\"$BOND\"}"
  step "view $ORACLE feed_config --asset '$BOND_FEED'" \
    invoke "$ORACLE" add_feed --asset "$BOND_FEED" --max_deviation_bps "$BOND_MAX_DEV_BPS" --unlock_secs 0
  # Etherfuse is trusted on its own price (docs/NAV_PROTECTION.md): no confirmer on this feed, moves apply at
  # once, still bounded by the window and refused when the source is stale. The fund share feed keeps confirm.
  step "[ \"\$(view $ORACLE guard --asset '$BOND_FEED' | jq -r .confirm)\" = false ]" \
    invoke "$ORACLE" set_guard --asset "$BOND_FEED" \
    --guard '{"max_source_age":3600,"min_interval":300,"floor_secs":604800,"confirm":false}'
  deploy BONDS agama_etherfuse_adapter --owner "$ME" --config "{
    \"engine\":\"$ENGINE\",\"asset\":\"$USDC\",\"bond\":\"$BOND\",\"operator\":\"$BOND_OPERATOR\",
    \"oracle\":\"$ORACLE\",\"feed\":$BOND_FEED,\"max_age\":$((3*DAY)),\"max_slippage_bps\":100}"
  step "view $ENGINE adapter_info --adapter $BONDS" \
    invoke "$ENGINE" register_adapter --adapter "$BONDS" --originator EFUSE --jurisdiction MX --cap_bps "$BOND_CAP_BPS"
fi

if [ -n "$GUARDIAN" ]; then
  # The guardian can only stop: pause the vault and the engine, halt a feed.
  # Resuming is the owner's (unpause, force_price).
  for c in "$VAULT" "$ENGINE" "$ORACLE"; do
    step "" invoke "$c" set_guardian --guardian "\"$GUARDIAN\""
  done
fi

# NAV protection (docs/NAV_PROTECTION.md): reporter rises apply, and falls reach
# deposits, once the confirmer (the guardian watchdog, which reads the fund NAV
# on its own RPCs) confirms them. Without one, rises never apply. The oracle
# guard (source age, push interval, entry floor) starts at its contract defaults.
CONFIRMER=${CONFIRMER:-$GUARDIAN}
if [ -n "$CONFIRMER" ]; then
  step "[ \"\$(view $ORACLE confirmer)\" = '\"$CONFIRMER\"' ]" \
    invoke "$ORACLE" set_confirmer --confirmer "\"$CONFIRMER\""
fi

save complete
cat "$OUT"
echo "Next: the owner opens the FSHARE feed (force_price), then seeds the vault: request_deposit, propose_valuation 0"
echo "(valuation manager), settle 0 Deposit (settler), deposit to claim. The seed is never redeemed."
