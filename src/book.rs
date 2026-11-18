//! A limit order book for one option series, with price-time priority.
//!
//! Each side is a `BTreeMap` from price to a FIFO queue of orders. The map
//! keeps price levels sorted, so the best price is the first (asks) or last
//! (bids) entry; the queue keeps orders at the same price in arrival order.

use crate::types::{AccountId, OrderId, Price, Quantity, Side};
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
    #[test]
    fn new_book_is_empty() {
        let book = OrderBook::new();
        assert!(book.is_empty());
        assert_eq!(book.len(), 0);
        assert_eq!(book.best_bid(), None);
        assert_eq!(book.best_ask(), None);
        assert_eq!(book.depth(5), BookDepth::default());
    }
}
