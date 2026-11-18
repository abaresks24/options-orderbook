//! The exchange: every option series with its book, plus the ledger.
//!
//! This is plain synchronous code with no clock and no I/O. Callers pass the
//! current time in, which makes every rule here testable without waiting.

use crate::book::{BookDepth, BookError, OrderBook};
use crate::ledger::{Account, Ledger, LedgerError};
use crate::types::{
    AccountId, Cash, OptionSeries, OrderDraft, OrderId, OrderKind, Price, Quantity, SeriesDraft,
    SeriesId, Side, Timestamp, Trade, TradeId, MAX_ORDER_QUANTITY, MAX_PRICE_CENTS,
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

/// What the exchange did with a new order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderReceipt {
    pub order_id: OrderId,
    pub trades: Vec<Trade>,
    pub filled: Quantity,
    /// Quantity now resting in the book.
    pub resting: Quantity,
    /// Quantity of a market order dropped for lack of liquidity.
    pub unfilled: Quantity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelReceipt {
    pub order_id: OrderId,
    pub series: SeriesId,
    pub cancelled: Quantity,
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

    pub fn trades(&self) -> &[Trade] {
        &self.trades
    }

    /// Matches an order and books every resulting trade in the ledger.
    pub fn place_order(
        &mut self,
        draft: OrderDraft,
        now: Timestamp,
    ) -> Result<OrderReceipt, ExchangeError> {
        // Bounding price and quantity here guarantees that the premium of any
        // trade fits in the ledger's integers.
        if draft.quantity.contracts() > MAX_ORDER_QUANTITY {
            return Err(ExchangeError::InvalidOrder("quantity is too large"));
        }
        if let OrderKind::Limit { price } = draft.kind {
            if price.cents() > MAX_PRICE_CENTS {
                return Err(ExchangeError::InvalidOrder("price is too large"));
            }
        }
        self.ledger.account(draft.account)?;
        let Some(state) = self.series.get(&draft.series) else {
            return Err(ExchangeError::UnknownSeries(draft.series));
        };
        if state.status != SeriesStatus::Active {
            return Err(ExchangeError::SeriesSettled(draft.series));
        }
        if now >= state.spec.expiry {
            return Err(ExchangeError::SeriesExpired(draft.series));
        }

        let Some(state) = self.series.get_mut(&draft.series) else {
            return Err(ExchangeError::UnknownSeries(draft.series));
        };
        // The id is only consumed once the book has accepted the order.
        let order_id = OrderId::new(self.next_order + 1);
        let result = state.book.submit(
            order_id,
            draft.account,
            draft.side,
            draft.kind,
            draft.quantity,
        )?;
        self.next_order += 1;

        let mut trades = Vec::with_capacity(result.fills.len());
        for fill in &result.fills {
            let (buyer, seller) = match draft.side {
                Side::Buy => (draft.account, fill.maker_account),
                Side::Sell => (fill.maker_account, draft.account),
            };
            self.ledger
                .apply_trade(buyer, seller, draft.series, fill.price, fill.quantity)?;
            if fill.maker_remaining.is_zero() {
                self.open_orders.remove(&fill.maker_order);
            }
            trades.push(Trade {
                id: TradeId::new(next_id(&mut self.next_trade)),
                series: draft.series,
                price: fill.price,
                quantity: fill.quantity,
                buyer,
                seller,
                maker_order: fill.maker_order,
                taker_order: order_id,
                timestamp: now,
            });
        }
        if !result.rested.is_zero() {
            self.open_orders.insert(order_id, draft.series);
        }
        self.trades.extend_from_slice(&trades);

        Ok(OrderReceipt {
            order_id,
            filled: result.filled(),
            resting: result.rested,
            unfilled: result.unfilled,
            trades,
        })
    }

    pub fn cancel_order(&mut self, order_id: OrderId) -> Result<CancelReceipt, ExchangeError> {
        let Some(&series) = self.open_orders.get(&order_id) else {
            return Err(ExchangeError::UnknownOrder(order_id));
        };
        let Some(state) = self.series.get_mut(&series) else {
            return Err(ExchangeError::UnknownSeries(series));
        };
        let order = state.book.cancel(order_id)?;
        self.open_orders.remove(&order_id);
        Ok(CancelReceipt {
            order_id,
            series,
            cancelled: order.remaining,
        })
    }

    /// Cancels every open order of `account` and returns how many there were.
    pub fn cancel_orders_of(&mut self, account: AccountId) -> usize {
        let mut cancelled = 0;
        for state in self.series.values_mut() {
            for order in state.book.orders_of(account) {
                if state.book.cancel(order).is_ok() {
                    self.open_orders.remove(&order);
                    cancelled += 1;
                }
            }
        }
        cancelled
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
    use crate::types::{OptionKind, Position};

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

    fn order(account: AccountId, series: SeriesId, side: Side, cents: u64, qty: u64) -> OrderDraft {
        OrderDraft {
            account,
            series,
            side,
            kind: OrderKind::Limit {
                price: Price::from_cents(cents),
            },
            quantity: Quantity::new(qty),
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

    #[test]
    fn matching_orders_trade_and_update_the_ledger() {
        let mut s = setup();
        let resting = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 10), NOW)
            .unwrap();
        assert_eq!(resting.resting, Quantity::new(10));

        let receipt = s
            .exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 4), NOW)
            .unwrap();
        assert_eq!(receipt.filled, Quantity::new(4));
        assert_eq!(receipt.trades.len(), 1);
        assert_eq!(receipt.trades[0].buyer, s.bob);
        assert_eq!(receipt.trades[0].seller, s.alice);
        assert_eq!(s.exchange.trades().len(), 1);

        // Only the premium moves when the trade happens: 4 * 5.00.
        let bob = s.exchange.account(s.bob).unwrap();
        assert_eq!(bob.cash, Cash::from_cents(START_CASH - 2_000));
        assert_eq!(bob.positions.get(&s.call), Some(&Position::new(4)));
        let alice = s.exchange.account(s.alice).unwrap();
        assert_eq!(alice.cash, Cash::from_cents(START_CASH + 2_000));
        assert_eq!(alice.positions.get(&s.call), Some(&Position::new(-4)));

        let (_, depth) = s.exchange.series_book(s.call, 5).unwrap();
        assert_eq!(depth.asks[0].quantity, Quantity::new(6));
    }

    #[test]
    fn order_ids_increase_and_rejected_orders_do_not_consume_one() {
        let mut s = setup();
        let first = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Buy, 100, 1), NOW)
            .unwrap();
        let rejected = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Buy, 100, 0), NOW);
        assert_eq!(rejected, Err(ExchangeError::Book(BookError::ZeroQuantity)));
        let second = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Buy, 100, 1), NOW)
            .unwrap();
        assert_eq!(second.order_id.raw(), first.order_id.raw() + 1);
    }

    #[test]
    fn orders_need_a_known_account_and_series() {
        let mut s = setup();
        let ghost = AccountId::new(99);
        assert_eq!(
            s.exchange
                .place_order(order(ghost, s.call, Side::Buy, 100, 1), NOW),
            Err(ExchangeError::Ledger(LedgerError::UnknownAccount(ghost)))
        );
        let missing = SeriesId::new(99);
        assert_eq!(
            s.exchange
                .place_order(order(s.alice, missing, Side::Buy, 100, 1), NOW),
            Err(ExchangeError::UnknownSeries(missing))
        );
    }

    #[test]
    fn oversized_orders_are_rejected() {
        let mut s = setup();
        let too_many = order(s.alice, s.call, Side::Buy, 100, MAX_ORDER_QUANTITY + 1);
        assert!(matches!(
            s.exchange.place_order(too_many, NOW),
            Err(ExchangeError::InvalidOrder(_))
        ));
        let too_dear = order(s.alice, s.call, Side::Buy, MAX_PRICE_CENTS + 1, 1);
        assert!(matches!(
            s.exchange.place_order(too_dear, NOW),
            Err(ExchangeError::InvalidOrder(_))
        ));
    }

    #[test]
    fn expired_series_rejects_orders() {
        let mut s = setup();
        assert_eq!(
            s.exchange
                .place_order(order(s.alice, s.call, Side::Buy, 100, 1), EXPIRY),
            Err(ExchangeError::SeriesExpired(s.call))
        );
    }

    #[test]
    fn cancel_works_once_and_only_for_open_orders() {
        let mut s = setup();
        let receipt = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Buy, 100, 3), NOW)
            .unwrap();
        let cancelled = s.exchange.cancel_order(receipt.order_id).unwrap();
        assert_eq!(cancelled.cancelled, Quantity::new(3));
        assert_eq!(
            s.exchange.cancel_order(receipt.order_id),
            Err(ExchangeError::UnknownOrder(receipt.order_id))
        );
    }

    #[test]
    fn fully_filled_maker_can_no_longer_be_cancelled() {
        let mut s = setup();
        let maker = s
            .exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 2), NOW)
            .unwrap();
        s.exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 2), NOW)
            .unwrap();
        assert_eq!(
            s.exchange.cancel_order(maker.order_id),
            Err(ExchangeError::UnknownOrder(maker.order_id))
        );
    }

    #[test]
    fn cancel_orders_of_only_touches_that_account() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Buy, 100, 1), NOW)
            .unwrap();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 900, 1), NOW)
            .unwrap();
        let kept = s
            .exchange
            .place_order(order(s.bob, s.call, Side::Buy, 90, 1), NOW)
            .unwrap();
        assert_eq!(s.exchange.cancel_orders_of(s.alice), 2);
        assert_eq!(s.exchange.cancel_orders_of(s.alice), 0);
        assert!(s.exchange.cancel_order(kept.order_id).is_ok());
    }

    #[test]
    fn exchange_survives_a_json_round_trip() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 5), NOW)
            .unwrap();
        s.exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 2), NOW)
            .unwrap();
        let json = serde_json::to_string(&s.exchange).unwrap();
        let restored: Exchange = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, s.exchange);
    }
}
