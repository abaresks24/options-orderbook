//! Wires everything together: one engine thread plus a handful of async
//! background tasks, and the HTTP router that talks to them.

use crate::api::{self, AppState};
use crate::config::{Config, MAKER_CASH, MAKER_UNDERLYING};
use crate::engine::{self, EngineHandle};
use crate::exchange::ExchangeError;
use crate::feed::{self, PriceSource, Spot};
use crate::market_maker;
use crate::persist::{self, PersistError, Snapshot};
use crate::types::{AccountId, Timestamp};
use axum::Router;
use std::path::PathBuf;
use std::time::Duration;
use tracing::{info, warn};

/// A started exchange.
pub struct Running {
    pub router: Router,
    pub engine: EngineHandle,
    pub market_maker: Option<AccountId>,
}

/// Starts the engine thread and the background tasks. Must be called from
/// inside a tokio runtime.
pub fn start<S>(snapshot: Snapshot, source: S, config: &Config) -> Result<Running, ExchangeError>
where
    S: PriceSource + 'static,
{
    let mut exchange = snapshot.exchange;

    // Prepare the market maker's account while the exchange is still a plain
    // local value: reuse the saved account, and drop the quotes it left in
    // the book before the restart, which are stale by now.
    let market_maker = match (config.maker, snapshot.market_maker) {
        (None, _) => None,
        (Some(_), Some(account)) => {
            let stale = exchange.cancel_orders_of(account);
            info!(%account, stale, "market maker account restored");
            Some(account)
        }
        (Some(_), None) => Some(exchange.open_account(MAKER_CASH, MAKER_UNDERLYING)?),
    };

    // From here on the engine thread owns the exchange: `exchange` is moved
    // into it and cannot be used here any more.
    let (engine, _thread) = engine::spawn(exchange);
    let spot = Spot::new();

    tokio::spawn(feed::run(source, spot.clone(), config.feed_period));
    tokio::spawn(settle_expired(engine.clone(), spot.clone()));
    if let (Some(maker), Some(account)) = (config.maker, market_maker) {
        tokio::spawn(market_maker::run(
            engine.clone(),
            spot.clone(),
            account,
            maker,
        ));
    }
    if let Some(path) = config.state_path.clone() {
        tokio::spawn(save_periodically(
            engine.clone(),
            market_maker,
            path,
            config.snapshot_period,
        ));
    }

    let router = api::router(AppState {
        engine: engine.clone(),
        spot,
        volatility: config.volatility,
        rate: config.rate,
    });
    Ok(Running {
        router,
        engine,
        market_maker,
    })
}

/// Settles every series as soon as its expiry has passed. The underlying
/// price at that moment decides whether the options are exercised.
async fn settle_expired(engine: EngineHandle, spot: Spot) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        ticker.tick().await;
        let Some(price) = spot.get() else {
            continue;
        };
        let Ok(reports) = engine.settle_expired(price, Timestamp::now()).await else {
            // The engine has stopped: nothing left to settle.
            return;
        };
        for report in reports {
            match report {
                Ok(report) => info!(
                    series = %report.series,
                    settlement_price = %report.settlement_price,
                    exercised = report.exercised,
                    accounts = report.settlements.len(),
                    "series settled"
                ),
                Err(error) => warn!(%error, "settlement failed"),
            }
        }
    }
}

async fn save_periodically(
    engine: EngineHandle,
    market_maker: Option<AccountId>,
    path: PathBuf,
    period: Duration,
) {
    let mut ticker = tokio::time::interval(period);
    loop {
        ticker.tick().await;
        match persist::save(&engine, market_maker, &path).await {
            Ok(()) => {}
            Err(PersistError::Engine(_)) => return,
            Err(error) => warn!(%error, "could not save the exchange state"),
        }
    }
}
