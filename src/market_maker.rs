//! A simple market maker: it quotes a bid and an ask around the
//! Black-Scholes price of every tradable series, and refreshes them as the
//! underlying moves.

use crate::types::Price;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
