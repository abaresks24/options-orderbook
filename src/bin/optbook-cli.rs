//! `optbook-cli`: a terminal client for the optbook API.
//!
//! It turns a command line into one HTTP request, using the same types as
//! the server for the JSON in both directions. `watch` keeps the order book
//! of a series on screen and refreshes it every second. Started without a
//! command, the client runs the same commands in an interactive shell.

use optbook::api::{AccountResponse, DepositRequest, ErrorBody, OpenAccountRequest, SpotResponse};
use optbook::book::BookDepth;
use optbook::exchange::{CancelReceipt, OrderReceipt, SeriesInfo, SeriesStatus};
use optbook::types::{
    AccountId, Cash, OptionKind, OptionSeries, OrderDraft, OrderId, OrderKind, Price, Quantity,
    SeriesDraft, SeriesId, Side, Timestamp, Trade,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::Write;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

const USAGE: &str = "\
usage: optbook-cli [command]

  (no command)                                interactive shell, same commands
  spot                                         latest underlying price
  series                                       every series and its status
  list <call|put> <strike> <seconds>           list a series expiring in <seconds>
  open <cash> [underlying]                     open an account
  deposit <account> <cash> [underlying]        add funds to an account
  account <account>                            balances, locked collateral, positions
  book <series>                                the order book, once
  watch <series>                               the order book, live (Ctrl-C to stop)
  order <alias: trade> [account]               place an order step by step, guided by questions
  buy <account> <series> <quantity> [price]    limit order, or market order without a price
  sell <account> <series> <quantity> [price]
  cancel <order>                               cancel a resting order
  trades <alias: history>                      every trade so far

In the interactive shell, `watch` redraws until Enter is pressed, `help`
prints this list and `quit` leaves.

Prices and cash are in dollars (2150.50). The server address is read from
OPTBOOK_URL and defaults to http://127.0.0.1:3000.";

const DEFAULT_URL: &str = "http://127.0.0.1:3000";

#[derive(Debug, Error)]
enum CliError {
    #[error("{0}")]
    Usage(String),
    #[error("cannot reach the server: {0}")]
    Http(#[from] reqwest::Error),
    #[error("refused by the server: {0}")]
    Refused(String),
}

/// What the user asked for, once the arguments are understood.
#[derive(Debug, Clone, PartialEq)]
enum Command {
    Spot,
    Series,
    Trades,
    List {
        kind: OptionKind,
        strike: Price,
        expires_in: u64,
    },
    Open {
        cash: Cash,
        underlying: Quantity,
    },
    Deposit {
        account: AccountId,
        cash: Cash,
        underlying: Quantity,
    },
    Account(AccountId),
    Book(SeriesId),
    Watch(SeriesId),
    Shell,
    Order(OrderDraft),
    GuidedOrder(Option<AccountId>),
    Cancel(OrderId),
}

/// Parses one argument into any type that can be read from text.
fn parse<T: FromStr>(text: &str, what: &str) -> Result<T, CliError> {
    match text.parse() {
        Ok(value) => Ok(value),
        Err(_) => Err(CliError::Usage(format!("`{text}` is not a valid {what}"))),
    }
}

/// A dollar amount such as `2150.50`.
fn parse_price(text: &str) -> Result<Price, CliError> {
    let dollars: f64 = parse(text, "amount")?;
    match Price::from_dollars(dollars) {
        Some(price) => Ok(price),
        None => Err(CliError::Usage(format!("`{text}` is not a valid amount"))),
    }
}

fn parse_cash(text: &str) -> Result<Cash, CliError> {
    let cents = parse_price(text)?.cents();
    match i64::try_from(cents) {
        Ok(cents) => Ok(Cash::from_cents(cents)),
        Err(_) => Err(CliError::Usage(format!("`{text}` is too large"))),
    }
}

fn parse_quantity(text: &str) -> Result<Quantity, CliError> {
    Ok(Quantity::new(parse(text, "quantity")?))
}

fn parse_order(side: Side, args: &[&str]) -> Result<Command, CliError> {
    let (account, series, quantity, kind) = match args {
        [account, series, quantity] => (account, series, quantity, OrderKind::Market),
        [account, series, quantity, price] => {
            let price = parse_price(price)?;
            (account, series, quantity, OrderKind::Limit { price })
        }
        _ => {
            return Err(CliError::Usage(
                "expected: <account> <series> <quantity> [price]".into(),
            ))
        }
    };
    Ok(Command::Order(OrderDraft {
        account: AccountId::new(parse(account, "account")?),
        series: SeriesId::new(parse(series, "series")?),
        side,
        kind,
        quantity: parse_quantity(quantity)?,
    }))
}

/// Understands the arguments that follow the program name.
fn parse_command(args: &[&str]) -> Result<Command, CliError> {
    let series = |text: &str| Ok::<_, CliError>(SeriesId::new(parse(text, "series")?));
    let account = |text: &str| Ok::<_, CliError>(AccountId::new(parse(text, "account")?));
    match args {
        ["spot"] => Ok(Command::Spot),
        ["series"] => Ok(Command::Series),
        ["trades"] | ["history"] => Ok(Command::Trades),
        ["list", kind, strike, seconds] => Ok(Command::List {
            kind: match *kind {
                "call" => OptionKind::Call,
                "put" => OptionKind::Put,
                other => {
                    return Err(CliError::Usage(format!(
                        "`{other}` is neither `call` nor `put`"
                    )))
                }
            },
            strike: parse_price(strike)?,
            expires_in: parse(seconds, "number of seconds")?,
        }),
        ["open", cash] => Ok(Command::Open {
            cash: parse_cash(cash)?,
            underlying: Quantity::ZERO,
        }),
        ["open", cash, underlying] => Ok(Command::Open {
            cash: parse_cash(cash)?,
            underlying: parse_quantity(underlying)?,
        }),
        ["deposit", id, cash] => Ok(Command::Deposit {
            account: account(id)?,
            cash: parse_cash(cash)?,
            underlying: Quantity::ZERO,
        }),
        ["deposit", id, cash, underlying] => Ok(Command::Deposit {
            account: account(id)?,
            cash: parse_cash(cash)?,
            underlying: parse_quantity(underlying)?,
        }),
        ["account", id] => Ok(Command::Account(account(id)?)),
        ["book", id] => Ok(Command::Book(series(id)?)),
        ["watch", id] => Ok(Command::Watch(series(id)?)),
        ["order"] | ["trade"] => Ok(Command::GuidedOrder(None)),
        ["order", id] | ["trade", id] => Ok(Command::GuidedOrder(Some(account(id)?))),
        ["buy", rest @ ..] => parse_order(Side::Buy, rest),
        ["sell", rest @ ..] => parse_order(Side::Sell, rest),
        ["cancel", id] => Ok(Command::Cancel(OrderId::new(parse(id, "order")?))),
        [] | ["shell"] => Ok(Command::Shell),
        [other, ..] => Err(CliError::Usage(format!(
            "unknown command or wrong arguments: `{other}`"
        ))),
    }
}

/// A thin wrapper over HTTP: every call returns the decoded JSON answer, or
/// the server's error message.
struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    fn new(base: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base,
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, CliError> {
        let response = self.http.get(format!("{}{path}", self.base)).send().await?;
        decode(response).await
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, CliError> {
        let request = self.http.post(format!("{}{path}", self.base)).json(body);
        decode(request.send().await?).await
    }

    async fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, CliError> {
        let request = self.http.delete(format!("{}{path}", self.base));
        decode(request.send().await?).await
    }
}

/// A success carries the value; anything else carries `{"error": "..."}`.
async fn decode<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, CliError> {
    if response.status().is_success() {
        return Ok(response.json().await?);
    }
    let status = response.status();
    match response.json::<ErrorBody>().await {
        Ok(body) => Err(CliError::Refused(body.error)),
        Err(_) => Err(CliError::Refused(format!("HTTP {status}"))),
    }
}

/// Cents as dollars, e.g. `-1250` becomes `-12.50`.
fn money(cash: Cash) -> String {
    let cents = cash.cents();
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.unsigned_abs();
    format!("{sign}{}.{:02}", cents / 100, cents % 100)
}

fn describe_series(info: &SeriesInfo, now: Timestamp) -> String {
    let OptionSeries {
        id,
        kind,
        strike,
        expiry,
    } = info.spec;
    let kind = match kind {
        OptionKind::Call => "call",
        OptionKind::Put => "put",
    };
    let status = match info.status {
        SeriesStatus::Active if now < expiry => {
            format!("expires in {}s", expiry.secs() - now.secs())
        }
        SeriesStatus::Active => "expired, waiting for settlement".to_owned(),
        SeriesStatus::Settled {
            settlement_price,
            exercised: true,
        } => format!("exercised at {settlement_price}"),
        SeriesStatus::Settled {
            settlement_price, ..
        } => format!("expired worthless at {settlement_price}"),
    };
    format!("series {id}: {kind}, strike {strike}, {status}")
}

/// The two sides of the book next to each other, best prices on the first
/// row. When both sides are quoted, the mark (the mid-price of the best
/// bid and the best ask, rounded to the nearest cent) sits between them.
fn render_book(depth: &BookDepth) -> String {
    let mut out = String::from("        BIDS (buyers)    |    ASKS (sellers)\n");
    out += "     qty         price   |          price       qty\n";
    let rows = depth.bids.len().max(depth.asks.len());
    let mut mark = String::from("    |    ");
    if let (Some(bid), Some(ask)) = (depth.bids.first(), depth.asks.first()) {
        let cents = (bid.price.cents() + ask.price.cents()).div_ceil(2);
        let mid = Price::from_cents(cents).to_string();
        mark = format!("{mid:^9}");
    }
    for row in 0..rows {
        let bid = match depth.bids.get(row) {
            Some(level) => format!(
                "{:>8}  {:>12}",
                level.quantity.contracts(),
                level.price.to_string()
            ),
            None => " ".repeat(22),
        };
        let ask = match depth.asks.get(row) {
            Some(level) => format!(
                "{:>12}  {:>8}",
                level.price.to_string(),
                level.quantity.contracts()
            ),
            None => String::new(),
        };
        let separator = if row == 0 { mark.as_str() } else { "    |    " };
        out += &format!("{bid}{separator}{ask}\n");
    }
    if rows == 0 {
        out += "                (the book is empty)\n";
    }
    out
}

fn describe_trade(trade: &Trade) -> String {
    format!(
        "trade {}: series {}, {} @ {} (buyer {}, seller {})",
        trade.id,
        trade.series,
        trade.quantity.contracts(),
        trade.price,
        trade.buyer,
        trade.seller
    )
}

fn print_account(account: &AccountResponse) {
    println!("account {}", account.id);
    println!(
        "  cash        {:>14}   (locked {})",
        money(account.cash),
        money(account.locked_cash)
    );
    println!(
        "  underlying  {:>14}   (locked {})",
        account.underlying.contracts(),
        account.locked_underlying.contracts()
    );
    for (series, position) in &account.positions {
        println!("  series {series}: {:+} contracts", position.contracts());
    }
}

fn print_receipt(receipt: &OrderReceipt) {
    println!(
        "order {}: filled {}, resting {}, unfilled {}",
        receipt.order_id,
        receipt.filled.contracts(),
        receipt.resting.contracts(),
        receipt.unfilled.contracts()
    );
    for trade in &receipt.trades {
        println!("  {}", describe_trade(trade));
    }
}

/// One frame of the live view: series, spot, book and the latest trades.
async fn live_screen(client: &Client, series: SeriesId) -> Result<String, CliError> {
    let all: Vec<SeriesInfo> = client.get("/series").await?;
    let Some(info) = all.iter().find(|info| info.spec.id == series) else {
        return Err(CliError::Refused(format!("series {series} does not exist")));
    };
    let depth: BookDepth = client.get(&format!("/series/{series}/book")).await?;
    let trades: Vec<Trade> = client.get("/trades").await?;
    // No price yet is not a reason to stop watching.
    let spot = match client.get::<SpotResponse>("/spot").await {
        Ok(response) => response.spot.to_string(),
        Err(_) => "not available yet".to_owned(),
    };

    let mut screen = format!(
        "{}\nunderlying: {spot}\n\n{}\nlatest trades:\n",
        describe_series(info, Timestamp::now()),
        render_book(&depth)
    );
    let ours = trades.iter().filter(|trade| trade.series == series);
    for trade in ours.rev().take(5) {
        screen += &format!("  {}\n", describe_trade(trade));
    }
    Ok(screen)
}

/// Redraws the live view every second, until the user presses Ctrl-C.
async fn watch(client: &Client, series: SeriesId) -> Result<(), CliError> {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        ticker.tick().await;
        let screen = live_screen(client, series).await?;
        // "\x1b[2J" clears the terminal, "\x1b[H" moves the cursor home.
        print!("\x1b[2J\x1b[H{screen}");
        // Without a newline at the end, the text must be flushed by hand.
        let _ = std::io::stdout().flush();
    }
}

/// The interactive shell: each line is parsed and run as if it had been
/// given on the command line, until `quit` or end of input.
async fn shell(client: &Client) -> Result<(), CliError> {
    println!("optbook shell - `help` lists the commands, `quit` leaves.");
    loop {
        print!("ob> ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            // Zero bytes read means the input was closed (Ctrl-D).
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let outcome = match words.as_slice() {
            [] => Ok(()),
            ["quit"] | ["exit"] => return Ok(()),
            ["help"] => {
                println!("{USAGE}");
                Ok(())
            }
            // Typing `shell` again would only recurse: say so instead.
            ["shell"] => {
                println!("already in the shell");
                Ok(())
            }
            // Inside the shell, the live view stops on Enter instead of
            // running until Ctrl-C.
            ["watch", id] => {
                let watched = SeriesId::new(parse(id, "series")?);
                watch_until_enter(client, watched).await
            }
            _ => match parse_command(&words) {
                Ok(command) => run(client, command).await,
                Err(error) => Err(error),
            },
        };
        // An error in the shell is printed, not fatal: the next line
        // can fix it.
        if let Err(error) = outcome {
            eprintln!("error: {error}");
        }
    }
}

/// The live view of a series, refreshed every second until Enter is
/// pressed. The terminal input is read on a blocking thread: stdin is
/// not async.
async fn watch_until_enter(client: &Client, series: SeriesId) -> Result<(), CliError> {
    println!("watching series {series}, press Enter to stop");
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let mut enter = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    });
    loop {
        tokio::select! {
            _ = &mut enter => break,
            _ = ticker.tick() => {
                let screen = live_screen(client, series).await?;
                // "\x1b[2J" clears the terminal, "\x1b[H" moves the cursor home.
                print!("\x1b[2J\x1b[H{screen}");
                // Without a newline at the end, the text must be flushed by hand.
                let _ = std::io::stdout().flush();
            }
        }
    }
    println!("back in the shell");
    Ok(())
}

/// Asks a question on the terminal, again and again until `understand`
/// accepts the answer.
fn ask<T>(question: &str, understand: impl Fn(&str) -> Result<T, CliError>) -> Result<T, CliError> {
    loop {
        print!("{question} ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            // Zero bytes read means the input was closed (Ctrl-D).
            Ok(0) | Err(_) => return Err(CliError::Usage("the input was closed".into())),
            Ok(_) => {}
        }
        match understand(line.trim()) {
            Ok(answer) => return Ok(answer),
            Err(error) => println!("  {error}"),
        }
    }
}

fn parse_side(text: &str) -> Result<Side, CliError> {
    match text.to_lowercase().as_str() {
        "b" | "buy" => Ok(Side::Buy),
        "s" | "sell" => Ok(Side::Sell),
        _ => Err(CliError::Usage("answer `b` to buy or `s` to sell".into())),
    }
}

/// `true` for a limit order, `false` for a market order.
fn parse_is_limit(text: &str) -> Result<bool, CliError> {
    match text.to_lowercase().as_str() {
        "l" | "limit" => Ok(true),
        "m" | "market" => Ok(false),
        _ => Err(CliError::Usage(
            "answer `l` for a limit order or `m` for a market order".into(),
        )),
    }
}

fn parse_yes_no(text: &str) -> Result<bool, CliError> {
    match text.to_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        _ => Err(CliError::Usage("answer `y` or `n`".into())),
    }
}

