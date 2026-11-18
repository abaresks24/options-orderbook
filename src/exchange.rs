//! The exchange: every option series with its book, plus the ledger.
//!
//! This is plain synchronous code with no clock and no I/O. Callers pass the
//! current time in, which makes every rule here testable without waiting.

use crate::book::{BookDepth, BookError, Exposure, OrderBook};
use crate::ledger::{Account, Ledger, LedgerError, Settlement};
use crate::types::{
    AccountId, Cash, OptionKind, OptionSeries, OrderDraft, OrderId, OrderKind, Position, Price,
    Quantity, SeriesDraft, SeriesId, Side, Timestamp, Trade, TradeId, MAX_ORDER_QUANTITY,
    MAX_PRICE_CENTS,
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
    #[error(
        "not enough collateral: with this order the account must hold {}.{:02} in cash and {} units of the underlying",
        .needed.cash.cents() / 100,
        .needed.cash.cents() % 100,
        .needed.underlying.contracts()
    )]
    InsufficientCollateral { needed: Collateral },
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

/// What an account must keep available to honour its positions and its
/// resting orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Collateral {
    pub cash: Cash,
    pub underlying: Quantity,
}

impl Collateral {
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            cash: self.cash.checked_add(other.cash)?,
            underlying: self.underlying + other.underlying,
        })
    }

    /// Whether an account holding `account`'s balances has at least this.
    fn is_covered_by(self, account: &Account) -> bool {
        self.cash <= account.cash && self.underlying <= account.underlying
    }
}

/// An account as shown to clients: what it holds, and how much of that is
/// locked as collateral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountView {
    pub cash: Cash,
    pub underlying: Quantity,
    pub locked: Collateral,
    pub positions: BTreeMap<SeriesId, Position>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementReport {
    pub series: SeriesId,
    pub settlement_price: Price,
    pub exercised: bool,
    pub cancelled_orders: usize,
    pub settlements: Vec<Settlement>,
}

