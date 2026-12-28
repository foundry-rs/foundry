#!/bin/bash
set -euo pipefail

# Tempo configurable account (T14: TIP-1107, TIP-1113) checks against a live network.
#
# Needs ETH_RPC_URL (a Tempo RPC that serves tempo_fundAddress) and optionally TEMPO_FEE_TOKEN.
# Skips itself when T14 is not active on the RPC's chain.

FEE_TOKEN="${TEMPO_FEE_TOKEN:-0x20c0000000000000000000000000000000000000}"
FEE_TOKEN_ARG=()
if [[ "$FEE_TOKEN" != "0x20c0000000000000000000000000000000000000" ]]; then
  FEE_TOKEN_ARG=(--tempo.fee-token "$FEE_TOKEN")
fi
RECIPIENT="0x4ef5DFf69C1514f4Dbf85aA4F9D95F804F64275F"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

T14_ACTIVE=$(cast rpc tempo_forkSchedule --rpc-url "$ETH_RPC_URL" \
  | jq -r '[.schedule[] | select(.name == "T14") | .active][0] // false')
if [[ "$T14_ACTIVE" != "true" ]]; then
  echo -e "\n=== SKIPPING CONFIGURABLE ACCOUNT TESTS (T14 is not active on this chain) ==="
  exit 0
fi

lower() { tr '[:upper:]' '[:lower:]' <<<"$1"; }

# Runs a command that must fail with output containing the expected error.
expect_failure() {
  local want="$1" out
  shift
  if out=$("$@" 2>&1); then
    echo "ERROR: expected failure with '$want', but the command succeeded: $out"
    exit 1
  fi
  if ! grep -qF -- "$want" <<<"$out"; then
    echo "ERROR: expected failure with '$want', got: $out"
    exit 1
  fi
}

# Fails unless the two addresses are equal, ignoring case.
assert_address() {
  local what="$1" got="$2" want="$3"
  if [[ "$(lower "$got")" != "$(lower "$want")" ]]; then
    echo "ERROR: $what is $got, expected $want"
    exit 1
  fi
}

# Fund an address and wait for the fee token balance to be non-zero
fund_and_wait() {
  local addr="$1"
  for i in {1..100}; do
    OUT=$(cast rpc tempo_fundAddress "$addr" --rpc-url "$ETH_RPC_URL" 2>&1 || true)
    if echo "$OUT" | jq -e 'arrays' >/dev/null 2>&1; then
      break
    fi
    echo "[$i] $OUT"
    sleep 0.2
  done
  for i in {1..30}; do
    BAL=$(cast call --rpc-url "$ETH_RPC_URL" "$FEE_TOKEN" 'balanceOf(address)(uint256)' "$addr" 2>/dev/null || echo "0")
    if [[ "$BAL" != "0" && -n "$BAL" ]]; then
      echo "Funded $addr with $BAL fee tokens"
      return 0
    fi
    sleep 1
  done
  echo "ERROR: Funding timed out for $addr"
  exit 1
}

new_eoa() {
  cast wallet new --eoa --json | jq -c '(.data // .)[0]'
}

counter_number() {
  cast call "$COUNTER" 'number()(uint256)' --rpc-url "$ETH_RPC_URL"
}

# Runs a sending cast command with --json, checks that its receipt succeeded and came from the
# expected sender, and keeps the receipt in LAST_RECEIPT.
send_from() {
  local from="$1"
  shift
  local receipt
  if ! receipt=$("$@" --json); then
    echo "ERROR: command failed: $*"
    echo "$receipt"
    exit 1
  fi
  [[ "$(jq -r '.status' <<<"$receipt")" == "0x1" ]] || { echo "ERROR: transaction failed: $receipt"; exit 1; }
  assert_address "sender" "$(jq -r '.from' <<<"$receipt")" "$from"
  echo "OK: $(jq -r '.transactionHash' <<<"$receipt") sent by $from"
  LAST_RECEIPT="$receipt"
}

