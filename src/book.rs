//! A limit order book for one option series, with price-time priority.
//!
//! Each side is a `BTreeMap` from price to a FIFO queue of orders. The map
//! keeps price levels sorted, so the best price is the first (asks) or last
//! (bids) entry; the queue keeps orders at the same price in arrival order.

use crate::types::{AccountId, OrderId, OrderKind, Price, Quantity, Side};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::{Index, IndexMut};
use thiserror::Error;

/// Why the book refused an order or a cancel.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BookError {
    #[error("order quantity must be greater than zero")]
    ZeroQuantity,
    #[error("limit price must be greater than zero")]
    ZeroPrice,
    #[error("order {0} is already in the book")]
    DuplicateOrder(OrderId),
    #[error("order {0} is not resting in the book")]
    UnknownOrder(OrderId),
}

/// An order waiting in the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestingOrder {
    pub id: OrderId,
    pub account: AccountId,
    pub remaining: Quantity,
}

/// One execution against a resting order, at that order's price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fill {
    pub maker_order: OrderId,
    pub maker_account: AccountId,
    pub price: Price,
    pub quantity: Quantity,
    /// What the maker still has in the book after this fill.
    pub maker_remaining: Quantity,
}

/// What happened to an incoming order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MatchResult {
    pub fills: Vec<Fill>,
    /// Quantity left resting in the book (limit orders only).
    pub rested: Quantity,
    /// Quantity dropped because a market order ran out of liquidity.
    pub unfilled: Quantity,
}

impl MatchResult {
    pub fn filled(&self) -> Quantity {
        self.fills
            .iter()
            .fold(Quantity::ZERO, |sum, fill| sum + fill.quantity)
    }
}

/// Aggregated view of one price level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub price: Price,
    pub quantity: Quantity,
    pub orders: usize,
}

/// The top of the book: bids from highest price, asks from lowest.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BookDepth {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

/// The price levels of one side, sorted by price.
type Levels = BTreeMap<Price, VecDeque<RestingOrder>>;

/// Both sides of the book. Indexing with a [`Side`] gives the orders of that
/// side: `sides[Side::Buy]` are the bids, `sides[Side::Sell]` the asks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Sides {
    bids: Levels,
    asks: Levels,
}

impl Index<Side> for Sides {
    type Output = Levels;

    fn index(&self, side: Side) -> &Levels {
        match side {
            Side::Buy => &self.bids,
            Side::Sell => &self.asks,
        }
    }
}

