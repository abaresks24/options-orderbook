//! The matching engine thread: the single owner of the [`Exchange`].
//!
//! Matching is sequential by nature (orders must be processed one at a time,
//! in arrival order) and never waits on I/O, so it runs on one dedicated OS
//! thread. The rest of the program does not share the exchange behind a
//! lock: it sends a [`Command`] over a channel, and each command carries its
//! own channel for the answer. Because only this thread ever touches the
//! exchange, there is no `Mutex` and no possible data race.

use crate::book::BookDepth;
use crate::exchange::{
    AccountView, CancelReceipt, Exchange, ExchangeError, OrderReceipt, QuoteUpdate, SeriesInfo,
    SettlementReport,
};
use crate::types::{
    AccountId, Cash, OptionSeries, OrderDraft, OrderId, Price, Quantity, SeriesDraft, SeriesId,
    Timestamp, Trade,
};
use std::thread::{self, JoinHandle};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

/// Why a request to the engine failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineError {
    /// The engine thread is gone, so no command can be served any more.
    #[error("the matching engine has stopped")]
    Stopped,
    /// The engine is fine; the exchange refused the request.
    #[error(transparent)]
    Exchange(#[from] ExchangeError),
}

/// Where the engine sends the answer to one command.
type Reply<T> = oneshot::Sender<T>;

type ExchangeResult<T> = Result<T, ExchangeError>;

/// Everything that can be asked of the engine. Each variant carries its
/// inputs and the channel on which the answer is expected.
enum Command {
    OpenAccount {
        cash: Cash,
        underlying: Quantity,
        reply: Reply<ExchangeResult<AccountId>>,
    },
    Deposit {
        account: AccountId,
        cash: Cash,
        underlying: Quantity,
        reply: Reply<ExchangeResult<AccountView>>,
    },
    GetAccount {
        account: AccountId,
        reply: Reply<ExchangeResult<AccountView>>,
    },
    CreateSeries {
        draft: SeriesDraft,
        now: Timestamp,
        reply: Reply<ExchangeResult<OptionSeries>>,
    },
    ListSeries {
        reply: Reply<Vec<SeriesInfo>>,
    },
    TradableSeries {
        now: Timestamp,
        reply: Reply<Vec<OptionSeries>>,
    },
    SeriesBook {
        series: SeriesId,
        max_levels: usize,
        reply: Reply<ExchangeResult<(SeriesInfo, BookDepth)>>,
    },
    PlaceOrder {
        draft: OrderDraft,
        now: Timestamp,
        reply: Reply<ExchangeResult<OrderReceipt>>,
    },
    CancelOrder {
        order: OrderId,
        reply: Reply<ExchangeResult<CancelReceipt>>,
    },
    ReplaceQuotes {
        update: QuoteUpdate,
        now: Timestamp,
        reply: Reply<ExchangeResult<Vec<OrderId>>>,
    },
    SettleExpired {
        settlement_price: Price,
        now: Timestamp,
        reply: Reply<Vec<ExchangeResult<SettlementReport>>>,
    },
    Trades {
        reply: Reply<Vec<Trade>>,
    },
    Snapshot {
        reply: Reply<Exchange>,
    },
}

/// How many commands may wait in the channel. When it is full, senders wait
/// for room instead of piling up requests without limit (backpressure).
const QUEUE_CAPACITY: usize = 1024;

/// Moves `exchange` into a new thread and returns the handle to talk to it.
/// The thread exits once every handle has been dropped.
pub fn spawn(exchange: Exchange) -> (EngineHandle, JoinHandle<()>) {
    let (commands, inbox) = mpsc::channel(QUEUE_CAPACITY);
    let thread = thread::spawn(move || run(exchange, inbox));
    (EngineHandle { commands }, thread)
}

/// The engine loop: take the next command, apply it, answer, repeat.
/// `blocking_recv` returns `None` when no sender is left, which ends the loop.
fn run(mut exchange: Exchange, mut inbox: mpsc::Receiver<Command>) {
    while let Some(command) = inbox.blocking_recv() {
        handle(&mut exchange, command);
    }
}