tmp_dir=$(mktemp -d)
cd "$tmp_dir"
forge init -n tempo tempo-ca-check >/dev/null
cd tempo-ca-check
cp "$SCRIPT_DIR/contracts/BatchCounter.sol" src/BatchCounter.sol
cat > script/CaIncrement.s.sol <<'SOLEOF'
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

import {Script} from "forge-std/Script.sol";

interface ICounter {
    function increment() external;
}

contract CaIncrement is Script {
    function run() external {
        vm.startBroadcast();
        ICounter(vm.envAddress("COUNTER")).increment();
        vm.stopBroadcast();
    }
}
SOLEOF
forge build >/dev/null

echo -e "\n=== CA: CAST WALLET NEW DEFAULTS TO A CONFIGURABLE ACCOUNT ==="
CA_JSON="$(cast wallet new --json | jq -c '(.data // .)[0]')"
CA="$(jq -r '.address' <<<"$CA_JSON")"
CA_OWNER="$(jq -r '.owner // empty' <<<"$CA_JSON")"
CA_KEY="$(jq -r '.private_key' <<<"$CA_JSON")"
if [[ -z "$CA_OWNER" ]]; then
  echo "ERROR: cast wallet new created an EOA on a T14 chain: $CA_JSON"
  exit 1
fi
assert_address "owner of the owner key" "$(cast wallet address --private-key "$CA_KEY")" "$CA_OWNER"
printf "account: %s\nowner: %s\n" "$CA" "$CA_OWNER"

echo -e "\n=== CA: UNREGISTERED BEFORE ITS FIRST TRANSACTION ==="
expect_failure "is not a registered configurable account" cast wallet owners "$CA" --rpc-url "$ETH_RPC_URL"
echo "OK: account is not registered yet"

