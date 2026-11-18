//! The exchange: every option series with its book, plus the ledger.
//!
//! This is plain synchronous code with no clock and no I/O. Callers pass the
//! current time in, which makes every rule here testable without waiting.

use crate::book::{BookDepth, BookError, OrderBook};
use crate::ledger::{Account, Ledger, LedgerError};
use crate::types::{
    AccountId, Cash, OptionSeries, OrderId, Price, Quantity, SeriesDraft, SeriesId, Timestamp,
    Trade, MAX_PRICE_CENTS,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use thiserror::Error;

/// Everything the exchange can refuse to do. Errors of the book and of the
/// ledger are wrapped, so `?` converts them on the way up.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExchangeError {
    #[error("series {0} does not exist")]
    UnknownSeries(SeriesId),
    #[error("order {0} does not exist or is no longer open")]
    UnknownOrder(OrderId),
    #[error("series {0} has expired and no longer accepts orders")]
    SeriesExpired(SeriesId),
    #[error("series {0} is already settled")]
    SeriesSettled(SeriesId),
    #[error("series {0} has not reached its expiry yet")]
    NotYetExpired(SeriesId),
    #[error("invalid series: {0}")]
    InvalidSeries(&'static str),
    #[error("invalid order: {0}")]
    InvalidOrder(&'static str),
    #[error("a deposit must add something and cannot be negative")]
    InvalidDeposit,
    #[error(transparent)]
    Book(#[from] BookError),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

/// A series trades until its expiry, then settles exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SeriesStatus {
    Active,
    Settled {
        settlement_price: Price,
        /// Whether the option was in the money and the assets changed hands.
        exercised: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeriesState {
    spec: OptionSeries,
    status: SeriesStatus,
    book: OrderBook,
}

impl SeriesState {
    fn info(&self) -> SeriesInfo {
        SeriesInfo {
            spec: self.spec,
            status: self.status,
        }
    }

    /// Whether the series still accepts orders at `now`.
    fn is_tradable(&self, now: Timestamp) -> bool {
        self.status == SeriesStatus::Active && now < self.spec.expiry
    }
}

/// A series and its lifecycle status, as shown to clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesInfo {
    #[serde(flatten)]
    pub spec: OptionSeries,
    pub status: SeriesStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    series: BTreeMap<SeriesId, SeriesState>,
    ledger: Ledger,
    trades: Vec<Trade>,
    /// Which series each open order rests in, so a cancel needs only the id.
    open_orders: HashMap<OrderId, SeriesId>,
    next_series: u64,
    next_account: u64,
    next_order: u64,
    next_trade: u64,
}

impl Exchange {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_account(
        &mut self,
        cash: Cash,
        underlying: Quantity,
    ) -> Result<AccountId, ExchangeError> {
        if cash < Cash::ZERO {
            return Err(ExchangeError::InvalidDeposit);
        }
        let id = AccountId::new(next_id(&mut self.next_account));
        self.ledger.open(id, cash, underlying);
        Ok(id)
    }

    /// Adds cash, underlying, or both to an account.
    pub fn deposit(
        &mut self,
        account: AccountId,
        cash: Cash,
        underlying: Quantity,
    ) -> Result<(), ExchangeError> {
        let adds_nothing = cash == Cash::ZERO && underlying.is_zero();
        if cash < Cash::ZERO || adds_nothing {
            return Err(ExchangeError::InvalidDeposit);
        }
        Ok(self.ledger.deposit(account, cash, underlying)?)
    }

    pub fn account(&self, id: AccountId) -> Result<&Account, ExchangeError> {
        Ok(self.ledger.account(id)?)
    }

    /// Lists a new series: the draft becomes an [`OptionSeries`] with an id.
    pub fn create_series(
        &mut self,
        draft: SeriesDraft,
        now: Timestamp,
    ) -> Result<OptionSeries, ExchangeError> {
        if draft.strike.is_zero() || draft.strike.cents() > MAX_PRICE_CENTS {
            return Err(ExchangeError::InvalidSeries("strike is out of range"));
        }
        if draft.expiry <= now {
            return Err(ExchangeError::InvalidSeries("expiry must be in the future"));
        }
        let spec = OptionSeries {
            id: SeriesId::new(next_id(&mut self.next_series)),
            kind: draft.kind,
            strike: draft.strike,
            expiry: draft.expiry,
        };
        let state = SeriesState {
            spec,
            status: SeriesStatus::Active,
            book: OrderBook::new(),
        };
        self.series.insert(spec.id, state);
        Ok(spec)
    }

    pub fn list_series(&self) -> Vec<SeriesInfo> {
        self.series.values().map(SeriesState::info).collect()
    }

    /// Series that still accept orders at `now`.
    pub fn tradable_series(&self, now: Timestamp) -> Vec<OptionSeries> {
        self.series
            .values()
            .filter(|state| state.is_tradable(now))
            .map(|state| state.spec)
            .collect()
    }

    /// A series together with the best `max_levels` levels of its book.
    pub fn series_book(
        &self,
        id: SeriesId,
        max_levels: usize,
    ) -> Result<(SeriesInfo, BookDepth), ExchangeError> {
        let Some(state) = self.series.get(&id) else {
            return Err(ExchangeError::UnknownSeries(id));
        };
        Ok((state.info(), state.book.depth(max_levels)))
    }
}

/// Hands out 1, 2, 3, ... from a counter.
fn next_id(counter: &mut u64) -> u64 {
    *counter += 1;
    *counter
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OptionKind;

    const NOW: Timestamp = Timestamp::from_secs(1_000);
    const EXPIRY: Timestamp = Timestamp::from_secs(2_000);
    /// Strike of the test series: 100.00.
    const STRIKE: Price = Price::from_cents(10_000);
    /// Every test account starts with 10,000.00 and 50 units of underlying.
    const START_CASH: i64 = 1_000_000;
    const START_UNDERLYING: u64 = 50;

    struct Setup {
        exchange: Exchange,
        alice: AccountId,
        bob: AccountId,
        call: SeriesId,
    }

    fn draft(kind: OptionKind) -> SeriesDraft {
        SeriesDraft {
            kind,
            strike: STRIKE,
            expiry: EXPIRY,
        }
    }

    fn open(exchange: &mut Exchange, cents: i64, underlying: u64) -> AccountId {
        exchange
            .open_account(Cash::from_cents(cents), Quantity::new(underlying))
            .unwrap()
    }

    /// Two funded accounts and one call struck at 100.00.
    fn setup() -> Setup {
        let mut exchange = Exchange::new();
        let alice = open(&mut exchange, START_CASH, START_UNDERLYING);
        let bob = open(&mut exchange, START_CASH, START_UNDERLYING);
        let call = exchange
            .create_series(draft(OptionKind::Call), NOW)
            .unwrap()
            .id;
        Setup {
            exchange,
            alice,
            bob,
            call,
        }
    }

    fn balances(exchange: &Exchange, id: AccountId) -> (i64, u64) {
        let account = exchange.account(id).unwrap();
        (account.cash.cents(), account.underlying.contracts())
    }

    #[test]
    fn accounts_get_increasing_ids_and_their_assets() {
        let s = setup();
        assert_eq!(s.bob.raw(), s.alice.raw() + 1);
        assert_eq!(
            balances(&s.exchange, s.alice),
            (START_CASH, START_UNDERLYING)
        );
    }

    #[test]
    fn deposits_must_add_something() {
        let mut s = setup();
        let nothing = s.exchange.deposit(s.alice, Cash::ZERO, Quantity::ZERO);
        assert_eq!(nothing, Err(ExchangeError::InvalidDeposit));
        let negative = s
            .exchange
            .deposit(s.alice, Cash::from_cents(-1), Quantity::new(1));
        assert_eq!(negative, Err(ExchangeError::InvalidDeposit));

        s.exchange
            .deposit(s.alice, Cash::from_cents(500), Quantity::new(2))
            .unwrap();
        assert_eq!(
            balances(&s.exchange, s.alice),
            (START_CASH + 500, START_UNDERLYING + 2)
        );
        assert_eq!(
            s.exchange
                .open_account(Cash::from_cents(-1), Quantity::ZERO),
            Err(ExchangeError::InvalidDeposit)
        );
    }

    #[test]
    fn invalid_series_are_rejected() {
        let mut exchange = Exchange::new();
        let no_strike = SeriesDraft {
            strike: Price::from_cents(0),
            ..draft(OptionKind::Call)
        };
        assert!(matches!(
            exchange.create_series(no_strike, NOW),
            Err(ExchangeError::InvalidSeries(_))
        ));
        let already_expired = SeriesDraft {
            expiry: NOW,
            ..draft(OptionKind::Call)
        };
        assert!(matches!(
            exchange.create_series(already_expired, NOW),
            Err(ExchangeError::InvalidSeries(_))
        ));
    }

    #[test]
    fn series_are_listed_with_their_status() {
        let s = setup();
        let listed = s.exchange.list_series();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].spec.id, s.call);
        assert_eq!(listed[0].status, SeriesStatus::Active);
        assert_eq!(s.exchange.tradable_series(NOW).len(), 1);
        assert!(s.exchange.tradable_series(EXPIRY).is_empty());
    }
}