fn handle(exchange: &mut Exchange, command: Command) {
    match command {
        Command::OpenAccount {
            cash,
            underlying,
            reply,
        } => respond(reply, exchange.open_account(cash, underlying)),
        Command::Deposit {
            account,
            cash,
            underlying,
            reply,
        } => {
            let result = exchange
                .deposit(account, cash, underlying)
                .and_then(|()| exchange.account_view(account));
            respond(reply, result);
        }
        Command::GetAccount { account, reply } => {
            respond(reply, exchange.account_view(account));
        }
        Command::CreateSeries { draft, now, reply } => {
            respond(reply, exchange.create_series(draft, now));
        }
        Command::ListSeries { reply } => respond(reply, exchange.list_series()),
        Command::TradableSeries { now, reply } => respond(reply, exchange.tradable_series(now)),
        Command::SeriesBook {
            series,
            max_levels,
            reply,
        } => respond(reply, exchange.series_book(series, max_levels)),
        Command::PlaceOrder { draft, now, reply } => {
            respond(reply, exchange.place_order(draft, now));
        }
        Command::CancelOrder { order, reply } => respond(reply, exchange.cancel_order(order)),
        Command::ReplaceQuotes { update, now, reply } => {
            respond(reply, exchange.replace_quotes(update, now));
        }
        Command::SettleExpired {
            settlement_price,
            now,
            reply,
        } => respond(reply, exchange.settle_expired(settlement_price, now)),
        Command::Trades { reply } => respond(reply, exchange.trades().to_vec()),
        Command::Snapshot { reply } => respond(reply, exchange.clone()),
    }
}

/// Sends an answer back. Sending fails only if the caller stopped waiting
/// (its request was cancelled); then nobody needs the answer.
fn respond<T>(reply: Reply<T>, answer: T) {
    let _ = reply.send(answer);
}

/// The client side of the engine: a cheap, cloneable handle that async tasks
/// use to send commands. It hides the channels behind ordinary methods.
#[derive(Clone)]
pub struct EngineHandle {
    commands: mpsc::Sender<Command>,
}

impl EngineHandle {
    /// Sends one command and waits for its answer.
    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, EngineError> {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(command(reply)).await.is_err() {
            return Err(EngineError::Stopped);
        }
        match answer.await {
            Ok(answer) => Ok(answer),
            Err(_) => Err(EngineError::Stopped),
        }
    }

    /// Like [`Self::request`], for commands the exchange itself may refuse.
    async fn ask<T>(
        &self,
        command: impl FnOnce(Reply<ExchangeResult<T>>) -> Command,
    ) -> Result<T, EngineError> {
        let answer = self.request(command).await?;
        Ok(answer?)
    }

    pub async fn open_account(
        &self,
        cash: Cash,
        underlying: Quantity,
    ) -> Result<AccountId, EngineError> {
        self.ask(|reply| Command::OpenAccount {
            cash,
            underlying,
            reply,
        })
        .await
    }

    /// Adds cash and underlying to an account and returns it afterwards.
    pub async fn deposit(
        &self,
        account: AccountId,
        cash: Cash,
        underlying: Quantity,
    ) -> Result<AccountView, EngineError> {
        self.ask(|reply| Command::Deposit {
            account,
            cash,
            underlying,
            reply,
        })
        .await
    }

    /// What an account holds and how much of it is locked as collateral.
    pub async fn account(&self, account: AccountId) -> Result<AccountView, EngineError> {
        self.ask(|reply| Command::GetAccount { account, reply })
            .await
    }

    pub async fn create_series(
        &self,
        draft: SeriesDraft,
        now: Timestamp,
    ) -> Result<OptionSeries, EngineError> {
        self.ask(|reply| Command::CreateSeries { draft, now, reply })
            .await
    }

    pub async fn list_series(&self) -> Result<Vec<SeriesInfo>, EngineError> {
        self.request(|reply| Command::ListSeries { reply }).await
    }

