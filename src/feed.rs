//! Where the underlying price comes from, and where the latest one is kept.
//!
//! Fetching a price is network I/O: the task spends its time waiting, which
//! is exactly what async is for.

use crate::types::Price;
use serde::Deserialize;
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use thiserror::Error;
use tokio::time::timeout;
use tracing::{debug, warn};

#[derive(Debug, Error)]
pub enum FeedError {
    #[error("price request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("price source returned an unusable price: {0}")]
    InvalidPrice(f64),
    #[error("price source did not answer in time")]
    Timeout,
}

/// The latest known underlying price, shared between tasks.
///
/// One task writes it and many read it, and readers only ever want the most
/// recent value: an `Arc<RwLock<_>>` fits. `Arc` lets every task hold the
/// same value, `RwLock` lets any number of them read at the same time.
/// Cloning a `Spot` clones the `Arc`, not the price: all clones see the same
/// value.
#[derive(Debug, Clone, Default)]
pub struct Spot {
    latest: Arc<RwLock<Option<Price>>>,
}

impl Spot {
    pub fn new() -> Self {
        Self::default()
    }

    /// The latest price, or `None` until the first fetch succeeds.
    pub fn get(&self) -> Option<Price> {
        // A lock is "poisoned" when a thread panicked while holding it. The
        // value is a plain `Copy` price, never half-written, so it is still
        // safe to read.
        match self.latest.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn set(&self, price: Price) {
        match self.latest.write() {
            Ok(mut guard) => *guard = Some(price),
            Err(poisoned) => *poisoned.into_inner() = Some(price),
        }
    }
}

/// Anything that can produce the current underlying price.
///
/// `fetch` is an async method written out in full: it returns a future, and
/// that future must be `Send` because the feed runs under `tokio::spawn`,
/// which may move a task from one thread to another.
pub trait PriceSource: Send {
    fn fetch(&mut self) -> impl Future<Output = Result<Price, FeedError>> + Send;
}

/// How long one fetch may take before it is abandoned.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Polls `source` forever and publishes each price. A failed fetch is logged
/// and the previous price stays in place.
pub async fn run<S: PriceSource>(mut source: S, spot: Spot, period: Duration) {
    let mut ticker = tokio::time::interval(period);
    loop {
        ticker.tick().await;
        match refresh(&mut source, &spot).await {
            Ok(price) => debug!(%price, "underlying price updated"),
            Err(error) => warn!(%error, "price fetch failed, keeping the last price"),
        }
    }
}

/// Fetches one price and publishes it. If the source takes too long, the
/// fetch is cancelled: `timeout` drops its future, which stops it.
pub async fn refresh<S: PriceSource>(source: &mut S, spot: &Spot) -> Result<Price, FeedError> {
    let Ok(fetched) = timeout(FETCH_TIMEOUT, source.fetch()).await else {
        return Err(FeedError::Timeout);
    };
    let price = fetched?;
    spot.set(price);
    Ok(price)
}

const COINGECKO_URL: &str =
    "https://api.coingecko.com/api/v3/simple/price?ids=bitcoin&vs_currencies=usd";

/// Body of CoinGecko's simple price endpoint: `{"bitcoin":{"usd":91234.5}}`.
#[derive(Debug, Deserialize)]
struct CoinGeckoResponse {
    bitcoin: UsdQuote,
}

#[derive(Debug, Deserialize)]
struct UsdQuote {
    usd: f64,
}

/// BTC/USD from CoinGecko's free public API (no key needed).
#[derive(Debug, Default)]
pub struct CoinGecko {
    client: reqwest::Client,
}

impl CoinGecko {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PriceSource for CoinGecko {
    async fn fetch(&mut self) -> Result<Price, FeedError> {
        let request = self
            .client
            .get(COINGECKO_URL)
            .header("user-agent", "optbook");
        let response = request.send().await?.error_for_status()?;
        let body: CoinGeckoResponse = response.json().await?;
        parse_price(body.bitcoin.usd)
    }
}

fn parse_price(dollars: f64) -> Result<Price, FeedError> {
    match Price::from_dollars(dollars) {
        Some(price) if !price.is_zero() => Ok(price),
        _ => Err(FeedError::InvalidPrice(dollars)),
    }
}

/// An offline price that moves by a small pseudo-random step on every fetch.
/// Deterministic for a given seed, which makes it usable in tests and demos.
#[derive(Debug)]
pub struct RandomWalk {
    price: Price,
    state: u64,
}

impl RandomWalk {
    pub fn new(start: Price, seed: u64) -> Self {
        Self {
            price: start,
            // Xorshift must never start from zero.
            state: seed.max(1),
        }
    }