/// A market maker's refresh: the quotes to withdraw and the ones to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteUpdate {
    pub account: AccountId,
    pub series: SeriesId,
    /// Quotes from the previous refresh. Those already filled are skipped.
    pub stale: Vec<OrderId>,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub size: Quantity,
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

        // The account must be able to back the order before it reaches the book.
        let premium = match (draft.side, draft.kind) {
            (Side::Sell, _) => Some(Cash::ZERO),
            (Side::Buy, OrderKind::Limit { price }) => Cash::notional(price, draft.quantity),
            (Side::Buy, OrderKind::Market) => state.book.market_buy_cost(draft.quantity),
        };
        let premium = premium.ok_or(LedgerError::Overflow)?;
        self.check_collateral(&draft, premium)?;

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

    /// What `account` holds and how much of it is locked.
    pub fn account_view(&self, id: AccountId) -> Result<AccountView, ExchangeError> {
        let account = self.ledger.account(id)?;
        Ok(AccountView {
            cash: account.cash,
            underlying: account.underlying,
            locked: self.required_collateral(id, None)?,
            positions: account.positions.clone(),
        })
    }

    /// Refuses an order the account could not honour.
    ///
    /// Nothing is set aside when an order is accepted. Instead, what the
    /// account needs is recomputed from scratch, as if the new order were
    /// already in the book, and compared with what the account holds.
    fn check_collateral(&self, draft: &OrderDraft, premium: Cash) -> Result<(), ExchangeError> {
        let pending = match draft.side {
            Side::Buy => Exposure {
                buy_quantity: draft.quantity,
                buy_premium: premium,
                sell_quantity: Quantity::ZERO,
            },
            Side::Sell => Exposure {
                sell_quantity: draft.quantity,
                ..Exposure::default()
            },
        };
        let needed = self.required_collateral(draft.account, Some((draft.series, pending)))?;
        if needed.is_covered_by(self.ledger.account(draft.account)?) {
            Ok(())
        } else {
            Err(ExchangeError::InsufficientCollateral { needed })
        }
    }

    /// Everything `account` must hold: the sum, over every active series, of
    /// what its position and its resting orders require. `pending` adds an
    /// order that is not in the book yet.
    fn required_collateral(
        &self,
        account: AccountId,
        pending: Option<(SeriesId, Exposure)>,
    ) -> Result<Collateral, ExchangeError> {
        let holder = self.ledger.account(account)?;
        let mut total = Collateral::default();
        for state in self.series.values() {
            if state.status != SeriesStatus::Active {
                continue;
            }
            let mut resting = state.book.exposure_of(account);
            if let Some((series, order)) = pending {
                if series == state.spec.id {
                    resting = resting.and_then(|exposure| exposure.checked_add(order));
                }
            }
            let needed = resting.and_then(|resting| {
                series_collateral(&state.spec, holder.position(state.spec.id), resting)
            });
            total = needed
                .and_then(|needed| total.checked_add(needed))
                .ok_or(LedgerError::Overflow)?;
        }
        Ok(total)
    }

    /// Withdraws a market maker's previous quotes and posts the new ones.
    /// Returns the ids of the new quotes that are resting in the book.
    ///
    /// Doing both in one call means no other order can slip in between the
    /// cancel and the new quotes.
    pub fn replace_quotes(
        &mut self,
        update: QuoteUpdate,
        now: Timestamp,
    ) -> Result<Vec<OrderId>, ExchangeError> {
        for order in update.stale {
            // A quote that was fully filled is no longer open: nothing to do.
            let _ = self.cancel_order(order);
        }
        let mut resting = Vec::new();
        for (side, price) in [(Side::Buy, update.bid), (Side::Sell, update.ask)] {
            let Some(price) = price else { continue };
            let draft = OrderDraft {
                account: update.account,
                series: update.series,
                side,
                kind: OrderKind::Limit { price },
                quantity: update.size,
            };
            match self.place_order(draft, now) {
                Ok(receipt) if receipt.resting.is_zero() => {}
                Ok(receipt) => resting.push(receipt.order_id),
                Err(error) => {
                    // Do not leave half a quote behind.
                    for order in resting {
                        let _ = self.cancel_order(order);
                    }
                    return Err(error);
                }
            }
        }
        Ok(resting)
    }

    /// Settles an expired series against the underlying price. If the option
    /// is in the money it is exercised: the underlying and the strike change
    /// hands. Otherwise everyone keeps what they had locked.
    pub fn settle(
        &mut self,
        series: SeriesId,
        settlement_price: Price,
        now: Timestamp,
    ) -> Result<SettlementReport, ExchangeError> {
        let Some(state) = self.series.get_mut(&series) else {
            return Err(ExchangeError::UnknownSeries(series));
        };
        if state.status != SeriesStatus::Active {
            return Err(ExchangeError::SeriesSettled(series));
        }
        if now < state.spec.expiry {
            return Err(ExchangeError::NotYetExpired(series));
        }

        let OptionSeries { kind, strike, .. } = state.spec;
        // Exercising is only worth it when the option has intrinsic value.
        let exercised = !kind.payoff(settlement_price, strike).is_zero();
        let settlements = self.ledger.settle_series(series, kind, strike, exercised)?;

        let cancelled = state.book.cancel_all();
        for order in &cancelled {
            self.open_orders.remove(&order.id);
        }
        state.status = SeriesStatus::Settled {
            settlement_price,
            exercised,
        };
        Ok(SettlementReport {
            series,
            settlement_price,
            exercised,
            cancelled_orders: cancelled.len(),
            settlements,
        })
    }

    /// Series whose expiry has passed but that are not settled yet.
    pub fn due_for_settlement(&self, now: Timestamp) -> Vec<SeriesId> {
        self.series
            .values()
            .filter(|state| state.status == SeriesStatus::Active && now >= state.spec.expiry)
            .map(|state| state.spec.id)
            .collect()
    }

    /// Settles every series that is due, all at the same underlying price.
    pub fn settle_expired(
        &mut self,
        settlement_price: Price,
        now: Timestamp,
    ) -> Vec<Result<SettlementReport, ExchangeError>> {
        self.due_for_settlement(now)
            .into_iter()
            .map(|series| self.settle(series, settlement_price, now))
            .collect()
    }
}

