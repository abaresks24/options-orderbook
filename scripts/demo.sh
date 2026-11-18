#!/usr/bin/env bash
# Walks through the whole life of an option series against a running server.
#
#   cargo run --release          # terminal 1
#   ./scripts/demo.sh            # terminal 2
#
# Needs curl and jq. All amounts in the API are in cents. For a live view of
# the book while this runs, open a third terminal:
#
#   cargo run --release --bin optbook-cli -- watch 1
set -euo pipefail

API="${OPTBOOK_URL:-http://127.0.0.1:3000}"
EXPIRY_IN="${EXPIRY_IN:-15}" # seconds until the short-dated series expires

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
get() { curl -sS "$API$1"; }
post() { curl -sS -X POST "$API$1" -H 'content-type: application/json' -d "$2"; }
account() { get "/accounts/$1" | jq -c '{id, cash, underlying, locked_cash, locked_underlying, positions}'; }

step "Underlying price (BTC/USD, in cents)"
until spot=$(get /spot | jq -e '.spot' 2>/dev/null); do
  echo "waiting for the first price..."
  sleep 1
done
echo "spot = $spot"

step "Open two accounts: 1,000,000.00 in cash and 10 BTC each"
alice=$(post /accounts '{"initial_cash":100000000,"initial_underlying":10}' | jq '.id')
bob=$(post /accounts '{"initial_cash":100000000,"initial_underlying":10}' | jq '.id')
echo "alice = account $alice, bob = account $bob"

step "List a call and a put, struck near the money, expiring in 7 days"
strike=$(((spot + 50000) / 100000 * 100000)) # nearest 1,000.00
week=$(($(date +%s) + 7 * 86400))
call=$(post /series "{\"kind\":\"call\",\"strike\":$strike,\"expiry\":$week}" | jq '.id')
put=$(post /series "{\"kind\":\"put\",\"strike\":$strike,\"expiry\":$week}" | jq '.id')
get /series | jq -c '.[]'

step "The market maker quotes both series around the Black-Scholes price"
sleep 3
get "/series/$call/book" | jq -c '{bids, asks}'

step "Model view of the call: theoretical price, greeks, implied volatility"
get "/series/$call/quote" | jq .

step "Alice buys 3 calls at the market: she pays the premium and locks 3 strikes"
post /orders "{\"account\":$alice,\"series\":$call,\"side\":\"buy\",\"kind\":{\"type\":\"market\"},\"quantity\":3}" |
  jq -c '{order_id, filled, resting, unfilled, trades: [.trades[] | {price, quantity, buyer, seller}]}'
account "$alice"

step "Bob writes 2 puts at the market: he receives the premium and locks 2 strikes"
post /orders "{\"account\":$bob,\"series\":$put,\"side\":\"sell\",\"kind\":{\"type\":\"market\"},\"quantity\":2}" |
  jq -c '{filled, trades: [.trades[] | {price, quantity, buyer, seller}]}'
account "$bob"

step "Bob rests a limit order to sell 5 more puts far above the market, then cancels it"
order=$(post /orders "{\"account\":$bob,\"series\":$put,\"side\":\"sell\",\"kind\":{\"type\":\"limit\",\"price\":$((strike / 2))},\"quantity\":5}")
echo "$order" | jq -c '{order_id, filled, resting}'
get "/series/$put/book" | jq -c '.asks'
curl -sS -X DELETE "$API/orders/$(echo "$order" | jq '.order_id')" | jq -c .

step "Orders that cannot be backed are refused"
echo "a quantity of zero:"
post /orders "{\"account\":$alice,\"series\":$call,\"side\":\"buy\",\"kind\":{\"type\":\"limit\",\"price\":100},\"quantity\":0}" | jq -c .
echo "writing 50 calls with only 10 BTC:"
post /orders "{\"account\":$bob,\"series\":$call,\"side\":\"sell\",\"kind\":{\"type\":\"limit\",\"price\":$strike},\"quantity\":50}" | jq -c .

step "Whole chain priced on worker threads"
get /chain | jq -c '.[] | {series, theo, delta: .greeks.delta}'

step "A second call, 2,000.00 in the money, expiring in ${EXPIRY_IN}s"
low_strike=$((strike - 200000))
short=$(post /series "{\"kind\":\"call\",\"strike\":$low_strike,\"expiry\":$(($(date +%s) + EXPIRY_IN))}" | jq '.id')
echo "series $short, strike $low_strike"

step "Bob offers 4 of them 300.00 under their intrinsic value; Alice bids for 6 a little higher: 4 trade at Bob's price, 2 rest"
intrinsic=$((spot - low_strike))
post /orders "{\"account\":$bob,\"series\":$short,\"side\":\"sell\",\"kind\":{\"type\":\"limit\",\"price\":$((intrinsic - 30000))},\"quantity\":4}" |
  jq -c '{order_id, filled, resting}'
post /orders "{\"account\":$alice,\"series\":$short,\"side\":\"buy\",\"kind\":{\"type\":\"limit\",\"price\":$((intrinsic - 10000))},\"quantity\":6}" |
  jq -c '{order_id, filled, resting, trades: [.trades[] | {price, quantity, buyer, seller}]}'

step "Before expiry: Bob has 4 BTC locked, Alice has the strikes locked"
account "$alice"
account "$bob"

step "Waiting for expiry and automatic settlement"
until [ "$(get /series | jq -r ".[] | select(.id == $short) | .status.state")" = "settled" ]; do
  printf '.'
  sleep 1
done
echo
get /series | jq -c ".[] | select(.id == $short)"

step "After expiry: the call was exercised, Alice paid the strike for Bob's BTC"
account "$alice"
account "$bob"