    /// Xorshift64: a tiny pseudo-random generator, good enough for a demo.
    fn next_random(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }
}

impl PriceSource for RandomWalk {
    async fn fetch(&mut self) -> Result<Price, FeedError> {
        // A step between -0.10 % and +0.10 % of the current price.
        let step = self.price.cents() / 1_000;
        let offset = self.next_random() % (2 * step + 1);
        let cents = (self.price.cents() + offset).saturating_sub(step).max(1);
        self.price = Price::from_cents(cents);
        Ok(self.price)
    }
}

/// A price that never moves.
#[derive(Debug)]
pub struct Fixed(pub Price);

impl PriceSource for Fixed {
    async fn fetch(&mut self) -> Result<Price, FeedError> {
        Ok(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_starts_empty_and_is_shared_between_clones() {
        let spot = Spot::new();
        let reader = spot.clone();
        assert_eq!(reader.get(), None);
        spot.set(Price::from_cents(123));
        assert_eq!(reader.get(), Some(Price::from_cents(123)));
    }

    #[test]
    fn spot_can_be_written_from_another_thread() {
        let spot = Spot::new();
        let writer = spot.clone();
        std::thread::spawn(move || writer.set(Price::from_cents(7)))
            .join()
            .unwrap();
        assert_eq!(spot.get(), Some(Price::from_cents(7)));
    }

    #[test]
    fn coingecko_body_deserializes() {
        let body = r#"{"bitcoin":{"usd":91234.56}}"#;
        let parsed: CoinGeckoResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            parse_price(parsed.bitcoin.usd).unwrap(),
            Price::from_cents(9_123_456)
        );
    }

    #[test]
    fn unusable_prices_are_rejected() {
        for dollars in [0.0, -5.0, f64::NAN] {
            assert!(matches!(
                parse_price(dollars),
                Err(FeedError::InvalidPrice(_))
            ));
        }
    }

    #[tokio::test]
    async fn random_walk_is_deterministic_and_stays_close() {
        let start = Price::from_cents(9_000_000);
        let mut a = RandomWalk::new(start, 42);
        let mut b = RandomWalk::new(start, 42);
        let mut previous = start;
        for _ in 0..1_000 {
            let price = a.fetch().await.unwrap();
            assert_eq!(price, b.fetch().await.unwrap());
            let step = previous.cents() / 1_000;
            assert!(price.cents().abs_diff(previous.cents()) <= step);
            previous = price;
        }
    }

    #[tokio::test]
    async fn refresh_publishes_the_fetched_price() {
        let spot = Spot::new();
        let price = Price::from_cents(123);
        assert_eq!(refresh(&mut Fixed(price), &spot).await.unwrap(), price);
        assert_eq!(spot.get(), Some(price));
    }

    /// A source that never answers.
    struct Stalled;

    impl PriceSource for Stalled {
        async fn fetch(&mut self) -> Result<Price, FeedError> {
            std::future::pending().await
        }
    }

    // With the clock paused, tokio jumps straight to the timeout.
    #[tokio::test(start_paused = true)]
    async fn slow_source_times_out_and_keeps_the_last_price() {
        let spot = Spot::new();
        spot.set(Price::from_cents(500));
        let result = refresh(&mut Stalled, &spot).await;
        assert!(matches!(result, Err(FeedError::Timeout)));
        assert_eq!(spot.get(), Some(Price::from_cents(500)));
    }
}
