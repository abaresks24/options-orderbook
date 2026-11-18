//! Runtime settings, read from `OPTBOOK_*` environment variables.

use crate::market_maker::MakerConfig;
use crate::types::{Cash, Price, Quantity};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{key} has an invalid value: `{value}`")]
pub struct ConfigError {
    pub key: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKind {
    /// Live BTC/USD from CoinGecko.
    CoinGecko,
    /// Offline random walk.
    Simulated,
}

/// The text of `OPTBOOK_FEED` is either a known feed or an error.
impl TryFrom<&str> for FeedKind {
    type Error = ConfigError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "coingecko" => Ok(Self::CoinGecko),
            "sim" => Ok(Self::Simulated),
            other => Err(ConfigError {
                key: "OPTBOOK_FEED",
                value: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub addr: SocketAddr,
    pub feed: FeedKind,
    pub feed_period: Duration,
    /// Where the exchange state is saved; `None` keeps it in memory only.
    pub state_path: Option<PathBuf>,
    pub snapshot_period: Duration,
    /// Volatility used for theoretical prices.
    pub volatility: f64,
    pub rate: f64,
    /// `None` disables the market maker.
    pub maker: Option<MakerConfig>,
}

const DEFAULT_ADDR: ([u8; 4], u16) = ([127, 0, 0, 1], 3000);
const DEFAULT_STATE_PATH: &str = "optbook-state.json";
const DEFAULT_VOLATILITY: f64 = 0.6;
/// CoinGecko's free tier allows only a few requests per minute.
const COINGECKO_PERIOD: Duration = Duration::from_secs(20);
const SIMULATED_PERIOD: Duration = Duration::from_secs(1);

/// Where the simulated price starts: 90,000.00.
pub const SIMULATED_START: Price = Price::from_cents(9_000_000);

/// What the market maker's account holds when it is first created: one
/// billion in cash and 10,000 units of the underlying. Quoting both sides of
/// a series locks collateral on both, so it needs plenty of each.
pub const MAKER_CASH: Cash = Cash::from_cents(100_000_000_000);
pub const MAKER_UNDERLYING: Quantity = Quantity::new(10_000);

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Builds the configuration from any key-value source. Taking the lookup
    /// as a parameter lets tests run without touching the real environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let feed = match lookup("OPTBOOK_FEED") {
            Some(value) => FeedKind::try_from(value.as_str())?,
            None => FeedKind::CoinGecko,
        };
        let feed_period = match feed {
            FeedKind::CoinGecko => COINGECKO_PERIOD,
            FeedKind::Simulated => SIMULATED_PERIOD,
        };

        let state_path = match lookup("OPTBOOK_STATE").as_deref() {
            None => Some(PathBuf::from(DEFAULT_STATE_PATH)),
            Some("none") => None,
            Some(path) => Some(PathBuf::from(path)),
        };

        let volatility = parse(&lookup, "OPTBOOK_VOL", DEFAULT_VOLATILITY)?;
        if !volatility.is_finite() || volatility <= 0.0 {
            return Err(ConfigError {
                key: "OPTBOOK_VOL",
                value: volatility.to_string(),
            });
        }
        let rate = 0.0;

        let maker = match lookup("OPTBOOK_MAKER").as_deref() {
            None | Some("on") => Some(MakerConfig {
                spread: 0.04,
                size: Quantity::new(10),
                refresh: Duration::from_secs(2),
                volatility,
                rate,
            }),
            Some("off") => None,
            Some(other) => {
                return Err(ConfigError {
                    key: "OPTBOOK_MAKER",
                    value: other.to_owned(),
                })
            }
        };

        Ok(Self {
            addr: parse(&lookup, "OPTBOOK_ADDR", SocketAddr::from(DEFAULT_ADDR))?,
            feed,
            feed_period,
            state_path,
            snapshot_period: Duration::from_secs(5),
            volatility,
            rate,
            maker,
        })
    }
}

/// Parses an optional variable into any type that can be read from text,
/// falling back to `default` when the variable is unset.
fn parse<T: FromStr>(
    lookup: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    let Some(value) = lookup(key) else {
        return Ok(default);
    };
    match value.parse() {
        Ok(parsed) => Ok(parsed),
        Err(_) => Err(ConfigError { key, value }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_lookup(|key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn defaults_apply_when_nothing_is_set() {
        let config = config(&[]).unwrap();
        assert_eq!(config.addr.to_string(), "127.0.0.1:3000");
        assert_eq!(config.feed, FeedKind::CoinGecko);
        assert_eq!(config.state_path, Some(PathBuf::from(DEFAULT_STATE_PATH)));
        assert!(config.maker.is_some());
    }

    #[test]
    fn variables_override_defaults() {
        let config = config(&[
            ("OPTBOOK_FEED", "sim"),
            ("OPTBOOK_ADDR", "0.0.0.0:8080"),
            ("OPTBOOK_STATE", "none"),
            ("OPTBOOK_VOL", "0.8"),
            ("OPTBOOK_MAKER", "off"),
        ])
        .unwrap();
        assert_eq!(config.feed, FeedKind::Simulated);
        assert_eq!(config.addr.port(), 8080);
        assert_eq!(config.state_path, None);
        assert_eq!(config.volatility, 0.8);
        assert_eq!(config.maker, None);
    }

    #[test]
    fn feed_kind_is_parsed_from_text() {
        assert_eq!(FeedKind::try_from("coingecko"), Ok(FeedKind::CoinGecko));
        assert_eq!(FeedKind::try_from("sim"), Ok(FeedKind::Simulated));
        assert!(FeedKind::try_from("binance").is_err());
    }

    #[test]
    fn invalid_values_name_the_variable() {
        for (key, value) in [
            ("OPTBOOK_FEED", "binance"),
            ("OPTBOOK_ADDR", "not-an-address"),
            ("OPTBOOK_VOL", "-1"),
            ("OPTBOOK_VOL", "abc"),
            ("OPTBOOK_MAKER", "maybe"),
        ] {
            let error = config(&[(key, value)]).unwrap_err();
            assert_eq!(error.key, key);
        }
    }
}
