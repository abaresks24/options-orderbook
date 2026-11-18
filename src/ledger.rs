//! Cash, underlying and option positions for every account.
//!
//! The ledger moves assets; it does not decide whether an order is allowed.
//! The exchange checks collateral before an order reaches the book. Still,
//! the ledger never lets a balance go below zero, and every update is
//! computed with checked arithmetic first and written only if all of it
//! succeeds: a failed operation never leaves the ledger half-updated.

use crate::types::{AccountId, Cash, Position, Price, Quantity, QuantityTooLarge, SeriesId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// Failures of the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LedgerError {
    #[error("account {0} does not exist")]
    UnknownAccount(AccountId),
    #[error("account {0} does not have enough cash or underlying")]
    InsufficientFunds(AccountId),
    #[error("amount is too large to be represented")]
    Overflow,
}

/// Lets `?` turn a failed quantity conversion into a ledger error.
impl From<QuantityTooLarge> for LedgerError {
    fn from(_: QuantityTooLarge) -> Self {
        Self::Overflow
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub cash: Cash,
    /// Units of the underlying asset. One contract is on one unit, so the
    /// same type counts contracts and units.
    pub underlying: Quantity,
    /// Open positions only: a flat position is removed from the map.
    pub positions: BTreeMap<SeriesId, Position>,
}

impl Account {
    pub fn position(&self, series: SeriesId) -> Position {
        match self.positions.get(&series) {
            Some(position) => *position,
            None => Position::FLAT,
        }
    }

    fn set_position(&mut self, series: SeriesId, position: Position) {
        if position.is_flat() {
            self.positions.remove(&series);
        } else {
            self.positions.insert(series, position);
        }
    }
}

/// The balances of one account after an operation, computed but not yet
/// written.
struct Balances {
    cash: Cash,
    underlying: Quantity,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    accounts: BTreeMap<AccountId, Account>,
}

impl Ledger {
    pub fn open(&mut self, id: AccountId, cash: Cash, underlying: Quantity) {
        let account = Account {
            cash,
            underlying,
            positions: BTreeMap::new(),
        };
        self.accounts.insert(id, account);
    }

    pub fn contains(&self, id: AccountId) -> bool {
        self.accounts.contains_key(&id)
    }

    pub fn account(&self, id: AccountId) -> Result<&Account, LedgerError> {
        self.accounts
            .get(&id)
            .ok_or(LedgerError::UnknownAccount(id))
    }

    /// Adds cash and underlying to an account.
    pub fn deposit(
        &mut self,
        id: AccountId,
        cash: Cash,
        underlying: Quantity,
    ) -> Result<(), LedgerError> {
        let after = self.balances_after(id, cash, underlying, Quantity::ZERO)?;
        self.write_balances(id, after);
        Ok(())
    }

    /// Books a trade: the buyer pays the premium and goes long, the seller
    /// receives it and goes short.
    pub fn apply_trade(
        &mut self,
        buyer: AccountId,
        seller: AccountId,
        series: SeriesId,
        price: Price,
        quantity: Quantity,
    ) -> Result<(), LedgerError> {
        if buyer == seller {
            // Trading with yourself moves nothing, but the account must exist.
            return self.account(buyer).map(|_| ());
        }
        let premium = Cash::notional(price, quantity).ok_or(LedgerError::Overflow)?;
        let paid = premium.checked_neg().ok_or(LedgerError::Overflow)?;
        let long = Position::try_from(quantity)?;
        let short = long.checked_neg().ok_or(LedgerError::Overflow)?;

        // Compute both sides before writing either.
        let nothing = Quantity::ZERO;
        let buyer_balances = self.balances_after(buyer, paid, nothing, nothing)?;
        let buyer_position = self.position_after(buyer, series, long)?;
        let seller_balances = self.balances_after(seller, premium, nothing, nothing)?;
        let seller_position = self.position_after(seller, series, short)?;

        self.write_balances(buyer, buyer_balances);
        self.write_position(buyer, series, buyer_position);
        self.write_balances(seller, seller_balances);
        self.write_position(seller, series, seller_position);
        Ok(())
    }

    /// The balances of `id` after a change, without writing them. Fails if
    /// the account would end up with negative cash or underlying.
    fn balances_after(
        &self,
        id: AccountId,
        cash_change: Cash,
        received: Quantity,
        delivered: Quantity,
    ) -> Result<Balances, LedgerError> {
        let account = self.account(id)?;
        let cash = account
            .cash
            .checked_add(cash_change)
            .ok_or(LedgerError::Overflow)?;
        if cash < Cash::ZERO {
            return Err(LedgerError::InsufficientFunds(id));
        }
        let units = account
            .underlying
            .contracts()
            .checked_add(received.contracts())
            .ok_or(LedgerError::Overflow)?;
        let Some(units) = units.checked_sub(delivered.contracts()) else {
            return Err(LedgerError::InsufficientFunds(id));
        };
        Ok(Balances {
            cash,
            underlying: Quantity::new(units),
        })
    }