    pub async fn tradable_series(&self, now: Timestamp) -> Result<Vec<OptionSeries>, EngineError> {
        self.request(|reply| Command::TradableSeries { now, reply })
            .await
    }

    pub async fn series_book(
        &self,
        series: SeriesId,
        max_levels: usize,
    ) -> Result<(SeriesInfo, BookDepth), EngineError> {
        self.ask(|reply| Command::SeriesBook {
            series,
            max_levels,
            reply,
        })
        .await
    }

    pub async fn place_order(
        &self,
        draft: OrderDraft,
        now: Timestamp,
    ) -> Result<OrderReceipt, EngineError> {
        self.ask(|reply| Command::PlaceOrder { draft, now, reply })
            .await
    }

    pub async fn cancel_order(&self, order: OrderId) -> Result<CancelReceipt, EngineError> {
        self.ask(|reply| Command::CancelOrder { order, reply })
            .await
    }

    pub async fn replace_quotes(
        &self,
        update: QuoteUpdate,
        now: Timestamp,
    ) -> Result<Vec<OrderId>, EngineError> {
        self.ask(|reply| Command::ReplaceQuotes { update, now, reply })
            .await
    }

    /// Settles every series that is past its expiry. One result per series.
    pub async fn settle_expired(
        &self,
        settlement_price: Price,
        now: Timestamp,
    ) -> Result<Vec<Result<SettlementReport, ExchangeError>>, EngineError> {
        self.request(|reply| Command::SettleExpired {
            settlement_price,
            now,
            reply,
        })
        .await
    }

    pub async fn trades(&self) -> Result<Vec<Trade>, EngineError> {
        self.request(|reply| Command::Trades { reply }).await
    }

    /// A copy of the whole exchange, taken between two commands so it is
    /// always consistent.
    pub async fn snapshot(&self) -> Result<Exchange, EngineError> {
        self.request(|reply| Command::Snapshot { reply }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::LedgerError;

    #[tokio::test]
    async fn commands_are_answered_in_order() {
        let (engine, thread) = spawn(Exchange::new());
        let first = engine
            .open_account(Cash::from_cents(100), Quantity::ZERO)
            .await
            .unwrap();
        let second = engine
            .open_account(Cash::from_cents(100), Quantity::ZERO)
            .await
            .unwrap();
        assert_eq!(second.raw(), first.raw() + 1);

        let account = engine.account(second).await.unwrap();
        assert_eq!(account.cash, Cash::from_cents(100));

        // Dropping the last handle closes the channel and stops the thread.
        drop(engine);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn refusals_of_the_exchange_come_back_as_errors() {
        let (engine, _thread) = spawn(Exchange::new());
        let ghost = AccountId::new(42);
        let unknown = ExchangeError::Ledger(LedgerError::UnknownAccount(ghost));
        assert_eq!(
            engine.account(ghost).await,
            Err(EngineError::Exchange(unknown))
        );
    }

    #[tokio::test]
    async fn concurrent_callers_never_lose_an_update() {
        let (engine, _thread) = spawn(Exchange::new());
        let account = engine
            .open_account(Cash::ZERO, Quantity::ZERO)
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for _ in 0..100 {
            let engine = engine.clone();
            tasks.push(tokio::spawn(async move {
                engine
                    .deposit(account, Cash::from_cents(1), Quantity::ZERO)
                    .await
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }

        let account = engine.account(account).await.unwrap();
        assert_eq!(account.cash, Cash::from_cents(100));
    }

    #[tokio::test]
    async fn snapshot_copies_the_whole_exchange() {
        let mut exchange = Exchange::new();
        exchange
            .open_account(Cash::from_cents(5), Quantity::new(1))
            .unwrap();
        let (engine, _thread) = spawn(exchange.clone());
        assert_eq!(engine.snapshot().await.unwrap(), exchange);
    }

    #[tokio::test]
    async fn a_stopped_engine_reports_it() {
        let (commands, inbox) = mpsc::channel(1);
        drop(inbox);
        let engine = EngineHandle { commands };
        assert_eq!(engine.list_series().await, Err(EngineError::Stopped));
    }
}