impl IndexMut<Side> for Sides {
    fn index_mut(&mut self, side: Side) -> &mut Levels {
        match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBook {
    sides: Sides,
    /// Where each resting order lives, so a cancel does not scan the book.
    index: HashMap<OrderId, (Side, Price)>,
}

impl OrderBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Matches an incoming order against the opposite side, then rests what
    /// is left of a limit order. A market order never rests.
    pub fn submit(
        &mut self,
        id: OrderId,
        account: AccountId,
        side: Side,
        kind: OrderKind,
        quantity: Quantity,
    ) -> Result<MatchResult, BookError> {
        if quantity.is_zero() {
            return Err(BookError::ZeroQuantity);
        }
        if self.index.contains_key(&id) {
            return Err(BookError::DuplicateOrder(id));
        }
        let limit = match kind {
            OrderKind::Limit { price } if price.is_zero() => return Err(BookError::ZeroPrice),
            OrderKind::Limit { price } => Some(price),
            OrderKind::Market => None,
        };

        let mut remaining = quantity;
        let mut fills = Vec::new();
        let opposite = &mut self.sides[side.opposite()];

        while !remaining.is_zero() {
            // Best opposite level: lowest ask for a buyer, highest bid for a seller.
            let best = match side {
                Side::Buy => opposite.first_entry(),
                Side::Sell => opposite.last_entry(),
            };
            let Some(mut level) = best else { break };
            let price = *level.key();
            if !crosses(side, limit, price) {
                break;
            }

            // Fill the orders of this level from the oldest to the newest.
            let queue = level.get_mut();
            while !remaining.is_zero() {
                let Some(maker) = queue.front_mut() else {
                    break;
                };
                let traded = remaining.min(maker.remaining);
                remaining = remaining - traded;
                maker.remaining = maker.remaining - traded;
                fills.push(Fill {
                    maker_order: maker.id,
                    maker_account: maker.account,
                    price,
                    quantity: traded,
                    maker_remaining: maker.remaining,
                });
                if maker.remaining.is_zero() {
                    self.index.remove(&maker.id);
                    queue.pop_front();
                }
            }
            if queue.is_empty() {
                level.remove();
            }
        }

        let mut result = MatchResult {
            fills,
            ..MatchResult::default()
        };
        match limit {
            Some(price) if !remaining.is_zero() => {
                let order = RestingOrder {
                    id,
                    account,
                    remaining,
                };
                self.sides[side].entry(price).or_default().push_back(order);
                self.index.insert(id, (side, price));
                result.rested = remaining;
            }
            _ => result.unfilled = remaining,
        }
        Ok(result)
    }

    pub fn best_bid(&self) -> Option<Price> {
        self.sides.bids.keys().next_back().copied()
    }

    pub fn best_ask(&self) -> Option<Price> {
        self.sides.asks.keys().next().copied()
    }

    /// Number of orders currently resting.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The best `max_levels` price levels on each side.
    pub fn depth(&self, max_levels: usize) -> BookDepth {
        let bids = self.sides.bids.iter().rev().take(max_levels);
        let asks = self.sides.asks.iter().take(max_levels);
        BookDepth {
            bids: bids.map(summarize).collect(),
            asks: asks.map(summarize).collect(),
        }
    }
}

/// Whether a taker with this limit accepts trading at `maker_price`.
fn crosses(taker_side: Side, limit: Option<Price>, maker_price: Price) -> bool {
    match (taker_side, limit) {
        (_, None) => true,
        (Side::Buy, Some(limit)) => maker_price <= limit,
        (Side::Sell, Some(limit)) => maker_price >= limit,
    }
}

fn summarize((price, queue): (&Price, &VecDeque<RestingOrder>)) -> Level {
    Level {
        price: *price,
        quantity: queue
            .iter()
            .fold(Quantity::ZERO, |sum, order| sum + order.remaining),
        orders: queue.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: AccountId = AccountId::new(1);
    const BOB: AccountId = AccountId::new(2);

    fn limit(cents: u64) -> OrderKind {
        OrderKind::Limit {
            price: Price::from_cents(cents),
        }
    }

    fn qty(contracts: u64) -> Quantity {
        Quantity::new(contracts)
    }

    /// Submits an order that is expected to be accepted.
    fn place(
        book: &mut OrderBook,
        id: u64,
        account: AccountId,
        side: Side,
        kind: OrderKind,
        contracts: u64,
    ) -> MatchResult {
        book.submit(OrderId::new(id), account, side, kind, qty(contracts))
            .unwrap()
    }

    #[test]
    fn new_book_is_empty() {
        let book = OrderBook::new();
        assert!(book.is_empty());
        assert_eq!(book.len(), 0);
        assert_eq!(book.best_bid(), None);
        assert_eq!(book.best_ask(), None);
        assert_eq!(book.depth(5), BookDepth::default());
    }

    #[test]
    fn limit_order_rests_when_nothing_crosses() {
        let mut book = OrderBook::new();
        let result = place(&mut book, 1, ALICE, Side::Buy, limit(100), 5);
        assert!(result.fills.is_empty());
        assert_eq!(result.rested, qty(5));
        assert_eq!(book.best_bid(), Some(Price::from_cents(100)));
        assert_eq!(book.best_ask(), None);
    }

    #[test]
    fn non_crossing_orders_do_not_trade() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Buy, limit(100), 5);
        let result = place(&mut book, 2, BOB, Side::Sell, limit(101), 5);
        assert!(result.fills.is_empty());
        assert_eq!(book.len(), 2);
    }