/// Hands out 1, 2, 3, ... from a counter.
fn next_id(counter: &mut u64) -> u64 {
    *counter += 1;
    *counter
}

/// What one series requires from an account that holds `position` contracts
/// and has `resting` orders in its book. `None` on overflow.
///
/// Exercising an option swaps one unit of the underlying against the strike,
/// and both sides of that swap are funded in advance:
///
/// - call: the buyer locks the strike in cash, the writer locks the underlying;
/// - put: the buyer locks the underlying, the writer locks the strike in cash.
///
/// Resting orders count as if they were already filled, and bids also lock
/// the premium they would pay.
fn series_collateral(
    spec: &OptionSeries,
    position: Position,
    resting: Exposure,
) -> Option<Collateral> {
    let position = position.contracts();
    let buys = i64::try_from(resting.buy_quantity.contracts()).ok()?;
    let sells = i64::try_from(resting.sell_quantity.contracts()).ok()?;

    // The largest long and the largest short the account could end up with:
    // every bid fills, or every offer fills.
    let long = position.checked_add(buys)?.max(0);
    let short = sells.checked_sub(position)?.max(0);
    let long = Quantity::new(u64::try_from(long).ok()?);
    let short = Quantity::new(u64::try_from(short).ok()?);

    let (pays_strike, delivers_underlying) = match spec.kind {
        OptionKind::Call => (long, short),
        OptionKind::Put => (short, long),
    };
    let strikes = Cash::notional(spec.strike, pays_strike)?;
    Some(Collateral {
        cash: strikes.checked_add(resting.buy_premium)?,
        underlying: delivers_underlying,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn locked(exchange: &Exchange, id: AccountId) -> (i64, u64) {
        let locked = exchange.account_view(id).unwrap().locked;
        (locked.cash.cents(), locked.underlying.contracts())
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

    #[test]
    fn writing_a_call_locks_the_underlying() {
        let mut s = setup();
        // Offering 10 calls locks 10 units, even before anyone buys them.
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 10), NOW)
            .unwrap();
        assert_eq!(locked(&s.exchange, s.alice), (0, 10));

        // Alice holds 50 units: 41 more contracts would need 51.
        let too_many = order(s.alice, s.call, Side::Sell, 500, 41);
        assert!(matches!(
            s.exchange.place_order(too_many, NOW),
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
        // Cancelling frees the collateral again.
        assert_eq!(s.exchange.cancel_orders_of(s.alice), 1);
        assert_eq!(locked(&s.exchange, s.alice), (0, 0));
    }

    #[test]
    fn buying_a_call_locks_the_strike_and_the_premium() {
        let mut s = setup();
        // A bid for 4 calls at 5.00: 4 * 100.00 of strike + 4 * 5.00 of premium.
        s.exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 4), NOW)
            .unwrap();
        assert_eq!(locked(&s.exchange, s.bob), (42_000, 0));

        // Once filled, the premium is paid and only the strike stays locked.
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 4), NOW)
            .unwrap();
        assert_eq!(locked(&s.exchange, s.bob), (40_000, 0));
        assert_eq!(locked(&s.exchange, s.alice), (0, 4));
    }

    #[test]
    fn a_buyer_without_the_strike_is_refused() {
        let mut s = setup();
        let poor = open(&mut s.exchange, 15_000, 0);
        // One call needs 100.00 + 5.00: fine. Two would need 210.00.
        s.exchange
            .place_order(order(poor, s.call, Side::Buy, 500, 1), NOW)
            .unwrap();
        let second = s
            .exchange
            .place_order(order(poor, s.call, Side::Buy, 500, 1), NOW);
        assert!(matches!(
            second,
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
    }

    #[test]
    fn a_put_locks_the_opposite_assets() {
        let mut s = setup();
        let put = s
            .exchange
            .create_series(draft(OptionKind::Put), NOW)
            .unwrap()
            .id;
        // The writer of a put must be able to pay the strike.
        s.exchange
            .place_order(order(s.alice, put, Side::Sell, 300, 5), NOW)
            .unwrap();
        assert_eq!(locked(&s.exchange, s.alice), (50_000, 0));
        // The buyer must hold the underlying to deliver, plus the premium.
        s.exchange
            .place_order(order(s.bob, put, Side::Buy, 300, 5), NOW)
            .unwrap();
        assert_eq!(locked(&s.exchange, s.bob), (0, 5));

        // With no underlying at all, a put cannot be bought.
        let empty_handed = open(&mut s.exchange, START_CASH, 0);
        s.exchange
            .place_order(order(s.alice, put, Side::Sell, 300, 1), NOW)
            .unwrap();
        assert!(matches!(
            s.exchange
                .place_order(order(empty_handed, put, Side::Buy, 300, 1), NOW),
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
    }

    #[test]
    fn closing_a_position_needs_no_new_collateral() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 4), NOW)
            .unwrap();
        let buyer = open(&mut s.exchange, 42_000, 0);
        s.exchange
            .place_order(order(buyer, s.call, Side::Buy, 500, 4), NOW)
            .unwrap();
        // The buyer is long 4 with no underlying. Selling those 4 back is
        // not writing a call: it must be accepted.
        s.exchange
            .place_order(order(buyer, s.call, Side::Sell, 600, 4), NOW)
            .unwrap();
        // Selling a fifth one would be writing a call without the underlying.
        assert!(matches!(
            s.exchange
                .place_order(order(buyer, s.call, Side::Sell, 600, 1), NOW),
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
    }

    #[test]
    fn a_market_buy_is_checked_against_what_it_will_really_cost() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 5_000, 1), NOW)
            .unwrap();
        let market_buy = |account| OrderDraft {
            account,
            series: s.call,
            side: Side::Buy,
            kind: OrderKind::Market,
            quantity: Quantity::new(1),
        };
        // 100.00 of strike + 50.00 of premium are needed: 149.99 is not enough.
        let short_of_a_cent = open(&mut s.exchange, 14_999, 0);
        assert!(matches!(
            s.exchange.place_order(market_buy(short_of_a_cent), NOW),
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
        let exact = open(&mut s.exchange, 15_000, 0);
        let receipt = s.exchange.place_order(market_buy(exact), NOW).unwrap();
        assert_eq!(receipt.filled, Quantity::new(1));
        assert_eq!(balances(&s.exchange, exact), (10_000, 0));
    }

    #[test]
    fn in_the_money_call_is_exercised_at_expiry() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 2), NOW)
            .unwrap();
        s.exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 2), NOW)
            .unwrap();
        // A leftover order that settlement must cancel.
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 900, 1), NOW)
            .unwrap();

        // Underlying at 130.00, strike 100.00: the call is exercised.
        let report = s
            .exchange
            .settle(s.call, Price::from_cents(13_000), EXPIRY)
            .unwrap();
        assert!(report.exercised);
        assert_eq!(report.cancelled_orders, 1);
        assert_eq!(report.settlements.len(), 2);

        // Bob paid 2 * 5.00 of premium, then 2 * 100.00 for 2 units.
        assert_eq!(
            balances(&s.exchange, s.bob),
            (START_CASH - 1_000 - 20_000, START_UNDERLYING + 2)
        );
        assert_eq!(
            balances(&s.exchange, s.alice),
            (START_CASH + 1_000 + 20_000, START_UNDERLYING - 2)
        );
        assert!(s.exchange.account(s.bob).unwrap().positions.is_empty());
        // Nothing is locked any more.
        assert_eq!(locked(&s.exchange, s.bob), (0, 0));
        assert_eq!(locked(&s.exchange, s.alice), (0, 0));
        let (_, depth) = s.exchange.series_book(s.call, 5).unwrap();
        assert_eq!(depth, BookDepth::default());
    }

    #[test]
    fn out_of_the_money_call_gives_everything_back() {
        let mut s = setup();
        s.exchange
            .place_order(order(s.alice, s.call, Side::Sell, 500, 2), NOW)
            .unwrap();
        s.exchange
            .place_order(order(s.bob, s.call, Side::Buy, 500, 2), NOW)
            .unwrap();

        // Underlying at 90.00, below the strike: not exercised.
        let report = s
            .exchange
            .settle(s.call, Price::from_cents(9_000), EXPIRY)
            .unwrap();
        assert!(!report.exercised);
        // Only the premium changed hands; the collateral is free again.
        assert_eq!(
            balances(&s.exchange, s.bob),
            (START_CASH - 1_000, START_UNDERLYING)
        );
        assert_eq!(
            balances(&s.exchange, s.alice),
            (START_CASH + 1_000, START_UNDERLYING)
        );
        assert_eq!(locked(&s.exchange, s.bob), (0, 0));
    }

    #[test]
    fn settlement_happens_at_expiry_and_only_once() {
        let mut s = setup();
        let spot = Price::from_cents(13_000);
        assert_eq!(
            s.exchange.settle(s.call, spot, NOW),
            Err(ExchangeError::NotYetExpired(s.call))
        );
        assert!(s.exchange.due_for_settlement(NOW).is_empty());
        assert_eq!(s.exchange.due_for_settlement(EXPIRY), vec![s.call]);

        s.exchange.settle(s.call, spot, EXPIRY).unwrap();
        assert_eq!(
            s.exchange.settle(s.call, spot, EXPIRY),
            Err(ExchangeError::SeriesSettled(s.call))
        );
        assert!(s.exchange.due_for_settlement(EXPIRY).is_empty());
        assert_eq!(
            s.exchange
                .place_order(order(s.alice, s.call, Side::Buy, 100, 1), EXPIRY),
            Err(ExchangeError::SeriesSettled(s.call))
        );
    }

    #[test]
    fn settle_expired_settles_only_what_is_due() {
        let mut s = setup();
        let later = SeriesDraft {
            expiry: EXPIRY.plus_secs(1_000),
            ..draft(OptionKind::Call)
        };
        let later = s.exchange.create_series(later, NOW).unwrap().id;
        let spot = Price::from_cents(13_000);

        assert!(s.exchange.settle_expired(spot, NOW).is_empty());
        let reports = s.exchange.settle_expired(spot, EXPIRY);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].as_ref().unwrap().series, s.call);

        let (info, _) = s.exchange.series_book(later, 1).unwrap();
        assert_eq!(info.status, SeriesStatus::Active);
    }

    #[test]
    fn replace_quotes_swaps_old_quotes_for_new_ones() {
        let mut s = setup();
        let update = |stale: Vec<OrderId>, bid: u64, ask: u64| QuoteUpdate {
            account: s.alice,
            series: s.call,
            stale,
            bid: Some(Price::from_cents(bid)),
            ask: Some(Price::from_cents(ask)),
            size: Quantity::new(5),
        };
        let first = s
            .exchange
            .replace_quotes(update(Vec::new(), 950, 1_050), NOW)
            .unwrap();
        assert_eq!(first.len(), 2);

        let second = s
            .exchange
            .replace_quotes(update(first, 960, 1_060), NOW)
            .unwrap();
        assert_eq!(second.len(), 2);

        // Only the new quotes are left: one level per side.
        let (_, depth) = s.exchange.series_book(s.call, 5).unwrap();
        assert_eq!(depth.bids.len(), 1);
        assert_eq!(depth.bids[0].price, Price::from_cents(960));
        assert_eq!(depth.asks.len(), 1);
        assert_eq!(depth.asks[0].price, Price::from_cents(1_060));
    }

    #[test]
    fn replace_quotes_leaves_nothing_behind_when_one_side_is_refused() {
        let mut s = setup();
        // Enough cash to bid for one call, but no underlying to offer one.
        let maker = open(&mut s.exchange, 20_000, 0);
        let update = QuoteUpdate {
            account: maker,
            series: s.call,
            stale: Vec::new(),
            bid: Some(Price::from_cents(950)),
            ask: Some(Price::from_cents(1_050)),
            size: Quantity::new(1),
        };
        assert!(matches!(
            s.exchange.replace_quotes(update, NOW),
            Err(ExchangeError::InsufficientCollateral { .. })
        ));
        let (_, depth) = s.exchange.series_book(s.call, 5).unwrap();
        assert_eq!(depth, BookDepth::default());
    }
}
