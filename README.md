# optbook

An off-chain order book and matching engine for European options on BTC/USD,
written in Rust. It is the kind of engine that sits behind an options DEX:
orders are matched off-chain with price-time priority, every option is fully
collateralized by both sides, and each series settles by itself at expiry.

What it does:

- **Order book** per option series: limit and market orders, partial fills,
  cancellation, strict price-time priority.
- **Ledger** with two assets per account, cash and the underlying, plus
  long/short positions, updated on every trade.
- **Full collateral**: a call buyer locks the strike in cash and the writer
  locks the underlying; a put is the reverse. An order that cannot be backed
  is refused, so nobody can ever owe more than they hold.
- **Physical settlement**: at expiry an option that is in the money is
  exercised, and the underlying changes hands against the strike. Otherwise
  everyone gets their collateral back.
- **Black-Scholes**: theoretical price, greeks and implied volatility.
- **Market maker**: a bot that quotes both sides of every series around the
  theoretical price and follows the underlying.
- **Live underlying price** from CoinGecko (free, no key), or an offline
  simulated price.
- **HTTP API** with axum, state saved to a JSON file, and a **terminal
  client** with a live view of the book.

## Run it

```sh
cargo run --release                     # live BTC/USD from CoinGecko
OPTBOOK_FEED=sim cargo run --release    # offline, simulated price

./scripts/demo.sh                       # in a second terminal (needs curl + jq)
```

The demo script walks through the whole life of a series: list it, let the
market maker quote it, trade it, cancel an order, then wait for expiry and
watch the option being exercised.

### From the terminal

`optbook-cli` is a second binary that talks to the running server. Amounts are
typed in dollars.

```sh
alias ob='cargo run --release --quiet --bin optbook-cli --'

ob open 1000000 10          # an account with 1,000,000.00 and 10 BTC
ob list call 64000 3600     # a call struck at 64,000.00, expiring in an hour
ob watch 1                  # the order book of series 1, live
ob order 2                  # place an order for account 2, guided by questions
ob buy 2 1 3                # account 2 buys 3 contracts of series 1 at the market
ob sell 2 1 3 2250.50       # ... and offers them back at 2,250.50
ob cancel 7
ob account 2                # balances, locked collateral, positions
```

Run `ob` alone for the full list of commands.

| Variable        | Default              | Meaning                                   |
| --------------- | -------------------- | ----------------------------------------- |
| `OPTBOOK_ADDR`  | `127.0.0.1:3000`     | Address the API listens on                |
| `OPTBOOK_FEED`  | `coingecko`          | `coingecko` or `sim`                      |
| `OPTBOOK_STATE` | `optbook-state.json` | Snapshot file, or `none` to disable       |
| `OPTBOOK_VOL`   | `0.6`                | Volatility used for theoretical prices    |
| `OPTBOOK_MAKER` | `on`                 | `on` or `off`                             |

## API

All amounts are integers in **cents**. Expiries are Unix timestamps in seconds.

| Method   | Path                     | What it does                                    |
| -------- | ------------------------ | ----------------------------------------------- |
| `GET`    | `/spot`                  | Latest underlying price                         |
| `POST`   | `/accounts`              | `{"initial_cash": 100000, "initial_underlying": 2}` |
| `GET`    | `/accounts/{id}`         | Cash, underlying, locked collateral, positions  |
| `POST`   | `/accounts/{id}/deposit` | `{"cash": 5000, "underlying": 1}`               |
| `POST`   | `/series`                | `{"kind":"call","strike":6400000,"expiry":...}` |
| `GET`    | `/series`                | Every series and its status                     |
| `GET`    | `/series/{id}/book`      | Top 10 price levels per side                    |
| `GET`    | `/series/{id}/quote`     | Theoretical price, greeks, implied volatility   |
| `GET`    | `/chain`                 | Theoretical price and greeks of every series    |
| `POST`   | `/orders`                | Place an order (below)                          |
| `DELETE` | `/orders/{id}`           | Cancel a resting order                          |
| `GET`    | `/trades`                | Every trade so far                              |

```json
{ "account": 2, "series": 1, "side": "buy",
  "kind": { "type": "limit", "price": 215000 }, "quantity": 3 }
```

`"kind": { "type": "market" }` sends a market order. Errors come back as
`{"error": "..."}` with 404 (unknown id), 409 (series expired or settled),
422 (invalid order, or not enough collateral) or 503 (no price yet).
