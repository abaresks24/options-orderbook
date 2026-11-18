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

## How it is built

```
                 HTTP clients
                      |
              +-------v--------+     async tasks (tokio)
              |  axum handlers |
              +-------+--------+     price feed ----> Spot: Arc<RwLock<price>>
                      |              market maker         |
   Command enum over  |              settlement task <----+
   an mpsc channel    |              snapshot task
                      v
        +---------------------------+
        |  matching-engine thread   |   one OS thread, sole owner of the state
        |  Exchange                 |
        |   +- OrderBook per series |
        |   +- Ledger               |
        +---------------------------+

   GET /chain --> spawn_blocking --> scoped threads (Black-Scholes)
```

| Module          | Role                                                         |
| --------------- | ------------------------------------------------------------ |
| `types`         | Domain newtypes and enums                                    |
| `book`          | Order book and matching for one series                       |
| `ledger`        | Cash, underlying and positions                               |
| `exchange`      | All series + ledger: validation, collateral, trades, settlement |
| `pricing`       | Black-Scholes, greeks, implied volatility, chain pricing     |
| `engine`        | The thread that owns the `Exchange`, its commands and client |
| `feed`          | Shared spot price, `PriceSource` trait and its sources       |
| `market_maker`  | Quoting bot                                                  |
| `persist`       | JSON snapshots                                               |
| `api`, `server` | axum routes, and the wiring of threads and tasks             |
| `bin/optbook-cli` | The terminal client                                        |

`book`, `ledger`, `exchange` and `pricing` are plain synchronous code with no
I/O and no clock: the current time is always passed in as an argument. That
is what makes them easy to unit-test. Each module defines its own error enum
next to the code that returns it.

### Program flow, from `cargo run` to a trade

1. `main` reads the configuration from the environment and loads the JSON
   snapshot if there is one.
2. `server::start` moves the `Exchange` into the **matching-engine thread**
   and spawns the async tasks: price feed, market maker, settlement, snapshots.
3. axum starts serving. A `POST /orders` is decoded by serde into an
   `OrderDraft`.
4. The handler calls `EngineHandle::place_order`, which sends a
   `Command::PlaceOrder` to the engine thread over a channel and awaits the
   reply.
5. On the engine thread, `Exchange::place_order` validates the draft and
   checks that the account can back it. Then the `OrderBook` matches it
   against the opposite side, and each fill is booked in the `Ledger`
   (premium from buyer to seller, positions updated).
6. The `OrderReceipt` travels back over the command's own reply channel and
   is returned as JSON.
7. Once a series passes its expiry, the settlement task asks the engine to
   settle it: the current underlying price decides whether it is exercised.

### Domain types

Every concept has its own type, and the compiler refuses to mix them.

| Type                                           | Mistake it prevents                                                         |
| ---------------------------------------------- | --------------------------------------------------------------------------- |
| `Price`, `Quantity` (`u64`)                    | Passing a quantity where a price is expected; negative prices               |
| `Cash`, `Position` (`i64`)                     | Confusing an unsigned price with a signed balance or a long/short position  |
| `OrderId`, `AccountId`, `SeriesId`, `TradeId`  | Cancelling "order 3" with an account id                                     |
| `Timestamp`                                    | Mixing seconds with any other integer                                       |
| `OrderKind::{Limit { price }, Market}`         | A market order carrying a price, or a limit order without one               |
| `OrderDraft` / `SeriesDraft`                   | Using an order or a series before the exchange has given it an id           |
| `SeriesStatus::{Active, Settled { .. }}`       | Reading a settlement price on a series that has not settled                 |
| `Collateral { cash, underlying }`              | Comparing a cash requirement with an amount of underlying                   |
| `TwoSided { bid: Option<Price>, ask }`         | Bidding zero on a worthless option                                          |

Fields are private and values are built through constructors, so an invalid
value cannot be created from outside the module. Money is integer cents
everywhere. Floats appear only inside `pricing`, and are converted back with
`Price::from_dollars`, which rejects NaN, infinities and negative values.

