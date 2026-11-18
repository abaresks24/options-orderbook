//! Cash, underlying and option positions for every account.
//!
//! The ledger moves assets; it does not decide whether an order is allowed.
//! The exchange checks collateral before an order reaches the book. Still,
//! the ledger never lets a balance go below zero, and every update is
//! computed with checked arithmetic first and written only if all of it
//! succeeds: a failed operation never leaves the ledger half-updated.

use crate::types::{
    AccountId, Cash, OptionKind, Position, Price, Quantity, QuantityTooLarge, SeriesId,
};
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

/// What one account paid, received and delivered when a series settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settlement {
    pub account: AccountId,
    pub position: Position,
    /// Positive when the strike was received, negative when it was paid.
    pub cash_flow: Cash,
    pub underlying_received: Quantity,
    pub underlying_delivered: Quantity,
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

    /// Closes every position in a series at its expiry.
    ///
    /// If the option is `exercised`, each contract becomes an exchange of one
    /// unit of the underlying against the strike:
    ///
    /// | position   | pays         | receives     |
    /// |------------|--------------|--------------|
    /// | long call  | the strike   | 1 underlying |
    /// | short call | 1 underlying | the strike   |
    /// | long put   | 1 underlying | the strike   |
    /// | short put  | the strike   | 1 underlying |
    ///
    /// If it is not exercised, nothing moves: everyone keeps what they had.
    pub fn settle_series(
        &mut self,
        series: SeriesId,
        kind: OptionKind,
        strike: Price,
        exercised: bool,
    ) -> Result<Vec<Settlement>, LedgerError> {
        let mut settlements = Vec::new();
        let mut updates = Vec::new();
        for (id, account) in &self.accounts {
            let position = account.position(series);
            if position.is_flat() {
                continue;
            }
            let mut settlement = Settlement {
                account: *id,
                position,
                cash_flow: Cash::ZERO,
                underlying_received: Quantity::ZERO,
                underlying_delivered: Quantity::ZERO,
            };
            if exercised {
                let contracts = Quantity::new(position.contracts().unsigned_abs());
                let strikes = Cash::notional(strike, contracts).ok_or(LedgerError::Overflow)?;
                // A long call and a short put buy the underlying at the
                // strike; a short call and a long put sell it.
                let is_long = position > Position::FLAT;
                let buys_underlying = (kind == OptionKind::Call) == is_long;
                if buys_underlying {
                    settlement.cash_flow = strikes.checked_neg().ok_or(LedgerError::Overflow)?;
                    settlement.underlying_received = contracts;
                } else {
                    settlement.cash_flow = strikes;
                    settlement.underlying_delivered = contracts;
                }
            }
            let after = self.balances_after(
                *id,
                settlement.cash_flow,
                settlement.underlying_received,
                settlement.underlying_delivered,
            )?;
            settlements.push(settlement);
            updates.push((*id, after));
        }
        // Every flow was computed without error: now write them all.
        for (id, after) in updates {
            self.write_balances(id, after);
            self.write_position(id, series, Position::FLAT);
        }
        Ok(settlements)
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
    /// Strike of the test series: 100.00.
    const STRIKE: Price = Price::from_cents(10_000);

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

    #[test]
    fn exercised_call_swaps_the_underlying_for_the_strike() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        let settlements = ledger
            .settle_series(SERIES, OptionKind::Call, STRIKE, true)
            .unwrap();
        assert_eq!(settlements.len(), 2);

        // Buyer: 1,000.00 - 10.00 premium - 4 * 100.00 strike, and 4 more units.
        assert_eq!(balances(&ledger, BUYER), (59_000, 14));
        // Seller: 1,000.00 + 10.00 premium + 4 * 100.00 strike, and 4 units less.
        assert_eq!(balances(&ledger, SELLER), (141_000, 6));
        assert!(ledger.account(BUYER).unwrap().positions.is_empty());
        assert!(ledger.account(SELLER).unwrap().positions.is_empty());
    }

    #[test]
    fn exercised_put_swaps_the_other_way() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        ledger
            .settle_series(SERIES, OptionKind::Put, STRIKE, true)
            .unwrap();
        // The put buyer delivers the underlying and receives the strike.
        assert_eq!(balances(&ledger, BUYER), (139_000, 6));
        assert_eq!(balances(&ledger, SELLER), (61_000, 14));
    }

    #[test]
    fn settlement_creates_and_destroys_nothing() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        let settlements = ledger
            .settle_series(SERIES, OptionKind::Call, STRIKE, true)
            .unwrap();
        let cash: i64 = settlements.iter().map(|s| s.cash_flow.cents()).sum();
        let received: u64 = settlements
            .iter()
            .map(|s| s.underlying_received.contracts())
            .sum();
        let delivered: u64 = settlements
            .iter()
            .map(|s| s.underlying_delivered.contracts())
            .sum();
        assert_eq!(cash, 0);
        assert_eq!(received, delivered);
    }

    #[test]
    fn unexercised_option_only_closes_positions() {
        let mut ledger = ledger();
        trade(&mut ledger, 250, 4).unwrap();
        ledger
            .settle_series(SERIES, OptionKind::Call, STRIKE, false)
            .unwrap();
        // Only the premium changed hands.
        assert_eq!(balances(&ledger, BUYER), (99_000, 10));
        assert_eq!(balances(&ledger, SELLER), (101_000, 10));
        assert!(ledger.account(SELLER).unwrap().positions.is_empty());
    }

    #[test]
    fn settlement_fails_whole_if_one_account_cannot_deliver() {
        let mut ledger = ledger();
        // 11 contracts: the seller only has 10 units to deliver.
        trade(&mut ledger, 1, 11).unwrap();
        let before = ledger.clone();
        assert_eq!(
            ledger.settle_series(SERIES, OptionKind::Call, Price::from_cents(100), true),
            Err(LedgerError::InsufficientFunds(SELLER))
        );
        assert_eq!(ledger, before);
    }
}
