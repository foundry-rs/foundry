#!/bin/bash
set -euo pipefail

# Deployment checks: forge script and forge create with optional --verify flag
# If VERIFIER_URL is set, adds --verify flag to deployment commands

# Fee token address, defaults to native fee token
FEE_TOKEN="${TEMPO_FEE_TOKEN:-0x20c0000000000000000000000000000000000000}"

# Build fee token args if not using native token (array for safe expansion)
FEE_TOKEN_ARG=()
if [[ "$FEE_TOKEN" != "0x20c0000000000000000000000000000000000000" ]]; then
  FEE_TOKEN_ARG=(--tempo.fee-token "$FEE_TOKEN")
fi

# If VERIFIER_URL is set, add the --verify flag to forge commands
VERIFY_ARG=()
if [[ -n "${VERIFIER_URL:-}" ]]; then
  VERIFY_ARG=(--verify --retries 10 --delay 10)
  echo -e "\n=== USING VERIFIER: $VERIFIER_URL ==="
else
  echo -e "\n=== VERIFIER_URL not set, skipping verification ==="
fi

echo -e "\n=== USING FEE TOKEN: $FEE_TOKEN ==="

wallet_json_field() {
  local wallet_json="$1"
  local field="$2"
  jq -r --arg field "$field" '(.data // .)[0][$field]' <<<"$wallet_json"
}

# A verification service can run out of worker containers after the deployment
# has already succeeded. Do not rerun forge create: that would broadcast a
# second deployment. Retry only source verification at the deployed address.
forge_create_with_verifier_recovery() {
  local output address chain_id constructor_args attempt

  if output=$(forge create "$@" 2>&1); then
    printf '%s\\n' "$output"
    return 0
  fi
  printf '%s\\n' "$output"

  # Only recover the exact upstream verifier capacity failure. Compilation
  # errors, transaction failures, and other verification errors remain fatal.
  if [[ -z "${VERIFIER_URL:-}" ||
        "$output" != *"There is no Container instance available at this time"* ]]; then
    return 1
  fi
  if [[ ! "$output" =~ Deployed[[:space:]]to:[[:space:]](0x[[:xdigit:]]{40}) ]]; then
    echo "ERROR: Verifier failed, but no confirmed deployed address was found" >&2
    return 1
  fi
  address="${BASH_REMATCH[1]}"
  chain_id=$(cast chain-id --rpc-url "$ETH_RPC_URL")
  constructor_args=$(cast abi-encode 'constructor(address)' "$FEE_TOKEN")
  echo "Verifier capacity was exhausted; retrying verification of $address without redeploying"

  for attempt in 1 2 3; do
    sleep 10
    if forge verify-contract "$address" src/Mail.sol:Mail \\
      --chain "$chain_id" --verifier sourcify --verifier-url "$VERIFIER_URL" \\
      --constructor-args "$constructor_args" --watch --retries 5 --delay 5; then
      echo "Source verification recovered on attempt $attempt"
      return 0
    fi
  done

  echo "ERROR: Verification still failed after three retries; deployment was not repeated" >&2
  return 1
}


echo -e "\n=== INIT TEMPO PROJECT ==="
tmp_dir=$(mktemp -d)
cd "$tmp_dir"
forge init -n tempo tempo-deploy
cd tempo-deploy

if [[ -n "${PRIVATE_KEY:-}" ]]; then
  echo -e "\n=== USING PROVIDED PRIVATE KEY ==="
  PK="$PRIVATE_KEY"
  ADDR="$(cast wallet address "$PK")"
  printf "\naddress: %s\n" "$ADDR"
else
  echo -e "\n=== CREATE AND FUND ADDRESS ==="
  wallet_json="$(cast wallet new --eoa --json)"
  ADDR="$(wallet_json_field "$wallet_json" address)"
  PK="$(wallet_json_field "$wallet_json" private_key)"

  for i in {1..100}; do
    OUT=$(cast rpc tempo_fundAddress "$ADDR" --rpc-url "$ETH_RPC_URL" 2>&1 || true)

    if echo "$OUT" | jq -e 'arrays' >/dev/null 2>&1; then
      echo "$OUT" | jq
      break
    fi

    echo "[$i] $OUT"
    sleep 0.2
  done

  printf "\naddress: %s\nprivate_key: %s\n" "$ADDR" "$PK"

  echo -e "\n=== WAIT FOR BLOCKS TO MINE ==="
  sleep 5
fi

echo -e "\n=== FORGE SCRIPT DEPLOY ==="
forge script ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"} script/Mail.s.sol --sig "run(string)" "$(date +%s%N)" --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"}

echo -e "\n=== FORGE SCRIPT DEPLOY WITH FEE TOKEN ==="
forge script ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"} script/Mail.s.sol --sig "run(string)" "$(date +%s%N)" --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"}

echo -e "\n=== FORGE CREATE DEPLOY ==="
forge_create_with_verifier_recovery ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"} src/Mail.sol:Mail --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"} --constructor-args "$FEE_TOKEN"

echo -e "\n=== FORGE CREATE DEPLOY WITH FEE TOKEN ==="
CHAIN_ID=$(cast chain-id --rpc-url "$ETH_RPC_URL")
if [[ ${#FEE_TOKEN_ARG[@]} -eq 0 ]]; then
  if [[ "$CHAIN_ID" == "4217" ]]; then
    echo "Skipping alternate fee token test on mainnet (chain 4217)"
  else
    # Test alternate fee tokens only on testnet
    forge_create_with_verifier_recovery --tempo.fee-token 0x20C0000000000000000000000000000000000002 src/Mail.sol:Mail --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"} --constructor-args "$FEE_TOKEN"
    forge_create_with_verifier_recovery --tempo.fee-token 0x20C0000000000000000000000000000000000003 src/Mail.sol:Mail --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"} --constructor-args "$FEE_TOKEN"
  fi
else
  forge_create_with_verifier_recovery ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"} src/Mail.sol:Mail --private-key "$PK" --rpc-url "$ETH_RPC_URL" --broadcast ${VERIFY_ARG[@]+"${VERIFY_ARG[@]}"} --constructor-args "$FEE_TOKEN"
fi

echo -e "\n=== DEPLOYMENT TESTS COMPLETE ==="