### Collateral

An option is a swap agreed in advance: at expiry, if it is exercised, one unit
of the underlying changes hands against the strike. Both sides of that swap
are funded from the start.

|            | Buyer locks          | Writer locks         |
| ---------- | -------------------- | -------------------- |
| **Call**   | the strike, in cash  | 1 unit of underlying |
| **Put**    | 1 unit of underlying | the strike, in cash  |

Resting orders count as if they were already filled, and a bid also locks the
premium it would pay. Closing a position needs nothing new: selling a call
you hold is not writing one.

Nothing is "reserved" in a counter that could drift out of sync. Before an
order reaches the book, `Exchange::required_collateral` recomputes what the
account needs from its positions and its resting orders, as if the new order
were already there, and compares it with what the account holds. If it does
not fit, the order is refused with `InsufficientCollateral`.

Because both sides are fully funded, there is no margin call and no
liquidation, and the check never needs the price of the underlying.

### Error handling

Each layer has its own enum written with `thiserror`: `BookError`,
`LedgerError`, `PricingError`, `ExchangeError`, `EngineError`, `FeedError`,
`PersistError`, `ConfigError`, `ApiError`. Higher layers wrap lower ones with
`#[from]`, so `?` carries a `BookError::ZeroQuantity` all the way to a `422`
response whose body is the error's message. All arithmetic on money is
checked.

There is no `unwrap()` or `expect()` in library code, and the compiler
enforces it: `lib.rs` denies `clippy::unwrap_used` and `clippy::expect_used`
outside of tests.

### Async tasks or threads?

| Work                                   | Runs as                              | Why                                                                                              |
| -------------------------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------ |
| HTTP handlers                          | async tasks                          | They mostly wait: on the socket, then on the engine's reply                                      |
| Price feed (CoinGecko)                 | async task                           | Pure network I/O with a 20 s sleep in between                                                    |
| Market maker, settlement, snapshots    | async tasks                          | Timers that wake up, send one command, and sleep again                                           |
| Matching engine                        | one dedicated OS thread              | CPU-only, never waits on I/O, and must process orders one at a time in arrival order             |
| Chain pricing (`GET /chain`)           | `spawn_blocking` + scoped threads    | CPU-bound floating point; on the async runtime it would stall every other request while it runs  |

With the other choice: matching as an async task behind a lock would work, but
every handler would contend on that lock, and it is easy to hold a lock across
an `.await` by mistake. Pricing a large chain directly in a handler would
block a runtime thread for milliseconds, delaying unrelated requests.

### Who owns the state

Two pieces of state, two different tools.

**The `Exchange` is owned by exactly one thread.** Nothing else can touch it,
so there is no `Mutex` and no `Arc` around it. Tasks reach it through
`EngineHandle`, a small client whose methods each send one variant of the
`Command` enum over a bounded `mpsc` channel. Every command carries a
`oneshot` sender on which the engine returns the answer:

```rust
let receipt = state.engine.place_order(draft, Timestamp::now()).await?;
```

Commands are applied strictly one after the other, so each sees a consistent
state, and an operation that must be atomic is a single command (the market
maker withdraws its old quotes and posts the new ones with `ReplaceQuotes`).
The channel is bounded: if the engine falls behind, senders wait instead of
queueing without limit.

**The underlying price is shared with `Arc<RwLock<Option<Price>>>`**, wrapped
in the `Spot` type. It has one writer (the feed) and many readers that only
ever want the latest value, which is exactly what a read-write lock is for.
The lock is taken for the time of one copy and never held across an `.await`.

The pricing threads share the chain by plain borrowing, thanks to
`std::thread::scope`: no clone, no reference counting.

### Order book data structure

Each side is a `BTreeMap<Price, VecDeque<RestingOrder>>`. The map keeps price
levels sorted, so the best price is its first (asks) or last (bids) entry.
The queue keeps orders at the same price in arrival order. Together they give
price-time priority directly. A `HashMap<OrderId, (Side, Price)>` records
where each order rests, so a cancel goes straight to its price level.

