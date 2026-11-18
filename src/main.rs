use optbook::config::{Config, ConfigError, FeedKind, SIMULATED_START};
use optbook::exchange::ExchangeError;
use optbook::feed::{CoinGecko, RandomWalk};
use optbook::persist::{self, PersistError, Snapshot};
use optbook::server;
use thiserror::Error;
use tracing::{info, warn};

/// Everything that can stop the program. `main` returns it, so a failure is
/// printed and the process exits with a non-zero status.
#[derive(Debug, Error)]
enum AppError {
    #[error("invalid configuration: {0}")]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Persist(#[from] PersistError),
    #[error("cannot start the exchange: {0}")]
    Exchange(#[from] ExchangeError),
    #[error("network error: {0}")]
    Io(#[from] std::io::Error),
}

#[tokio::main]
async fn main() -> Result<(), AppError> {
    tracing_subscriber::fmt::init();
    let config = Config::from_env()?;

    let snapshot = match &config.state_path {
        Some(path) => persist::load(path)?,
        None => Snapshot::default(),
    };
    let running = match config.feed {
        FeedKind::CoinGecko => server::start(snapshot, CoinGecko::new(), &config)?,
        FeedKind::Simulated => {
            server::start(snapshot, RandomWalk::new(SIMULATED_START, 42), &config)?
        }
    };

    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    info!(addr = %config.addr, feed = ?config.feed, "optbook is listening");
    axum::serve(listener, running.router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // One last save so nothing since the previous periodic snapshot is lost.
    if let Some(path) = &config.state_path {
        persist::save(&running.engine, running.market_maker, path).await?;
        info!(path = %path.display(), "state saved");
    }
    Ok(())
}

/// Resolves when the user presses Ctrl-C.
async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        warn!(%error, "cannot listen for ctrl-c");
    }
    info!("shutting down");
}
