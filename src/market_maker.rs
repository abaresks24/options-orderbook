//! A simple market maker: it quotes a bid and an ask around the
//! Black-Scholes price of every tradable series, and refreshes them as the
//! underlying moves.

use crate::engine::{EngineError, EngineHandle};
use crate::exchange::QuoteUpdate;
use crate::feed::Spot;
use crate::pricing::{quote_series, MarketParams};
use crate::types::{AccountId, OptionSeries, OrderId, Price, Quantity, SeriesId, Timestamp};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{debug, info};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MakerConfig {
    /// Total bid-ask width as a fraction of the theoretical price.
    pub spread: f64,
    /// Contracts offered on each side.
    pub size: Quantity,
    pub refresh: Duration,
    pub volatility: f64,
    pub rate: f64,
}

/// A two-sided quote. The bid is absent when the option is worth too little
/// to bid a whole cent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoSided {
    pub bid: Option<Price>,
    pub ask: Price,
}

/// Bid below and ask above the theoretical value, always at least one cent
/// apart. `None` if the theoretical value is not a usable price.
pub fn two_sided(theo_dollars: f64, spread: f64) -> Option<TwoSided> {
    let half = spread / 2.0;
    let bid = Price::from_dollars(theo_dollars * (1.0 - half))?;
    let ask = Price::from_dollars(theo_dollars * (1.0 + half))?;
    let ask = ask.max(Price::from_cents(bid.cents() + 1));
    let bid = if bid.is_zero() { None } else { Some(bid) };
    Some(TwoSided { bid, ask })
}

/// The quotes currently resting in each series, so that the next refresh
/// can replace them.
type RestingQuotes = HashMap<SeriesId, Vec<OrderId>>;

/// Requotes every series at each tick, until the engine stops.
pub async fn run(engine: EngineHandle, spot: Spot, account: AccountId, config: MakerConfig) {
    info!(%account, "market maker started");
    let mut resting = RestingQuotes::new();
    let mut ticker = tokio::time::interval(config.refresh);
    loop {
        ticker.tick().await;
        let Some(price) = spot.get() else {
            continue;
        };
        let market = MarketParams {
            spot: price,
            volatility: config.volatility,
            rate: config.rate,
            now: Timestamp::now(),
        };
        let refreshed = refresh_quotes(&engine, account, &market, &config, &mut resting).await;
        if refreshed == Err(EngineError::Stopped) {
            info!("engine stopped, market maker stops too");
            return;
        }
    }
}

/// One pass over every tradable series: withdraw the previous quotes and
/// post fresh ones around the current theoretical price.
async fn refresh_quotes(
    engine: &EngineHandle,
    account: AccountId,
    market: &MarketParams,
    config: &MakerConfig,
    resting: &mut RestingQuotes,
) -> Result<(), EngineError> {
    let chain = engine.tradable_series(market.now).await?;
    // Forget series that expired or settled since the last refresh.
    resting.retain(|id, _| chain.iter().any(|series| series.id == *id));

    for series in chain {
        // Without a usable theoretical price, only withdraw the old quotes.
        let (bid, ask) = match fair_quote(&series, market, config.spread) {
            Some(quote) => (quote.bid, Some(quote.ask)),
            None => (None, None),
        };
        let update = QuoteUpdate {
            account,
            series: series.id,
            stale: resting.remove(&series.id).unwrap_or_default(),
            bid,
            ask,
            size: config.size,
        };
        match engine.replace_quotes(update, market.now).await {
            Ok(orders) => {
                resting.insert(series.id, orders);
            }
            Err(EngineError::Stopped) => return Err(EngineError::Stopped),
            Err(error) => debug!(%error, series = %series.id, "quotes rejected"),
        }
    }
    Ok(())
}

fn fair_quote(series: &OptionSeries, market: &MarketParams, spread: f64) -> Option<TwoSided> {
    let theo = quote_series(series, market).ok()?.theo;
    two_sided(theo, spread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine;
    use crate::exchange::Exchange;
    use crate::types::{Cash, OptionKind, SeriesDraft};

    #[test]
    fn quotes_straddle_the_theoretical_price() {
        let quote = two_sided(10.0, 0.10).unwrap();
        assert_eq!(quote.bid, Some(Price::from_cents(950)));
        assert_eq!(quote.ask, Price::from_cents(1_050));
    }

    #[test]
    fn nearly_worthless_option_is_only_offered() {
        let quote = two_sided(0.001, 0.10).unwrap();
        assert_eq!(quote.bid, None);
        assert_eq!(quote.ask, Price::from_cents(1));
    }

    #[test]
    fn bid_and_ask_never_cross() {
        // Both sides round to the same cent; the ask is pushed one tick up.
        let quote = two_sided(0.02, 0.01).unwrap();
        assert_eq!(quote.bid, Some(Price::from_cents(2)));
        assert_eq!(quote.ask, Price::from_cents(3));
    }

    #[test]
    fn unusable_theoretical_price_gives_no_quote() {
        assert_eq!(two_sided(f64::NAN, 0.1), None);
        assert_eq!(two_sided(-1.0, 0.1), None);
    }

    #[tokio::test]
    async fn refresh_replaces_the_quotes_of_every_series() {
        let now = Timestamp::from_secs(1_000);
        let mut exchange = Exchange::new();
        let maker = exchange
            .open_account(Cash::from_cents(1_000_000), Quantity::new(100))
            .unwrap();
        let draft = SeriesDraft {
            kind: OptionKind::Call,
            strike: Price::from_cents(10_000),
            expiry: now.plus_secs(30 * 86_400),
        };
        let call = exchange.create_series(draft, now).unwrap();
        let (engine, _thread) = engine::spawn(exchange);

        let config = MakerConfig {
            spread: 0.04,
            size: Quantity::new(10),
            refresh: Duration::from_secs(1),
            volatility: 0.6,
            rate: 0.0,
        };
        let market = MarketParams {
            spot: Price::from_cents(10_000),
            volatility: config.volatility,
            rate: config.rate,
            now,
        };
        let mut resting = RestingQuotes::new();

        // Two refreshes in a row: the second must replace the first, not
        // add to it.
        for _ in 0..2 {
            refresh_quotes(&engine, maker, &market, &config, &mut resting)
                .await
                .unwrap();
            assert_eq!(resting[&call.id].len(), 2);
            let (_, depth) = engine.series_book(call.id, 5).await.unwrap();
            assert_eq!((depth.bids.len(), depth.asks.len()), (1, 1));
            assert!(depth.bids[0].price < depth.asks[0].price);
        }
    }
}
