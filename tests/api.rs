//! End-to-end tests: a real server on a local port, driven over HTTP.

use optbook::api::{AccountResponse, ErrorBody, QuoteResponse, SpotResponse};
use optbook::book::BookDepth;
use optbook::config::Config;
use optbook::exchange::{CancelReceipt, OrderReceipt, SeriesInfo, SeriesStatus};
use optbook::feed::Fixed;
use optbook::persist::Snapshot;
use optbook::pricing::SeriesQuote;
use optbook::server;
use optbook::types::{Cash, OptionKind, OptionSeries, Position, Price, Quantity, Timestamp, Trade};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::time::Duration;

/// Underlying fixed at 130.00 for the whole test.
const SPOT: Price = Price::from_cents(13_000);

/// Every test account starts with 10,000.00 in cash.
const START_CASH: i64 = 1_000_000;

struct TestServer {
    base: String,
    client: Client,
}

impl TestServer {
    /// Starts an exchange with a fixed price, no market maker and no state
    /// file, on a port chosen by the OS.
    async fn start() -> Self {
        let mut config = Config::from_lookup(|key| match key {
            "OPTBOOK_STATE" => Some("none".into()),
            "OPTBOOK_MAKER" => Some("off".into()),
            "OPTBOOK_FEED" => Some("sim".into()),
            _ => None,
        })
        .unwrap();
        config.feed_period = Duration::from_millis(20);

        let running = server::start(Snapshot::default(), Fixed(SPOT), &config).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, running.router).await });

        let server = Self {
            base,
            client: Client::new(),
        };
        server.wait_for_spot().await;
        server
    }

    async fn wait_for_spot(&self) {
        for _ in 0..100 {
            let response = self.client.get(self.url("/spot")).send().await.unwrap();
            if response.status() == StatusCode::OK {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the price feed never published a price");
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let response = self.client.get(self.url(path)).send().await.unwrap();
        assert!(response.status().is_success(), "GET {path}");
        response.json().await.unwrap()
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> T {
        let response = self
            .client
            .post(self.url(path))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "POST {path}");
        response.json().await.unwrap()
    }

    /// Sends a request that must be refused, and returns status and message.
    async fn post_rejected(&self, path: &str, body: Value) -> (StatusCode, String) {
        let response = self
            .client
            .post(self.url(path))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: ErrorBody = response.json().await.unwrap();
        (status, body.error)
    }

    /// Opens an account with the standard cash and `underlying` units.
    async fn open_account(&self, underlying: u64) -> AccountResponse {
        let body = json!({ "initial_cash": START_CASH, "initial_underlying": underlying });
        self.post("/accounts", body).await
    }

    async fn account(&self, id: &AccountResponse) -> AccountResponse {
        self.get(&format!("/accounts/{}", id.id)).await
    }

    async fn create_call(&self, strike_cents: u64, expiry: Timestamp) -> OptionSeries {
        self.post(
            "/series",
            json!({ "kind": "call", "strike": strike_cents, "expiry": expiry.secs() }),
        )
        .await
    }

    async fn limit(
        &self,
        account: &AccountResponse,
        series: &OptionSeries,
        side: &str,
        cents: u64,
        quantity: u64,
    ) -> OrderReceipt {
        self.post(
            "/orders",
            json!({
                "account": account.id,
                "series": series.id,
                "side": side,
                "kind": { "type": "limit", "price": cents },
                "quantity": quantity,
            }),
        )
        .await
    }
}

#[tokio::test]
async fn orders_match_and_update_book_trades_and_accounts() {
    let server = TestServer::start().await;
    let spot: SpotResponse = server.get("/spot").await;
    assert_eq!(spot.spot, SPOT);

    // Alice will write calls, so she needs the underlying. Bob only buys.
    let alice = server.open_account(20).await;
    let bob = server.open_account(0).await;
    let call = server
        .create_call(10_000, Timestamp::now().plus_secs(3_600))
        .await;
    assert_eq!(call.kind, OptionKind::Call);

    // Alice offers 10 contracts at 32.00 and 5 more at 33.00.
    let offer = server.limit(&alice, &call, "sell", 3_200, 10).await;
    assert_eq!(offer.resting, Quantity::new(10));
    let second_offer = server.limit(&alice, &call, "sell", 3_300, 5).await;
    // Her 15 offered contracts lock 15 units of underlying.
    assert_eq!(
        server.account(&alice).await.locked_underlying,
        Quantity::new(15)
    );

    let depth: BookDepth = server.get(&format!("/series/{}/book", call.id)).await;
    assert!(depth.bids.is_empty());
    assert_eq!(depth.asks.len(), 2);
    assert_eq!(depth.asks[0].price, Price::from_cents(3_200));

    // Bob buys 12 at the market: 10 at 32.00, then 2 at 33.00.
    let fill: OrderReceipt = server
        .post(
            "/orders",
            json!({
                "account": bob.id,
                "series": call.id,
                "side": "buy",
                "kind": { "type": "market" },
                "quantity": 12,
            }),
        )
        .await;
    assert_eq!(fill.filled, Quantity::new(12));
    assert_eq!(fill.trades.len(), 2);
    assert_eq!(fill.trades[0].price, Price::from_cents(3_200));
    assert_eq!(fill.trades[1].price, Price::from_cents(3_300));

    let trades: Vec<Trade> = server.get("/trades").await;
    assert_eq!(trades, fill.trades);

    // Premium paid: 10 * 32.00 + 2 * 33.00 = 386.00.
    let bob = server.account(&bob).await;
    assert_eq!(bob.cash, Cash::from_cents(START_CASH - 38_600));
    assert_eq!(bob.positions.get(&call.id), Some(&Position::new(12)));
    // Holding 12 calls locks 12 strikes: 12 * 100.00.
    assert_eq!(bob.locked_cash, Cash::from_cents(120_000));
    let alice = server.account(&alice).await;
    assert_eq!(alice.cash, Cash::from_cents(START_CASH + 38_600));
    assert_eq!(alice.positions.get(&call.id), Some(&Position::new(-12)));

    // The 3 contracts left at 33.00 can be cancelled, but only once.
    let cancel_url = server.url(&format!("/orders/{}", second_offer.order_id));
    let cancelled: CancelReceipt = server
        .client
        .delete(&cancel_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled.cancelled, Quantity::new(3));
    let again = server.client.delete(&cancel_url).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn invalid_requests_get_clear_errors() {
    let server = TestServer::start().await;
    let alice = server.open_account(0).await;
    let call = server
        .create_call(10_000, Timestamp::now().plus_secs(3_600))
        .await;

    let order = |account: u64, series: u64, side: &str, quantity: u64| {
        json!({
            "account": account,
            "series": series,
            "side": side,
            "kind": { "type": "limit", "price": 100 },
            "quantity": quantity,
        })
    };
    let alice_id = alice.id.raw();
    let call_id = call.id.raw();

    let (status, message) = server
        .post_rejected("/orders", order(alice_id, call_id, "buy", 0))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(message.contains("quantity"), "{message}");

    let (status, _) = server
        .post_rejected("/orders", order(999, call_id, "buy", 1))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = server
        .post_rejected("/orders", order(alice_id, 999, "buy", 1))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Alice has no underlying: she cannot write a call.
    let (status, message) = server
        .post_rejected("/orders", order(alice_id, call_id, "sell", 1))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(message.contains("collateral"), "{message}");

    let (status, message) = server
        .post_rejected(
            "/series",
            json!({ "kind": "put", "strike": 10_000, "expiry": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(message.contains("expiry"), "{message}");
}

#[tokio::test]
async fn pricing_endpoints_agree_with_the_model() {
    let server = TestServer::start().await;
    let maker = server.open_account(5).await;
    let call = server
        .create_call(10_000, Timestamp::now().plus_secs(30 * 86_400))
        .await;

    let chain: Vec<SeriesQuote> = server.get("/chain").await;
    assert_eq!(chain.len(), 1);
    // Deep in the money: worth at least its intrinsic value of 30.00.
    assert!(chain[0].theo > 30.0);
    assert!(chain[0].greeks.delta > 0.5 && chain[0].greeks.delta <= 1.0);

    // Quote around the theoretical price, then read the implied volatility
    // back from the middle of the book.
    let theo_cents = (chain[0].theo * 100.0).round() as u64;
    server.limit(&maker, &call, "buy", theo_cents - 50, 1).await;
    server
        .limit(&maker, &call, "sell", theo_cents + 50, 1)
        .await;

    let quote: QuoteResponse = server.get(&format!("/series/{}/quote", call.id)).await;
    assert_eq!(quote.spot, SPOT);
    assert!((quote.theo - chain[0].theo).abs() < 0.01);
    assert_eq!(quote.best_bid, Some(Price::from_cents(theo_cents - 50)));
    let implied = quote.implied_volatility.unwrap();
    assert!((implied - 0.6).abs() < 0.01, "implied = {implied}");
}

#[tokio::test]
async fn expired_call_is_exercised_automatically() {
    let server = TestServer::start().await;
    let writer = server.open_account(10).await;
    let buyer = server.open_account(0).await;

    // A call struck at 100.00 that expires in two seconds.
    let call = server
        .create_call(10_000, Timestamp::now().plus_secs(2))
        .await;
    server.limit(&writer, &call, "sell", 2_500, 4).await;
    let fill = server.limit(&buyer, &call, "buy", 2_500, 4).await;
    assert_eq!(fill.filled, Quantity::new(4));
    // An order still resting at expiry must be cancelled by the settlement.
    server.limit(&writer, &call, "sell", 9_000, 1).await;

    // The settlement task polls once per second.
    let mut status = SeriesStatus::Active;
    for _ in 0..100 {
        let series: Vec<SeriesInfo> = server.get("/series").await;
        status = series[0].status;
        if status != SeriesStatus::Active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Underlying at 130.00 against a strike of 100.00: in the money.
    assert_eq!(
        status,
        SeriesStatus::Settled {
            settlement_price: SPOT,
            exercised: true,
        }
    );

    // Buyer: paid 4 * 25.00 of premium, then 4 * 100.00 for 4 units.
    let buyer = server.account(&buyer).await;
    assert_eq!(buyer.cash, Cash::from_cents(START_CASH - 10_000 - 40_000));
    assert_eq!(buyer.underlying, Quantity::new(4));
    assert!(buyer.positions.is_empty());
    assert_eq!(buyer.locked_cash, Cash::ZERO);
    // Writer: received the premium and the strikes, delivered 4 units.
    let writer = server.account(&writer).await;
    assert_eq!(writer.cash, Cash::from_cents(START_CASH + 10_000 + 40_000));
    assert_eq!(writer.underlying, Quantity::new(6));
    assert_eq!(writer.locked_underlying, Quantity::ZERO);

    let depth: BookDepth = server.get(&format!("/series/{}/book", call.id)).await;
    assert_eq!(depth, BookDepth::default());

    // A settled series refuses new orders.
    let (status, _) = server
        .post_rejected(
            "/orders",
            json!({
                "account": buyer.id,
                "series": call.id,
                "side": "buy",
                "kind": { "type": "limit", "price": 100 },
                "quantity": 1,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