/// An order in plain words, to be confirmed before it is sent.
fn describe_draft(draft: &OrderDraft) -> String {
    let verb = match draft.side {
        Side::Buy => "buys",
        Side::Sell => "sells",
    };
    let pricing = match draft.kind {
        OrderKind::Limit { price } => format!("with a limit of {price}"),
        OrderKind::Market => "at the market".to_owned(),
    };
    format!(
        "account {} {verb} {} contracts of series {} {pricing}",
        draft.account,
        draft.quantity.contracts(),
        draft.series
    )
}

/// Builds an order by asking one question at a time, then sends it.
async fn guided_order(client: &Client, account: Option<AccountId>) -> Result<(), CliError> {
    let account = match account {
        Some(account) => account,
        None => AccountId::new(ask("Account id?", |text| parse(text, "account"))?),
    };

    let now = Timestamp::now();
    let all: Vec<SeriesInfo> = client.get("/series").await?;
    let is_open =
        |info: &&SeriesInfo| info.status == SeriesStatus::Active && now < info.spec.expiry;
    let open: Vec<&SeriesInfo> = all.iter().filter(is_open).collect();
    if open.is_empty() {
        return Err(CliError::Refused("no series is open for trading".into()));
    }
    println!("Series open for trading:");
    for info in &open {
        println!("  {}", describe_series(info, now));
    }

    let series = ask("Series id?", |text| {
        let id = SeriesId::new(parse(text, "series")?);
        if open.iter().any(|info| info.spec.id == id) {
            Ok(id)
        } else {
            Err(CliError::Usage(format!("series {id} is not in the list")))
        }
    })?;
    let side = ask("Buy or sell? [b/s]", parse_side)?;
    let kind = if ask("Limit or market order? [l/m]", parse_is_limit)? {
        let price = ask("Limit price, in dollars?", parse_price)?;
        OrderKind::Limit { price }
    } else {
        OrderKind::Market
    };
    let quantity = ask("How many contracts?", parse_quantity)?;

    let draft = OrderDraft {
        account,
        series,
        side,
        kind,
        quantity,
    };
    println!("\n{}", describe_draft(&draft));
    if !ask("Send this order? [y/n]", parse_yes_no)? {
        println!("order not sent");
        return Ok(());
    }
    let receipt: OrderReceipt = client.post("/orders", &draft).await?;
    print_receipt(&receipt);
    Ok(())
}

