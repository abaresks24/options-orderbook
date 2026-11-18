//! Domain vocabulary: every concept of the exchange has its own type.
//!
//! All money is stored as an integer number of cents. Floats only appear at
//! the pricing boundary (Black-Scholes), never in matching or accounting.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Add, Sub};
use thiserror::Error;

/// Largest price the exchange accepts (10 billion dollars, in cents).
pub const MAX_PRICE_CENTS: u64 = 1_000_000_000_000;

/// Largest quantity a single order may carry.
pub const MAX_ORDER_QUANTITY: u64 = 1_000_000;

/// A non-negative price in cents: an option premium, a strike or a spot.
///
/// The field is private: the only way to get a `Price` is through a
/// constructor, and the only way to read it is through `cents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Price(u64);

impl Price {
    pub const fn from_cents(cents: u64) -> Self {
        Self(cents)
    }

    pub fn cents(self) -> u64 {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Converts to dollars for the pricing model.
    pub fn to_dollars(self) -> f64 {
        self.0 as f64 / 100.0
    }

    /// Rounds a dollar amount to the nearest cent. `None` if the amount is
    /// negative, not finite or too large.
    pub fn from_dollars(dollars: f64) -> Option<Self> {
        let cents = (dollars * 100.0).round();
        if (0.0..=MAX_PRICE_CENTS as f64).contains(&cents) {
            // The range check above makes this cast lossless.
            Some(Self(cents as u64))
        } else {
            None
        }
    }

    /// `self - other`, floored at zero. This is exactly an option payoff.
    pub fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.0 / 100, self.0 % 100)
    }
}

/// A number of option contracts. One contract pays off on one unit of the
/// underlying.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Quantity(u64);

impl Quantity {
    pub const ZERO: Self = Self(0);

    pub const fn new(contracts: u64) -> Self {
        Self(contracts)
    }

    pub fn contracts(self) -> u64 {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }
}

/// Adding quantities saturates at the maximum instead of overflowing.
impl Add for Quantity {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

/// Subtracting quantities stops at zero: there is no negative quantity.
impl Sub for Quantity {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

/// A signed amount of cash in cents. Unlike [`Price`] it can be negative: an
/// option writer's balance goes down when a position settles against them.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Cash(i64);

impl Cash {
    pub const ZERO: Self = Self(0);

    pub const fn from_cents(cents: i64) -> Self {
        Self(cents)
    }

    pub fn cents(self) -> i64 {
        self.0
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    pub fn checked_neg(self) -> Option<Self> {
        self.0.checked_neg().map(Self)
    }

    /// Cash value of `quantity` contracts at `price` each.
    pub fn notional(price: Price, quantity: Quantity) -> Option<Self> {
        let cents = price.cents().checked_mul(quantity.contracts())?;
        i64::try_from(cents).ok().map(Self)
    }
}

/// A quantity too large to be held as a signed position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("{} contracts do not fit in a position", .0.contracts())]
pub struct QuantityTooLarge(pub Quantity);

/// A signed number of contracts held by an account: positive is long,
/// negative is short (the account wrote the option).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Position(i64);

impl Position {
    pub const FLAT: Self = Self(0);

    pub const fn new(contracts: i64) -> Self {
        Self(contracts)
    }

    pub fn contracts(self) -> i64 {
        self.0
    }

    pub fn is_flat(self) -> bool {
        self.0 == 0
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    /// The same number of contracts on the other side: long becomes short.
    pub fn checked_neg(self) -> Option<Self> {
        self.0.checked_neg().map(Self)
    }

    /// Cash received (or owed, if short) when each contract pays `payoff`.
    pub fn settlement_value(self, payoff: Price) -> Option<Cash> {
        let payoff = i64::try_from(payoff.cents()).ok()?;
        self.0.checked_mul(payoff).map(Cash::from_cents)
    }
}

/// Buying `quantity` contracts gives a long position of that size. The
/// conversion can fail: a `u64` quantity may not fit in an `i64` position.
impl TryFrom<Quantity> for Position {
    type Error = QuantityTooLarge;

    fn try_from(quantity: Quantity) -> Result<Self, Self::Error> {
        match i64::try_from(quantity.contracts()) {
            Ok(contracts) => Ok(Self(contracts)),
            Err(_) => Err(QuantityTooLarge(quantity)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_round_trips_through_dollars() {
        let price = Price::from_dollars(12.345).unwrap();
        assert_eq!(price, Price::from_cents(1235));
        assert_eq!(price.to_string(), "12.35");
        assert!((price.to_dollars() - 12.35).abs() < 1e-9);
    }

    #[test]
    fn price_rejects_invalid_dollars() {
        assert_eq!(Price::from_dollars(-1.0), None);
        assert_eq!(Price::from_dollars(f64::NAN), None);
        assert_eq!(Price::from_dollars(f64::INFINITY), None);
    }

    #[test]
    fn quantity_arithmetic_never_wraps() {
        let three = Quantity::new(3);
        let five = Quantity::new(5);
        assert_eq!(three + five, Quantity::new(8));
        assert_eq!(five - three, Quantity::new(2));
        assert_eq!(three - five, Quantity::ZERO);
        assert_eq!(Quantity::new(u64::MAX) + three, Quantity::new(u64::MAX));
    }

    #[test]
    fn notional_detects_overflow() {
        let huge = Price::from_cents(u64::MAX);
        assert_eq!(Cash::notional(huge, Quantity::new(2)), None);
        assert_eq!(
            Cash::notional(Price::from_cents(250), Quantity::new(4)),
            Some(Cash::from_cents(1_000))
        );
    }

    #[test]
    fn position_from_quantity_can_fail() {
        assert_eq!(Position::try_from(Quantity::new(3)), Ok(Position::new(3)));
        let too_many = Quantity::new(u64::MAX);
        assert_eq!(
            Position::try_from(too_many),
            Err(QuantityTooLarge(too_many))
        );
    }

    #[test]
    fn short_position_settles_negative() {
        let short = Position::new(3).checked_neg().unwrap();
        assert_eq!(
            short.settlement_value(Price::from_cents(500)),
            Some(Cash::from_cents(-1_500))
        );
    }
}