    fn position_after(
        &self,
        id: AccountId,
        series: SeriesId,
        change: Position,
    ) -> Result<Position, LedgerError> {
        self.account(id)?
            .position(series)
            .checked_add(change)
            .ok_or(LedgerError::Overflow)
    }

    fn write_balances(&mut self, id: AccountId, balances: Balances) {
        if let Some(account) = self.accounts.get_mut(&id) {
            account.cash = balances.cash;
            account.underlying = balances.underlying;
        }
    }

    fn write_position(&mut self, id: AccountId, series: SeriesId, position: Position) {
        if let Some(account) = self.accounts.get_mut(&id) {
            account.set_position(series, position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUYER: AccountId = AccountId::new(1);
    const SELLER: AccountId = AccountId::new(2);
    const SERIES: SeriesId = SeriesId::new(7);
    /// Two accounts with 1,000.00 in cash and 10 units of underlying each.
    fn ledger() -> Ledger {
        let mut ledger = Ledger::default();
        ledger.open(BUYER, Cash::from_cents(100_000), Quantity::new(10));
        ledger.open(SELLER, Cash::from_cents(100_000), Quantity::new(10));
        ledger
    }

    fn trade(ledger: &mut Ledger, cents: u64, contracts: u64) -> Result<(), LedgerError> {
        ledger.apply_trade(
            BUYER,
            SELLER,
            SERIES,
            Price::from_cents(cents),
            Quantity::new(contracts),
        )
    }

    fn balances(ledger: &Ledger, id: AccountId) -> (i64, u64) {
        let account = ledger.account(id).unwrap();
        (account.cash.cents(), account.underlying.contracts())
    }

    #[test]
    fn trade_moves_premium_and_opens_positions() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        let buyer = ledger.account(BUYER).unwrap();
        let seller = ledger.account(SELLER).unwrap();
        assert_eq!(buyer.cash, Cash::from_cents(99_000));
        assert_eq!(seller.cash, Cash::from_cents(101_000));
        assert_eq!(buyer.position(SERIES), Position::new(4));
        assert_eq!(seller.position(SERIES), Position::new(-4));
        // A trade only moves the premium: the underlying stays where it is.
        assert_eq!(buyer.underlying, Quantity::new(10));
    }

    #[test]
    fn closing_a_position_removes_it() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        // The roles swap: the first buyer sells everything back.
        ledger
            .apply_trade(
                SELLER,
                BUYER,
                SERIES,
                Price::from_cents(300),
                Quantity::new(4),
            )
            .unwrap();
        assert!(ledger.account(BUYER).unwrap().positions.is_empty());
        assert!(ledger.account(SELLER).unwrap().positions.is_empty());
    }

    #[test]
    fn trade_with_unknown_account_changes_nothing() {
        let mut ledger = ledger();
        let before = ledger.clone();
        let ghost = AccountId::new(99);
        let result = ledger.apply_trade(
            BUYER,
            ghost,
            SERIES,
            Price::from_cents(100),
            Quantity::new(1),
        );
        assert_eq!(result, Err(LedgerError::UnknownAccount(ghost)));
        assert_eq!(ledger, before);
    }

    #[test]
    fn buyer_cannot_pay_more_than_they_have() {
        let mut ledger = ledger();
        let before = ledger.clone();
        // 11 contracts at 100.00 cost 1,100.00: more than the buyer's cash.
        assert_eq!(
            trade(&mut ledger, 10_000, 11),
            Err(LedgerError::InsufficientFunds(BUYER))
        );
        assert_eq!(ledger, before);
    }

    #[test]
    fn self_trade_is_a_no_op() {
        let mut ledger = ledger();
        let before = ledger.clone();
        ledger
            .apply_trade(
                BUYER,
                BUYER,
                SERIES,
                Price::from_cents(100),
                Quantity::new(1),
            )
            .unwrap();
        assert_eq!(ledger, before);
    }

    #[test]
    fn deposit_adds_cash_and_underlying() {
        let mut ledger = ledger();
        ledger
            .deposit(BUYER, Cash::from_cents(500), Quantity::new(3))
            .unwrap();
        assert_eq!(balances(&ledger, BUYER), (100_500, 13));
        let ghost = AccountId::new(99);
        assert_eq!(
            ledger.deposit(ghost, Cash::from_cents(500), Quantity::ZERO),
            Err(LedgerError::UnknownAccount(ghost))
        );
    }
}
