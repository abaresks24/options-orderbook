//! Black-Scholes pricing for European options: theoretical price, greeks and
//! implied volatility.
//!
//! This is the only module that works in floating point. It is pure CPU
//! work, which is why pricing a whole chain runs on OS threads rather than
//! on the async runtime.

use crate::types::{OptionKind, OptionSeries, Price, SeriesId, Timestamp};
use serde::{Deserialize, Serialize};
use std::f64::consts::{PI, SQRT_2};
use std::thread;
use thiserror::Error;

/// Failures of the Black-Scholes model.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PricingError {
    #[error("{name} must be positive and finite, got {value}")]
    InvalidInput { name: &'static str, value: f64 },
    #[error("the option has already expired")]
    Expired,
    #[error("no volatility in the search range reproduces a price of {0}")]
    NoImpliedVolatility(f64),
    #[error("a pricing worker thread panicked")]
    WorkerPanicked,
}

/// Inputs of the model, in dollars and years.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BsInputs {
    pub spot: f64,
    pub strike: f64,
    /// Time to expiry in years.
    pub time: f64,
    /// Annualised volatility, e.g. 0.6 for 60 %.
    pub volatility: f64,
    /// Continuously compounded risk-free rate.
    pub rate: f64,
}

/// Sensitivities of the option price.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Greeks {
    /// Price change per 1.00 move of the underlying.
    pub delta: f64,
    /// Delta change per 1.00 move of the underlying.
    pub gamma: f64,
    /// Price change per 1.00 (100 points) of volatility.
    pub vega: f64,
    /// Price change per year of time passing.
    pub theta: f64,
}

/// Market data shared by every series of a chain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarketParams {
    pub spot: Price,
    pub volatility: f64,
    pub rate: f64,
    pub now: Timestamp,
}

/// Model output for one series, in dollars.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SeriesQuote {
    pub series: SeriesId,
    pub theo: f64,
    pub greeks: Greeks,
}

/// Standard normal cumulative distribution function.
fn norm_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / SQRT_2))
}

/// Standard normal density.
fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2.0 * PI).sqrt()
}

/// Error function, Abramowitz & Stegun formula 7.1.26 (error below 1.5e-7).
fn erf(x: f64) -> f64 {
    const A: [f64; 5] = [
        0.254_829_592,
        -0.284_496_736,
        1.421_413_741,
        -1.453_152_027,
        1.061_405_429,
    ];
    const P: f64 = 0.327_591_1;
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + P * x);
    let poly = A.iter().rev().fold(0.0, |acc, a| (acc + a) * t);
    sign * (1.0 - poly * (-x * x).exp())
}

fn require_positive(name: &'static str, value: f64) -> Result<(), PricingError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(PricingError::InvalidInput { name, value })
    }
}

impl BsInputs {
    fn validate(&self) -> Result<(), PricingError> {
        require_positive("spot", self.spot)?;
        require_positive("strike", self.strike)?;
        require_positive("volatility", self.volatility)?;
        if !self.rate.is_finite() {
            return Err(PricingError::InvalidInput {
                name: "rate",
                value: self.rate,
            });
        }
        if self.time.is_finite() && self.time > 0.0 {
            Ok(())
        } else {
            Err(PricingError::Expired)
        }
    }

    /// The two standardised distances of the Black-Scholes formula.
    fn d1_d2(&self) -> (f64, f64) {
        let vol_sqrt_t = self.volatility * self.time.sqrt();
        let d1 = ((self.spot / self.strike).ln()
            + (self.rate + 0.5 * self.volatility * self.volatility) * self.time)
            / vol_sqrt_t;
        (d1, d1 - vol_sqrt_t)
    }

    fn discount(&self) -> f64 {
        (-self.rate * self.time).exp()
    }
}

/// Theoretical price of one option.
pub fn price(kind: OptionKind, inputs: &BsInputs) -> Result<f64, PricingError> {
    inputs.validate()?;
    let (d1, d2) = inputs.d1_d2();
    let discounted_strike = inputs.strike * inputs.discount();
    Ok(match kind {
        OptionKind::Call => inputs.spot * norm_cdf(d1) - discounted_strike * norm_cdf(d2),
        OptionKind::Put => discounted_strike * norm_cdf(-d2) - inputs.spot * norm_cdf(-d1),
    })
}

pub fn greeks(kind: OptionKind, inputs: &BsInputs) -> Result<Greeks, PricingError> {
    inputs.validate()?;
    let (d1, d2) = inputs.d1_d2();
    let sqrt_t = inputs.time.sqrt();
    let density = norm_pdf(d1);
    let discounted_strike = inputs.strike * inputs.discount();
    let decay = -inputs.spot * density * inputs.volatility / (2.0 * sqrt_t);
    let (delta, theta) = match kind {
        OptionKind::Call => (
            norm_cdf(d1),
            decay - inputs.rate * discounted_strike * norm_cdf(d2),
        ),
        OptionKind::Put => (
            norm_cdf(d1) - 1.0,
            decay + inputs.rate * discounted_strike * norm_cdf(-d2),
        ),
    };
    Ok(Greeks {
        delta,
        gamma: density / (inputs.spot * inputs.volatility * sqrt_t),
        vega: inputs.spot * density * sqrt_t,
        theta,
    })
}