## Tests

```sh
cargo test                       # 112 unit tests + 4 integration tests
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Unit tests sit next to the code they cover: priority rules and partial fills
in `book`, physical delivery in `ledger`, collateral and the series lifecycle
in `exchange`, textbook values and put-call parity in `pricing`, ordering and
concurrent callers in `engine`, argument parsing in the terminal client.

`tests/api.rs` starts a real server on a local port and drives it over HTTP:
a full trading scenario, the pricing endpoints, error responses, and a call
that expires in the money and is exercised on its own.

## Benchmarks

```sh
cargo bench                                         # criterion
cargo bench --bench matching -- --profile-time 5    # flamegraphs
```

Flamegraphs are written to `target/criterion/<bench>/profile/flamegraph.svg`.
Two are checked in: [matching](docs/flamegraph-matching.svg) and
[pricing](docs/flamegraph-pricing.svg).

Measured on an Apple M5 Pro (15 cores).

**Order book** (`benches/matching.rs`), the hot path: every order goes
through it.

| Benchmark                               | 100,000 orders | Per order |
| --------------------------------------- | -------------- | --------- |
| `rest_orders` (nothing crosses)         | 5.2 ms         | ~52 ns    |
| `match_orders` (orders cross and fill)  | 6.0 ms         | ~60 ns    |
| `cancel_orders` (10,000 orders)         | 0.31 ms        | ~31 ns    |

Time grows linearly from 1,000 to 100,000 orders, as expected with 100 price
levels: the tree stays shallow.

The matching flamegraph shows where `OrderBook::submit` spends its time:
about 40 % in the `HashMap` index (half of that is hashing `OrderId` with the
default SipHash), about a quarter in the `BTreeMap`, and most of the rest in
allocations as queues and the fill list grow.

**Chain pricing** (`benches/pricing.rs`), one thread against 15:

| Series  | Sequential | Parallel |
| ------- | ---------- | -------- |
| 100     | 3.3 µs     | 111 µs   |
| 1,000   | 32 µs      | 119 µs   |
| 10,000  | 310 µs     | 178 µs   |
| 100,000 | 3.43 ms    | 580 µs   |

Starting threads costs about 100 µs, whatever the chain size. Pricing one
series takes about 33 ns, so threads only pay off above a few thousand
series. That measurement is where `PARALLEL_THRESHOLD = 4_000` comes from:
below it `price_chain` stays on one thread. One implied volatility (60
bisection steps) takes 1.7 µs.

What we tried and what is left:

- The first threshold was a guess of 2,000 series. The benchmark showed that
  at that size one thread is still faster, so it was raised to 4,000.
- The pricing flamegraph attributed a quarter of the time to growing the
  result vector. We preallocated it; the benchmark got slightly *slower*
  (356 µs against 312 µs for 10,000 series), so the change was dropped. The
  profile was pointing at memory being returned to the OS, not at the loop.
- The order index hashes with SipHash, which is designed to resist malicious
  keys. Order ids are assigned by the exchange itself, so a faster hasher, or
  a plain `Vec` indexed by id, would remove most of that cost.
- A cancel scans its price level to find the order: fine at this depth,
  linear in the worst case.
- The collateral check sits outside the benchmarked path: it rescans the
  account's resting orders for every new order.
- A thread pool kept alive between requests would remove the 100 µs start-up
  cost of parallel pricing.

## Limits

- **Capital-hungry by design.** Full collateral removes margin calls and
  liquidations, but a call buyer must lock the whole strike, so buying an
  option gives no leverage.
- Checking collateral rescans the account's resting orders in every series
  on each new order: simple and always right, but linear. Keeping running
  totals would be faster and easier to get wrong.
- A single underlying (BTC/USD), traded in whole units, and a single flat
  volatility for all series.
- Whether an option is exercised depends on the underlying price at the
  moment the settlement task runs, up to a second after expiry.
- No authentication: anyone can trade on any account or cancel any order.
- The trade history is kept entirely in memory and in the snapshot.
