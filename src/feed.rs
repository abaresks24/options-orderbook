//! Where the underlying price comes from, and where the latest one is kept.
//!
//! Fetching a price is network I/O: the task spends its time waiting, which
//! is exactly what async is for.

use crate::types::Price;
use std::sync::{Arc, RwLock};

/// The latest known underlying price, shared between tasks.
///
/// One task writes it and many read it, and readers only ever want the most
/// recent value: an `Arc<RwLock<_>>` fits. `Arc` lets every task hold the
/// same value, `RwLock` lets any number of them read at the same time.
/// Cloning a `Spot` clones the `Arc`, not the price: all clones see the same
/// value.
#[derive(Debug, Clone, Default)]
pub struct Spot {
    latest: Arc<RwLock<Option<Price>>>,
}

impl Spot {
    pub fn new() -> Self {
        Self::default()
    }

    /// The latest price, or `None` until the first fetch succeeds.
    pub fn get(&self) -> Option<Price> {
        // A lock is "poisoned" when a thread panicked while holding it. The
        // value is a plain `Copy` price, never half-written, so it is still
        // safe to read.
        match self.latest.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn set(&self, price: Price) {
        match self.latest.write() {
            Ok(mut guard) => *guard = Some(price),
            Err(poisoned) => *poisoned.into_inner() = Some(price),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_starts_empty_and_is_shared_between_clones() {
        let spot = Spot::new();
        let reader = spot.clone();
        assert_eq!(reader.get(), None);
        spot.set(Price::from_cents(123));
        assert_eq!(reader.get(), Some(Price::from_cents(123)));
    }

    #[test]
    fn spot_can_be_written_from_another_thread() {
        let spot = Spot::new();
        let writer = spot.clone();
        std::thread::spawn(move || writer.set(Price::from_cents(7)))
            .join()
            .unwrap();
        assert_eq!(spot.get(), Some(Price::from_cents(7)));
    }
}