const MIN_VOLATILITY: f64 = 1e-4;
const MAX_VOLATILITY: f64 = 10.0;
const BISECTION_STEPS: usize = 60;

/// The volatility at which the model reproduces `market_price`.
///
/// The price grows with volatility, so a bisection always converges when a
/// solution exists. `inputs.volatility` is ignored.
pub fn implied_volatility(
    kind: OptionKind,
    market_price: f64,
    inputs: &BsInputs,
) -> Result<f64, PricingError> {
    let price_at = |volatility: f64| {
        price(
            kind,
            &BsInputs {
                volatility,
                ..*inputs
            },
        )
    };
    let (mut low, mut high) = (MIN_VOLATILITY, MAX_VOLATILITY);
    if !(price_at(low)?..=price_at(high)?).contains(&market_price) {
        return Err(PricingError::NoImpliedVolatility(market_price));
    }
    for _ in 0..BISECTION_STEPS {
        let mid = 0.5 * (low + high);
        if price_at(mid)? < market_price {
            low = mid;
        } else {
            high = mid;
        }
    }
    Ok(0.5 * (low + high))
}

/// Model inputs for one series under the given market.
pub fn inputs_for(series: &OptionSeries, market: &MarketParams) -> BsInputs {
    BsInputs {
        spot: market.spot.to_dollars(),
        strike: series.strike.to_dollars(),
        time: market.now.years_until(series.expiry),
        volatility: market.volatility,
        rate: market.rate,
    }
}

/// Theoretical price and greeks of one series.
pub fn quote_series(
    series: &OptionSeries,
    market: &MarketParams,
) -> Result<SeriesQuote, PricingError> {
    let inputs = inputs_for(series, market);
    Ok(SeriesQuote {
        series: series.id,
        theo: price(series.kind, &inputs)?,
        greeks: greeks(series.kind, &inputs)?,
    })
}

/// Prices every series one after the other on the calling thread.
pub fn price_chain_sequential(
    chain: &[OptionSeries],
    market: &MarketParams,
) -> Result<Vec<SeriesQuote>, PricingError> {
    chain
        .iter()
        .map(|series| quote_series(series, market))
        .collect()
}

/// Below this many series, starting threads costs more than it saves.
/// A first guess, to be confirmed by a benchmark.
pub const PARALLEL_THRESHOLD: usize = 2_000;

/// Prices a chain, splitting it across `threads` OS threads when it is large
/// enough to be worth it. Results keep the order of `chain`.
pub fn price_chain(
    chain: &[OptionSeries],
    market: &MarketParams,
    threads: usize,
) -> Result<Vec<SeriesQuote>, PricingError> {
    if threads <= 1 || chain.len() < PARALLEL_THRESHOLD {
        return price_chain_sequential(chain, market);
    }
    price_chain_parallel(chain, market, threads)
}

