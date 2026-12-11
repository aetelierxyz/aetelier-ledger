#!/usr/bin/env bash
# Live x402 Solana top-up checks against staging on devnet.
# S2: happy path through the CLI. S3: refusals a client can trigger.
# Settle timeouts, expiry after signing and replayed signatures need a
# controllable chain and stay covered by the overledger contract tests.
set -euo pipefail

: "${CLI:?}" "${AETELIER_URL:?}" "${AETELIER_API_KEY:?}" "${SKU:?}"
[ -n "${AETELIER_RPC_URL:-}" ] || unset AETELIER_RPC_URL
BASE="${AETELIER_URL%/}"
OUT="$(mktemp -d)"
FAILED=0
SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/stdout}"
echo "## staging-e2e: $SKU on $BASE" >> "$SUMMARY"

pass() { echo "PASS $1"; echo "- :white_check_mark: $1" >> "$SUMMARY"; }
fail() { echo "::error::FAIL $1"; echo "- :x: $1" >> "$SUMMARY"; FAILED=1; }
check() { if [ "$2" = "$3" ]; then pass "$1 ($2)"; else fail "$1: expected '$3', got '$2'"; fi; }

# cli NAME ARGS...: run the CLI, keep stdout in $OUT/NAME.json, return its exit code.
cli() {
  local name=$1; shift
  set +e
  "$CLI" "$@" > "$OUT/$name.json" 2> "$OUT/$name.err"
  local rc=$?
  set -e
  echo "$rc" > "$OUT/$name.rc"
  return 0
}
rc() { cat "$OUT/$1.rc"; }
j() { jq -r "$2" "$OUT/$1.json"; }

# raw METHOD PATH [BODY] -> prints "<http status> <code>"
raw() {
  local method=$1 path=$2 body=${3:-}
  local args=(-sS -o "$OUT/raw.json" -w '%{http_code}' -X "$method"
    -H "Authorization: Bearer $AETELIER_API_KEY" -H 'Content-Type: application/json')
  [ -n "$body" ] && args+=(--data "$body")
  local status
  status="$(curl "${args[@]}" "$BASE$path")"
  echo "$status $(jq -r '.code // empty' "$OUT/raw.json" 2>/dev/null)"
}

### S2: happy path
cli status status
check "status exit" "$(rc status)" 0
check "top-up not disabled" "$(j status '.status != "disabled"')" true
echo "top-up status: $(j status .status)" >> "$SUMMARY"

cli whoami whoami
check "API key live" "$(rc whoami)" 0

cli address address
check "address exit" "$(rc address)" 0
PAYER="$(j address .address)"
echo "payer $PAYER, devnet USDC atomic $(j address .usdc_balance_atomic)" >> "$SUMMARY"

cli catalog catalog
KIND="$(jq -r --arg s "$SKU" '.bundles[] | select(.sku == $s) | .kind' "$OUT/catalog.json")"
UNITS="$(jq -r --arg s "$SKU" '.bundles[] | select(.sku == $s) | .units' "$OUT/catalog.json")"
PRICE="$(jq -r --arg s "$SKU" '.bundles[] | select(.sku == $s) | .price_atomic' "$OUT/catalog.json")"
[ -n "$KIND" ] || { fail "sku $SKU not in catalog"; exit 1; }
[ "$(j address '.usdc_balance_atomic // 0')" -ge "$PRICE" ] || { fail "payer holds less devnet USDC than $PRICE"; exit 1; }

cli before balance
BEFORE="$(j before ".tokens.$KIND")"

cli buy buy "$SKU" --yes --wait 180
check "buy exit" "$(rc buy)" 0
check "buy state" "$(j buy .state)" settled
MEMO="$(j buy .memo)"
SIG="$(j buy .signature)"
echo "memo $MEMO, signature [$SIG]($(j buy .explorer_url))" >> "$SUMMARY"

cli receipt receipt "$MEMO"
check "receipt state" "$(j receipt '.receipt.state // .state')" settled
check "receipt signature" "$(j receipt '.receipt.signature // .signature')" "$SIG"

cli after balance
check "balance +$UNITS $KIND" "$(j after ".tokens.$KIND")" "$((BEFORE + UNITS))"

cli history history --limit 50
check "history has memo + signature" \
  "$(jq -r --arg m "$MEMO" --arg s "$SIG" '[.entries[] | select(.memo == $m and .signature == $s)] | length' "$OUT/history.json")" 1

cli bysig topups --signature "$SIG"
check "one top-up for the signature" "$(j bysig '.topups | length')" 1
check "it is our memo" "$(j bysig '.topups[0].receipt.memo')" "$MEMO"

cli receipt2 receipt "$MEMO"
cli after2 balance
check "re-reading the receipt credits nothing" "$(j after2 ".tokens.$KIND")" "$((BEFORE + UNITS))"

### S3: refusals a client can trigger
if [ "${FAILURE_PATHS:-true}" = true ]; then
  check "unknown bundle" "$(raw POST /api/payments/topup/no_such_sku/prepare "{\"payer\":\"$PAYER\"}")" "404 unknown_bundle"
  check "invalid payer" "$(raw POST "/api/payments/topup/$SKU/prepare" '{"payer":"not-an-address"}')" "400 invalid_payer"
  check "unknown memo" "$(raw GET /api/payments/topups/00000000000000000000000000000000)" "404 memo_not_found"
  check "submit without payment" "$(raw POST "/api/payments/topup/$SKU")" "400 missing_payment_signature"

  cli limits limits
  OPEN_LIMIT="$(j limits .open_intents_limit)"
  WINDOW="$(j limits .prepare_window_secs)"
  echo "open-intent limit $OPEN_LIMIT, prepare window ${WINDOW}s" >> "$SUMMARY"
  sleep "$((WINDOW + 1))"  # let the happy-path prepare leave the window
  cli limits2 limits
  PREPARES_LEFT="$(j limits2 .prepares_left)"
  if [ "$PREPARES_LEFT" != "$OPEN_LIMIT" ] || [ "$(j limits2 .open_intents)" != 0 ]; then
    echo "- skipped limit checks: prepares_left $PREPARES_LEFT, open_intents $(j limits2 .open_intents), open limit $OPEN_LIMIT" >> "$SUMMARY"
  else
  ok=0
  for _ in $(seq 1 "$OPEN_LIMIT"); do
    [ "$(raw POST "/api/payments/topup/$SKU/prepare" "{\"payer\":\"$PAYER\"}" | cut -d' ' -f1)" = 402 ] && ok=$((ok + 1))
  done
  check "$OPEN_LIMIT prepares answer 402" "$ok" "$OPEN_LIMIT"
  check "one more open intent is refused" \
    "$(raw POST "/api/payments/topup/$SKU/prepare" "{\"payer\":\"$PAYER\"}")" "429 too_many_open_intents"
  sleep 30  # unsigned intents expire after 25 s; the prepare window still holds them
  check "prepare rate limit" \
    "$(raw POST "/api/payments/topup/$SKU/prepare" "{\"payer\":\"$PAYER\"}")" "429 topup_rate_limited"
  fi
fi

for f in "$OUT"/*.err; do
  [ -s "$f" ] && { echo "--- $(basename "$f")"; cat "$f"; }
done
exit "$FAILED"