async fn run(client: &Client, command: Command) -> Result<(), CliError> {
    match command {
        // Dispatched by `main` instead: calling the shell from here would
        // create a cycle with `shell`, which calls `run` for each line.
        Command::Shell => {}
        Command::Spot => {
            let response: SpotResponse = client.get("/spot").await?;
            println!("{}", response.spot);
        }
        Command::Series => {
            let all: Vec<SeriesInfo> = client.get("/series").await?;
            let now = Timestamp::now();
            for info in &all {
                println!("{}", describe_series(info, now));
            }
        }
        Command::Trades => {
            let trades: Vec<Trade> = client.get("/trades").await?;
            for trade in &trades {
                println!("{}", describe_trade(trade));
            }
        }
        Command::List {
            kind,
            strike,
            expires_in,
        } => {
            let draft = SeriesDraft {
                kind,
                strike,
                expiry: Timestamp::now().plus_secs(expires_in),
            };
            let series: OptionSeries = client.post("/series", &draft).await?;
            println!("listed series {}", series.id);
        }
        Command::Open { cash, underlying } => {
            let request = OpenAccountRequest {
                initial_cash: cash,
                initial_underlying: underlying,
            };
            let account: AccountResponse = client.post("/accounts", &request).await?;
            print_account(&account);
        }
        Command::Deposit {
            account,
            cash,
            underlying,
        } => {
            let request = DepositRequest { cash, underlying };
            let path = format!("/accounts/{account}/deposit");
            let account: AccountResponse = client.post(&path, &request).await?;
            print_account(&account);
        }
        Command::Account(id) => {
            let account: AccountResponse = client.get(&format!("/accounts/{id}")).await?;
            print_account(&account);
        }
        Command::Book(series) => {
            let depth: BookDepth = client.get(&format!("/series/{series}/book")).await?;
            print!("{}", render_book(&depth));
        }
        Command::Watch(series) => watch(client, series).await?,
        Command::Order(draft) => {
            let receipt: OrderReceipt = client.post("/orders", &draft).await?;
            print_receipt(&receipt);
        }
        Command::GuidedOrder(account) => guided_order(client, account).await?,
        Command::Cancel(order) => {
            let receipt: CancelReceipt = client.delete(&format!("/orders/{order}")).await?;
            println!(
                "order {} cancelled: {} contracts withdrawn from series {}",
                receipt.order_id,
                receipt.cancelled.contracts(),
                receipt.series
            );
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let base = match std::env::var("OPTBOOK_URL") {
        Ok(url) => url,
        Err(_) => DEFAULT_URL.to_owned(),
    };

    // The shell knows how to loop by itself, so it is dispatched here
    // rather than inside `run`: `run` would call the shell, the shell
    // would call `run`, and async fns do not allow that cycle.
    let outcome = match parse_command(&args) {
        Ok(Command::Shell) => shell(&Client::new(base)).await,
        Ok(command) => run(&Client::new(base), command).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use optbook::book::Level;

    #[test]
    fn simple_commands_are_recognised() {
        assert_eq!(parse_command(&["spot"]).unwrap(), Command::Spot);
        assert_eq!(parse_command(&["series"]).unwrap(), Command::Series);
        assert_eq!(
            parse_command(&["book", "3"]).unwrap(),
            Command::Book(SeriesId::new(3))
        );
        assert_eq!(
            parse_command(&["cancel", "7"]).unwrap(),
            Command::Cancel(OrderId::new(7))
        );
    }

    #[test]
    fn a_bare_invocation_or_shell_starts_the_interactive_shell() {
        assert_eq!(parse_command(&[]).unwrap(), Command::Shell);
        assert_eq!(parse_command(&["shell"]).unwrap(), Command::Shell);
    }

    #[test]
    fn trade_and_history_are_aliases() {
        assert_eq!(
            parse_command(&["trade"]).unwrap(),
            Command::GuidedOrder(None)
        );
        assert_eq!(
            parse_command(&["trade", "4"]).unwrap(),
            Command::GuidedOrder(Some(AccountId::new(4)))
        );
        assert_eq!(parse_command(&["history"]).unwrap(), Command::Trades);
    }

    #[test]
    fn a_price_makes_a_limit_order_and_no_price_a_market_order() {
        let limit = parse_command(&["buy", "2", "3", "5", "2150.50"]).unwrap();
        assert_eq!(
            limit,
            Command::Order(OrderDraft {
                account: AccountId::new(2),
                series: SeriesId::new(3),
                side: Side::Buy,
                kind: OrderKind::Limit {
                    price: Price::from_cents(215_050)
                },
                quantity: Quantity::new(5),
            })
        );
        let Command::Order(market) = parse_command(&["sell", "2", "3", "5"]).unwrap() else {
            panic!("expected an order");
        };
        assert_eq!(market.side, Side::Sell);
        assert_eq!(market.kind, OrderKind::Market);
    }

    #[test]
    fn accounts_are_opened_in_dollars() {
        assert_eq!(
            parse_command(&["open", "1000"]).unwrap(),
            Command::Open {
                cash: Cash::from_cents(100_000),
                underlying: Quantity::ZERO,
            }
        );
        assert_eq!(
            parse_command(&["open", "1000.5", "4"]).unwrap(),
            Command::Open {
                cash: Cash::from_cents(100_050),
                underlying: Quantity::new(4),
            }
        );
    }

    #[test]
    fn series_are_listed_with_kind_strike_and_duration() {
        assert_eq!(
            parse_command(&["list", "put", "64000", "3600"]).unwrap(),
            Command::List {
                kind: OptionKind::Put,
                strike: Price::from_cents(6_400_000),
                expires_in: 3_600,
            }
        );
    }

    #[test]
    fn mistakes_are_usage_errors() {
        for args in [
            &["fly"][..],
            &["book"],
            &["book", "three"],
            &["buy", "2", "3"],
            &["buy", "2", "3", "5", "-1"],
            &["list", "future", "100", "60"],
        ] {
            assert!(
                matches!(parse_command(args), Err(CliError::Usage(_))),
                "{args:?}"
            );
        }
    }

    #[test]
    fn guided_order_takes_an_optional_account() {
        assert_eq!(
            parse_command(&["order"]).unwrap(),
            Command::GuidedOrder(None)
        );
        assert_eq!(
            parse_command(&["order", "2"]).unwrap(),
            Command::GuidedOrder(Some(AccountId::new(2)))
        );
    }

    #[test]
    fn answers_to_the_questions_are_understood() {
        assert_eq!(parse_side("b").unwrap(), Side::Buy);
        assert_eq!(parse_side("SELL").unwrap(), Side::Sell);
        assert!(parse_side("maybe").is_err());
        assert!(parse_is_limit("l").unwrap());
        assert!(!parse_is_limit("market").unwrap());
        assert!(parse_is_limit("").is_err());
        assert!(parse_yes_no("y").unwrap());
        assert!(!parse_yes_no("No").unwrap());
        assert!(parse_yes_no("?").is_err());
    }

    #[test]
    fn an_order_is_described_in_plain_words() {
        let mut draft = OrderDraft {
            account: AccountId::new(2),
            series: SeriesId::new(3),
            side: Side::Buy,
            kind: OrderKind::Limit {
                price: Price::from_cents(215_050),
            },
            quantity: Quantity::new(5),
        };
        assert_eq!(
            describe_draft(&draft),
            "account 2 buys 5 contracts of series 3 with a limit of 2150.50"
        );
        draft.side = Side::Sell;
        draft.kind = OrderKind::Market;
        assert_eq!(
            describe_draft(&draft),
            "account 2 sells 5 contracts of series 3 at the market"
        );
    }

    #[test]
    fn money_is_printed_in_dollars() {
        assert_eq!(money(Cash::from_cents(123_456)), "1234.56");
        assert_eq!(money(Cash::from_cents(-1_250)), "-12.50");
        assert_eq!(money(Cash::from_cents(5)), "0.05");
    }

    #[test]
    fn book_shows_bids_and_asks_side_by_side() {
        let level = |cents, contracts| Level {
            price: Price::from_cents(cents),
            quantity: Quantity::new(contracts),
            orders: 1,
        };
        let depth = BookDepth {
            bids: vec![level(9_500, 10), level(9_000, 4)],
            asks: vec![level(10_500, 7)],
        };
        let rendered = render_book(&depth);
        let rows: Vec<&str> = rendered.lines().collect();
        // Two header rows, then one row per level of the deeper side.
        assert_eq!(rows.len(), 4);
        assert!(rows[2].contains("95.00") && rows[2].contains("105.00"));
        assert!(rows[3].contains("90.00") && !rows[3].contains("105.00"));
        assert!(render_book(&BookDepth::default()).contains("empty"));
    }

    #[test]
    fn book_shows_the_mark_between_best_bid_and_ask() {
        let level = |cents, contracts| Level {
            price: Price::from_cents(cents),
            quantity: Quantity::new(contracts),
            orders: 1,
        };
        // 9.50 and 10.50 average to a 10.00 mark, centered on the first row.
        let two_sided = BookDepth {
            bids: vec![level(950, 10)],
            asks: vec![level(1_050, 7)],
        };
        let rendered = render_book(&two_sided);
        let rows: Vec<&str> = rendered.lines().collect();
        assert!(rows[2].contains("  10.00  "));
        // A one-sided book cannot have a mark: the separator stays.
        let one_sided = BookDepth {
            bids: vec![level(950, 10)],
            asks: vec![],
        };
        let rendered = render_book(&one_sided);
        let rows: Vec<&str> = rendered.lines().collect();
        assert!(rows[2].contains("|") && !rows[2].contains("10.00"));
    }
}