    #[test]
    fn depth_orders_bids_down_and_asks_up() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Buy, limit(90), 1);
        place(&mut book, 2, ALICE, Side::Buy, limit(95), 2);
        place(&mut book, 3, BOB, Side::Sell, limit(105), 3);
        place(&mut book, 4, BOB, Side::Sell, limit(101), 4);
        let depth = book.depth(10);
        let bids: Vec<u64> = depth.bids.iter().map(|l| l.price.cents()).collect();
        let asks: Vec<u64> = depth.asks.iter().map(|l| l.price.cents()).collect();
        assert_eq!(bids, vec![95, 90]);
        assert_eq!(asks, vec![101, 105]);
    }

    #[test]
    fn invalid_orders_are_rejected() {
        let mut book = OrderBook::new();
        let id = OrderId::new(1);
        assert_eq!(
            book.submit(id, ALICE, Side::Buy, limit(100), qty(0)),
            Err(BookError::ZeroQuantity)
        );
        assert_eq!(
            book.submit(id, ALICE, Side::Buy, limit(0), qty(1)),
            Err(BookError::ZeroPrice)
        );
        place(&mut book, 1, ALICE, Side::Buy, limit(100), 1);
        assert_eq!(
            book.submit(id, ALICE, Side::Buy, limit(100), qty(1)),
            Err(BookError::DuplicateOrder(id))
        );
    }

    #[test]
    fn book_survives_a_json_round_trip() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Buy, limit(90), 1);
        place(&mut book, 2, BOB, Side::Sell, limit(110), 2);
        let json = serde_json::to_string(&book).unwrap();
        let restored: OrderBook = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, book);
    }

    #[test]
    fn trade_happens_at_the_maker_price() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(100), 5);
        // Bob is willing to pay 120 but only pays the resting price of 100.
        let result = place(&mut book, 2, BOB, Side::Buy, limit(120), 5);
        assert_eq!(result.fills.len(), 1);
        assert_eq!(result.fills[0].price, Price::from_cents(100));
        assert_eq!(result.fills[0].maker_account, ALICE);
        assert!(book.is_empty());
    }

    #[test]
    fn better_price_is_matched_first() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(105), 1);
        place(&mut book, 2, ALICE, Side::Sell, limit(100), 1);
        let result = place(&mut book, 3, BOB, Side::Buy, limit(110), 2);
        let prices: Vec<u64> = result.fills.iter().map(|f| f.price.cents()).collect();
        assert_eq!(prices, vec![100, 105]);
    }

    #[test]
    fn same_price_is_matched_in_arrival_order() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(100), 1);
        place(&mut book, 2, BOB, Side::Sell, limit(100), 1);
        let result = place(&mut book, 3, BOB, Side::Buy, limit(100), 1);
        assert_eq!(result.fills[0].maker_order, OrderId::new(1));
        // The later order at the same price is still waiting.
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn partial_fill_leaves_the_rest_in_the_book() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(100), 10);
        let result = place(&mut book, 2, BOB, Side::Buy, limit(100), 4);
        assert_eq!(result.filled(), qty(4));
        assert_eq!(result.fills[0].maker_remaining, qty(6));
        assert_eq!(book.depth(1).asks[0].quantity, qty(6));
    }

    #[test]
    fn taker_remainder_rests_after_sweeping() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(100), 3);
        let result = place(&mut book, 2, BOB, Side::Buy, limit(100), 5);
        assert_eq!(result.filled(), qty(3));
        assert_eq!(result.rested, qty(2));
        assert_eq!(book.best_bid(), Some(Price::from_cents(100)));
        assert_eq!(book.best_ask(), None);
    }

    #[test]
    fn market_order_sweeps_levels_and_never_rests() {
        let mut book = OrderBook::new();
        place(&mut book, 1, ALICE, Side::Sell, limit(100), 2);
        place(&mut book, 2, ALICE, Side::Sell, limit(110), 2);
        let result = place(&mut book, 3, BOB, Side::Buy, OrderKind::Market, 10);
        assert_eq!(result.filled(), qty(4));
        assert_eq!(result.unfilled, qty(6));
        assert_eq!(result.rested, Quantity::ZERO);
        assert!(book.is_empty());
    }

    #[test]
    fn market_order_on_empty_book_fills_nothing() {
        let mut book = OrderBook::new();
        let result = place(&mut book, 1, BOB, Side::Sell, OrderKind::Market, 3);
        assert!(result.fills.is_empty());
        assert_eq!(result.unfilled, qty(3));
        assert!(book.is_empty());
    }
}
