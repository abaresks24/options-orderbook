//! Black-Scholes pricing for European options: theoretical price, greeks and
//! implied volatility.
//!
//! This is the only module that works in floating point. It is pure CPU
//! work, which is why pricing a whole chain runs on OS threads rather than
//! on the async runtime.

use crate::types::OptionKind;
use serde::{Deserialize, Serialize};
use std::f64::consts::{PI, SQRT_2};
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
}
