//! Domain vocabulary: every concept of the exchange has its own type.
//!
//! All money is stored as an integer number of cents. Floats only appear at
//! the pricing boundary (Black-Scholes), never in matching or accounting.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Add, Sub};
use std::time::{SystemTime, UNIX_EPOCH};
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

/// A signed amount of cash in cents. Unlike [`Price`] it can be negative,
/// because it also measures cash flows: what an account pays is negative.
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

/// Seconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(u64);

const SECONDS_PER_YEAR: f64 = 365.0 * 24.0 * 3600.0;

impl Timestamp {
    pub const fn from_secs(secs: u64) -> Self {
        Self(secs)
    }

    pub fn secs(self) -> u64 {
        self.0
    }

    /// Wall-clock time. The exchange never calls this itself: callers pass
    /// `now` in, which keeps the core logic deterministic and testable.
    pub fn now() -> Self {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => Self(elapsed.as_secs()),
            // Only possible if the system clock is set before 1970.
            Err(_) => Self(0),
        }
    }

    pub fn plus_secs(self, secs: u64) -> Self {
        Self(self.0.saturating_add(secs))
    }

    /// Time from `self` until `later`, as a fraction of a year. Zero if
    /// `later` is already in the past.
    pub fn years_until(self, later: Self) -> f64 {
        later.0.saturating_sub(self.0) as f64 / SECONDS_PER_YEAR
    }
}

// Identifiers. They are all integers underneath, but separate types stop an
// `OrderId` from being passed where an `AccountId` is expected.

/// Identifies an order for its whole life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderId(u64);

impl OrderId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for OrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifies a trading account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(u64);

impl AccountId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifies one option series (kind + strike + expiry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeriesId(u64);

impl SeriesId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SeriesId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifies an executed trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TradeId(u64);

impl TradeId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TradeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    /// The side an order trades against.
    pub fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKind {
    Call,
    Put,
}

impl OptionKind {
    /// Intrinsic value per contract when the underlying is at `spot`: what
    /// exercising is worth, and zero when it is not worth exercising.
    pub fn payoff(self, spot: Price, strike: Price) -> Price {
        match self {
            Self::Call => spot.saturating_sub(strike),
            Self::Put => strike.saturating_sub(spot),
        }
    }
}

/// A series as a client asks for it, before the exchange assigns an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesDraft {
    pub kind: OptionKind,
    pub strike: Price,
    pub expiry: Timestamp,
}

/// A European, cash-settled option listed on the exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionSeries {
    pub id: SeriesId,
    pub kind: OptionKind,
    pub strike: Price,
    pub expiry: Timestamp,
}

/// How an order is priced. A market order has no price at all, so "market
/// order with a limit price" cannot be represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OrderKind {
    Limit { price: Price },
    Market,
}

/// An order as a client submits it, before the exchange assigns an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderDraft {
    pub account: AccountId,
    pub series: SeriesId,
    pub side: Side,
    pub kind: OrderKind,
    pub quantity: Quantity,
}

/// An execution between a resting (maker) order and an incoming (taker) one.
/// It always happens at the maker's price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trade {
    pub id: TradeId,
    pub series: SeriesId,
    pub price: Price,
    pub quantity: Quantity,
    pub buyer: AccountId,
    pub seller: AccountId,
    pub maker_order: OrderId,
    pub taker_order: OrderId,
    pub timestamp: Timestamp,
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

    #[test]
    fn timestamps_measure_years() {
        let start = Timestamp::from_secs(0);
        let one_year = start.plus_secs(365 * 24 * 3600);
        assert!((start.years_until(one_year) - 1.0).abs() < 1e-12);
        assert_eq!(one_year.years_until(start), 0.0);
    }

    #[test]
    fn ids_display_as_plain_numbers() {
        assert_eq!(OrderId::new(7).to_string(), "7");
        assert_eq!(AccountId::new(8).to_string(), "8");
        assert_eq!(SeriesId::new(9).to_string(), "9");
        assert_eq!(TradeId::new(10).to_string(), "10");
    }

    #[test]
    fn sides_are_opposite() {
        assert_eq!(Side::Buy.opposite(), Side::Sell);
        assert_eq!(Side::Sell.opposite(), Side::Buy);
    }

    #[test]
    fn payoff_is_floored_at_zero() {
        let strike = Price::from_cents(10_000);
        let above = Price::from_cents(12_500);
        let below = Price::from_cents(9_000);
        assert_eq!(
            OptionKind::Call.payoff(above, strike),
            Price::from_cents(2_500)
        );
        assert_eq!(OptionKind::Call.payoff(below, strike), Price::from_cents(0));
        assert_eq!(
            OptionKind::Put.payoff(below, strike),
            Price::from_cents(1_000)
        );
        assert_eq!(OptionKind::Put.payoff(above, strike), Price::from_cents(0));
    }

    #[test]
    fn order_kind_json_shape() {
        let limit = OrderKind::Limit {
            price: Price::from_cents(1200),
        };
        assert_eq!(
            serde_json::to_string(&limit).unwrap(),
            r#"{"type":"limit","price":1200}"#
        );
        let market: OrderKind = serde_json::from_str(r#"{"type":"market"}"#).unwrap();
        assert_eq!(market, OrderKind::Market);
    }
}