/// Splits the chain into one contiguous chunk per thread. Scoped threads may
/// borrow `chain` and `market`, so nothing is cloned or reference-counted.
pub fn price_chain_parallel(
    chain: &[OptionSeries],
    market: &MarketParams,
    threads: usize,
) -> Result<Vec<SeriesQuote>, PricingError> {
    let chunk_size = chain.len().div_ceil(threads.max(1)).max(1);
    thread::scope(|scope| {
        let workers: Vec<_> = chain
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || price_chain_sequential(chunk, market)))
            .collect();

        let mut quotes = Vec::with_capacity(chain.len());
        for worker in workers {
            let chunk_quotes = worker.join().map_err(|_| PricingError::WorkerPanicked)??;
            quotes.extend(chunk_quotes);
        }
        Ok(quotes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Textbook case: S = K = 100, one year, 20 % volatility, 5 % rate.
    const TEXTBOOK: BsInputs = BsInputs {
        spot: 100.0,
        strike: 100.0,
        time: 1.0,
        volatility: 0.2,
        rate: 0.05,
    };

    fn close(actual: f64, expected: f64, tolerance: f64) -> bool {
        (actual - expected).abs() < tolerance
    }

    #[test]
    fn matches_textbook_prices() {
        let call = price(OptionKind::Call, &TEXTBOOK).unwrap();
        let put = price(OptionKind::Put, &TEXTBOOK).unwrap();
        assert!(close(call, 10.4506, 1e-3), "call = {call}");
        assert!(close(put, 5.5735, 1e-3), "put = {put}");
    }

    #[test]
    fn satisfies_put_call_parity() {
        for strike in [60.0, 100.0, 140.0] {
            let inputs = BsInputs { strike, ..TEXTBOOK };
            let call = price(OptionKind::Call, &inputs).unwrap();
            let put = price(OptionKind::Put, &inputs).unwrap();
            let forward = inputs.spot - strike * inputs.discount();
            assert!(close(call - put, forward, 1e-4), "strike {strike}");
        }
    }

    #[test]
    fn matches_textbook_greeks() {
        let call = greeks(OptionKind::Call, &TEXTBOOK).unwrap();
        let put = greeks(OptionKind::Put, &TEXTBOOK).unwrap();
        assert!(close(call.delta, 0.6368, 1e-3));
        assert!(close(put.delta, call.delta - 1.0, 1e-9));
        assert!(close(call.gamma, 0.018_76, 1e-4));
        assert!(close(call.vega, 37.524, 1e-2));
        assert!(close(call.theta, -6.414, 1e-2));
        assert!(close(put.theta, -1.658, 1e-2));
    }

    #[test]
    fn delta_matches_a_finite_difference() {
        let bump = 0.01;
        let up = BsInputs {
            spot: TEXTBOOK.spot + bump,
            ..TEXTBOOK
        };
        let down = BsInputs {
            spot: TEXTBOOK.spot - bump,
            ..TEXTBOOK
        };
        let slope = (price(OptionKind::Call, &up).unwrap()
            - price(OptionKind::Call, &down).unwrap())
            / (2.0 * bump);
        let delta = greeks(OptionKind::Call, &TEXTBOOK).unwrap().delta;
        assert!(close(slope, delta, 1e-4));
    }

    #[test]
    fn implied_volatility_recovers_the_input() {
        for volatility in [0.1, 0.35, 0.9, 2.0] {
            let inputs = BsInputs {
                volatility,
                ..TEXTBOOK
            };
            let premium = price(OptionKind::Put, &inputs).unwrap();
            let implied = implied_volatility(OptionKind::Put, premium, &TEXTBOOK).unwrap();
            assert!(close(implied, volatility, 1e-6), "vol {volatility}");
        }
    }

    #[test]
    fn implied_volatility_rejects_impossible_prices() {
        // A call can never be worth more than the underlying itself.
        assert_eq!(
            implied_volatility(OptionKind::Call, 150.0, &TEXTBOOK),
            Err(PricingError::NoImpliedVolatility(150.0))
        );
    }

    #[test]
    fn invalid_inputs_are_rejected() {
        let expired = BsInputs {
            time: 0.0,
            ..TEXTBOOK
        };
        assert_eq!(
            price(OptionKind::Call, &expired),
            Err(PricingError::Expired)
        );
        let no_vol = BsInputs {
            volatility: 0.0,
            ..TEXTBOOK
        };
        assert!(matches!(
            price(OptionKind::Call, &no_vol),
            Err(PricingError::InvalidInput {
                name: "volatility",
                ..
            })
        ));
        let bad_spot = BsInputs {
            spot: f64::NAN,
            ..TEXTBOOK
        };
        assert!(greeks(OptionKind::Call, &bad_spot).is_err());
    }

    fn chain(len: u64) -> Vec<OptionSeries> {
        (0..len)
            .map(|i| OptionSeries {
                id: SeriesId::new(i),
                kind: if i % 2 == 0 {
                    OptionKind::Call
                } else {
                    OptionKind::Put
                },
                strike: Price::from_cents(5_000 + i * 10),
                expiry: Timestamp::from_secs(86_400 * (1 + i % 90)),
            })
            .collect()
    }

    const MARKET: MarketParams = MarketParams {
        spot: Price::from_cents(10_000),
        volatility: 0.6,
        rate: 0.0,
        now: Timestamp::from_secs(0),
    };

    #[test]
    fn parallel_and_sequential_pricing_agree() {
        let chain = chain(1_001);
        let sequential = price_chain_sequential(&chain, &MARKET).unwrap();
        for threads in [1, 2, 3, 8, 5_000] {
            let parallel = price_chain_parallel(&chain, &MARKET, threads).unwrap();
            assert_eq!(parallel, sequential, "{threads} threads");
        }
    }

    #[test]
    fn empty_chain_prices_to_nothing() {
        assert_eq!(price_chain_parallel(&[], &MARKET, 4), Ok(Vec::new()));
        assert_eq!(price_chain(&[], &MARKET, 4), Ok(Vec::new()));
    }

    #[test]
    fn one_expired_series_fails_the_whole_chain() {
        let mut chain = chain(10);
        chain[4].expiry = MARKET.now;
        assert_eq!(
            price_chain_parallel(&chain, &MARKET, 4),
            Err(PricingError::Expired)
        );
    }
}