fund_and_wait "$CA"
CA_ARGS=(--tempo.configurable-account "$CA" --private-key "$CA_KEY" --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"})

echo -e "\n=== CA: FORGE CREATE (FIRST TRANSACTION REGISTERS THE ACCOUNT) ==="
CREATE_OUT=$(forge create src/BatchCounter.sol:BatchCounter --broadcast "${CA_ARGS[@]}" --constructor-args 0)
echo "$CREATE_OUT"
COUNTER=$(sed -n 's/.*Deployed to: \(0x[a-fA-F0-9]*\).*/\1/p' <<<"$CREATE_OUT")
DEPLOYER=$(sed -n 's/.*Deployer: \(0x[a-fA-F0-9]*\).*/\1/p' <<<"$CREATE_OUT")
[[ -n "$COUNTER" ]] || { echo "ERROR: forge create did not deploy"; exit 1; }
assert_address "deployer" "$DEPLOYER" "$CA"

echo -e "\n=== CA: OWNERS AFTER REGISTRATION ==="
CA_CONFIG=$(cast wallet owners "$CA" --rpc-url "$ETH_RPC_URL" --json | jq -c '.data // .')
echo "$CA_CONFIG" | jq
jq -e --arg owner "$(lower "$CA_OWNER")" \
  '.threshold == 1 and (.owners | length) == 1 and (.owners[0].owner | ascii_downcase) == $owner' \
  <<<"$CA_CONFIG" >/dev/null || { echo "ERROR: unexpected configuration"; exit 1; }

echo -e "\n=== CA: CAST SEND ==="
send_from "$CA" cast send "$COUNTER" 'increment()' "${CA_ARGS[@]}"

echo -e "\n=== CA: CAST MKTX + PUBLISH ==="
NUMBER_BEFORE=$(counter_number)
RAW=$(cast mktx "$COUNTER" 'increment()' "${CA_ARGS[@]}")
cast publish "$RAW" --rpc-url "$ETH_RPC_URL" >/dev/null
[[ "$(counter_number)" == "$((NUMBER_BEFORE + 1))" ]] || { echo "ERROR: published transaction did not increment"; exit 1; }
echo "OK: published a configurable account transaction built by cast mktx"

echo -e "\n=== CA: CAST ERC20 TRANSFER ==="
send_from "$CA" cast erc20 transfer "$FEE_TOKEN" "$RECIPIENT" 1234 "${CA_ARGS[@]}"

echo -e "\n=== CA: CAST BATCH-SEND ==="
NUMBER_BEFORE=$(counter_number)
send_from "$CA" cast batch-send --call "${COUNTER}::increment()" --call "${COUNTER}::increment()" "${CA_ARGS[@]}"
NUMBER_AFTER=$(counter_number)
[[ "$NUMBER_AFTER" == "$((NUMBER_BEFORE + 2))" ]] || { echo "ERROR: expected $((NUMBER_BEFORE + 2)), got $NUMBER_AFTER"; exit 1; }

echo -e "\n=== CA: FORGE SCRIPT --BROADCAST ==="
NUMBER_BEFORE=$(counter_number)
COUNTER="$COUNTER" forge script script/CaIncrement.s.sol --broadcast "${CA_ARGS[@]}"
[[ "$(counter_number)" == "$((NUMBER_BEFORE + 1))" ]] || { echo "ERROR: forge script did not increment"; exit 1; }
SCRIPT_SENDER=$(jq -r '.transactions[0].transaction.from' broadcast/CaIncrement.s.sol/*/run-latest.json)
assert_address "forge script sender" "$SCRIPT_SENDER" "$CA"

echo -e "\n=== CA: SPONSORED CAST SEND ==="
SPONSOR_JSON="$(new_eoa)"
SPONSOR_ADDR="$(jq -r '.address' <<<"$SPONSOR_JSON")"
SPONSOR_PK="$(jq -r '.private_key' <<<"$SPONSOR_JSON")"
fund_and_wait "$SPONSOR_ADDR"
send_from "$CA" cast send "$COUNTER" 'increment()' "${CA_ARGS[@]}" \
  --tempo.sponsor "$SPONSOR_ADDR" --tempo.sponsor-signer "private-key://$SPONSOR_PK"
assert_address "fee payer" "$(jq -r '.feePayer // .fee_payer' <<<"$LAST_RECEIPT")" "$SPONSOR_ADDR"
echo "OK: the sponsor paid the configurable account's fees"

echo -e "\n=== CA: WALLET SIGN + VERIFY ==="
CA_SIG=$(cast wallet sign "hello tempo" --tempo.configurable-account "$CA" --private-key "$CA_KEY" --rpc-url "$ETH_RPC_URL")
cast wallet verify --address "$CA" "hello tempo" "$CA_SIG" --rpc-url "$ETH_RPC_URL"

echo -e "\n=== CA: AUTHORIZE ACCESS KEY ==="
AK_JSON="$(new_eoa)"
AK_ADDR="$(jq -r '.address' <<<"$AK_JSON")"
AK_PK="$(jq -r '.private_key' <<<"$AK_JSON")"
cast keychain auth "$AK_ADDR" secp256k1 1893456000 "${CA_ARGS[@]}"
AK_INFO=$(cast keychain info "$CA" "$AK_ADDR" --rpc-url "$ETH_RPC_URL")
grep -q secp256k1 <<<"$AK_INFO" || { echo "ERROR: access key not authorized: $AK_INFO"; exit 1; }
echo "OK: the configurable account authorized an access key"

echo -e "\n=== CA: SEND WITH ACCESS KEY ==="
send_from "$CA" cast send "$COUNTER" 'increment()' --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"} \
  --tempo.access-key "$AK_PK" --tempo.root-account "$CA"

echo -e "\n=== CA: ADD OWNER WITH THRESHOLD 2 ==="
OWNER2_JSON="$(new_eoa)"
OWNER2="$(jq -r '.address' <<<"$OWNER2_JSON")"
OWNER2_PK="$(jq -r '.private_key' <<<"$OWNER2_JSON")"
cast wallet owners add "$CA" "$OWNER2" --threshold 2 --force --private-key "$CA_KEY" --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"}
cast wallet owners "$CA" --rpc-url "$ETH_RPC_URL" --json | jq -e '(.data // .) | .threshold == 2 and (.owners | length) == 2' >/dev/null \
  || { echo "ERROR: expected a 2-of-2 configuration"; exit 1; }

echo -e "\n=== CA: ONE OWNER IS BELOW THE THRESHOLD ==="
expect_failure "needs owner weight 2, but the local owner keys" cast send "$COUNTER" 'increment()' "${CA_ARGS[@]}"
echo "OK: a single owner was rejected"

echo -e "\n=== CA: TWO OWNERS SEND ==="
send_from "$CA" cast send "$COUNTER" 'increment()' "${CA_ARGS[@]}" --tempo.owner "private-key://$OWNER2_PK"

echo -e "\n=== CA: MULTI-PARTY SIGNING (MKTX DIGEST, WALLET SIGN, ASSEMBLE, PUBLISH) ==="
read -r UNSIGNED DIGEST < <(cast mktx "$COUNTER" 'increment()' --from "$CA" --raw-unsigned --tempo.digest \
  --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"})
SIG1=$(cast wallet sign --no-hash "$DIGEST" --private-key "$CA_KEY")
SIG2=$(cast wallet sign --no-hash "$DIGEST" --private-key "$OWNER2_PK")
SIGNED=$(cast wallet assemble "$UNSIGNED" "$SIG1" "$SIG2" --from "$CA" --rpc-url "$ETH_RPC_URL")
NUMBER_BEFORE=$(counter_number)
cast publish "$SIGNED" --rpc-url "$ETH_RPC_URL" >/dev/null
[[ "$(counter_number)" == "$((NUMBER_BEFORE + 1))" ]] || { echo "ERROR: assembled transaction did not increment"; exit 1; }
echo "OK: the owners signed separately and the assembled transaction landed"

echo -e "\n=== CA: REMOVE OWNER AND LOWER THRESHOLD ==="
cast wallet owners remove "$CA" "$OWNER2" --threshold 1 --private-key "$CA_KEY" \
  --tempo.owner "private-key://$OWNER2_PK" --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"}
cast wallet owners "$CA" --rpc-url "$ETH_RPC_URL" --json | jq -e '(.data // .) | .threshold == 1 and (.owners | length) == 1' >/dev/null \
  || { echo "ERROR: expected a 1-of-1 configuration"; exit 1; }
send_from "$CA" cast send "$COUNTER" 'increment()' "${CA_ARGS[@]}"

echo -e "\n=== CA: UPGRADE AN EOA ==="
EOA_JSON="$(new_eoa)"
EOA="$(jq -r '.address' <<<"$EOA_JSON")"
EOA_PK="$(jq -r '.private_key' <<<"$EOA_JSON")"
UP_OWNER_JSON="$(new_eoa)"
UP_OWNER="$(jq -r '.address' <<<"$UP_OWNER_JSON")"
UP_OWNER_PK="$(jq -r '.private_key' <<<"$UP_OWNER_JSON")"
fund_and_wait "$EOA"
cast wallet upgrade --owner "$UP_OWNER" --threshold 1 --force --private-key "$EOA_PK" \
  --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"}
cast wallet owners "$EOA" --rpc-url "$ETH_RPC_URL" --json | jq -e --arg owner "$(lower "$UP_OWNER")" \
  '(.data // .) | .threshold == 1 and ([.owners[].owner | ascii_downcase] == [$owner])' >/dev/null \
  || { echo "ERROR: the upgraded account has an unexpected configuration"; exit 1; }
send_from "$EOA" cast send "$COUNTER" 'increment()' --tempo.configurable-account "$EOA" --private-key "$UP_OWNER_PK" \
  --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"}
expect_failure "no local key is an owner" cast send "$COUNTER" 'increment()' --private-key "$EOA_PK" \
  --rpc-url "$ETH_RPC_URL" ${FEE_TOKEN_ARG[@]+"${FEE_TOKEN_ARG[@]}"}
echo "OK: the upgraded account's old key was rejected"

echo -e "\n=== CONFIGURABLE ACCOUNT TESTS COMPLETE ==="
