//! The HTTP API. Handlers are thin: they decode JSON, hand the work to the
//! engine thread and encode the answer. All money in the API is in cents.

use crate::book::{BookDepth, BookError};
use crate::engine::{EngineError, EngineHandle};
use crate::exchange::{AccountView, CancelReceipt, ExchangeError, OrderReceipt, SeriesInfo};
use crate::feed::Spot;
use crate::ledger::LedgerError;
use crate::types::{
    AccountId, Cash, OptionSeries, OrderDraft, OrderId, Position, Price, Quantity, SeriesDraft,
    SeriesId, Timestamp, Trade,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// Everything a handler needs. axum clones it for each request, which is
/// cheap: the engine handle is a channel sender and the spot is an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub engine: EngineHandle,
    pub spot: Spot,
    pub volatility: f64,
    pub rate: f64,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/spot", get(spot))
        .route("/accounts", post(open_account))
        .route("/accounts/{id}", get(get_account))
        .route("/accounts/{id}/deposit", post(deposit))
        .route("/series", get(list_series).post(create_series))
        .route("/series/{id}/book", get(book))
        .route("/orders", post(place_order))
        .route("/orders/{id}", delete(cancel_order))
        .route("/trades", get(trades))
        .with_state(state)
}

/// Every way a request can fail. Implementing `IntoResponse` lets handlers
/// return it directly: axum turns it into a status code and a JSON body.
#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("the underlying price is not available yet")]
    SpotUnavailable,
}

impl From<ExchangeError> for ApiError {
    fn from(error: ExchangeError) -> Self {
        Self::Engine(EngineError::Exchange(error))
    }
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Engine(EngineError::Exchange(error)) => exchange_status(error),
            Self::Engine(EngineError::Stopped) | Self::SpotUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }
}

/// 404 for something that does not exist, 409 for the wrong moment in a
/// series' life, 422 for a request that can never be valid.
fn exchange_status(error: &ExchangeError) -> StatusCode {
    match error {
        ExchangeError::UnknownSeries(_)
        | ExchangeError::UnknownOrder(_)
        | ExchangeError::Book(BookError::UnknownOrder(_))
        | ExchangeError::Ledger(LedgerError::UnknownAccount(_)) => StatusCode::NOT_FOUND,
        ExchangeError::SeriesExpired(_)
        | ExchangeError::SeriesSettled(_)
        | ExchangeError::NotYetExpired(_) => StatusCode::CONFLICT,
        ExchangeError::InvalidSeries(_)
        | ExchangeError::InvalidOrder(_)
        | ExchangeError::InvalidDeposit
        | ExchangeError::InsufficientCollateral { .. }
        | ExchangeError::Book(_)
        | ExchangeError::Ledger(_) => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: self.to_string(),
        };
        (self.status(), Json(body)).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

impl AppState {
    fn current_spot(&self) -> Result<Price, ApiError> {
        self.spot.get().ok_or(ApiError::SpotUnavailable)
    }
}

async fn health() -> &'static str {
    "ok"
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SpotResponse {
    pub spot: Price,
}

async fn spot(State(state): State<AppState>) -> ApiResult<SpotResponse> {
    let spot = state.current_spot()?;
    Ok(Json(SpotResponse { spot }))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OpenAccountRequest {
    pub initial_cash: Cash,
    /// Units of the underlying the account starts with. Zero if left out.
    #[serde(default)]
    pub initial_underlying: Quantity,
}

/// An account as shown to clients: what it holds, how much of that is locked
/// as collateral, and its open positions.
#[derive(Debug, Serialize, Deserialize)]
pub struct AccountResponse {
    pub id: AccountId,
    pub cash: Cash,
    pub underlying: Quantity,
    pub locked_cash: Cash,
    pub locked_underlying: Quantity,
    pub positions: BTreeMap<SeriesId, Position>,
}

impl AccountResponse {
    fn new(id: AccountId, view: AccountView) -> Self {
        Self {
            id,
            cash: view.cash,
            underlying: view.underlying,
            locked_cash: view.locked.cash,
            locked_underlying: view.locked.underlying,
            positions: view.positions,
        }
    }
}

async fn open_account(
    State(state): State<AppState>,
    Json(request): Json<OpenAccountRequest>,
) -> Result<(StatusCode, Json<AccountResponse>), ApiError> {
    let engine = &state.engine;
    let id = engine
        .open_account(request.initial_cash, request.initial_underlying)
        .await?;
    let account = engine.account(id).await?;
    Ok((StatusCode::CREATED, Json(AccountResponse::new(id, account))))
}

async fn get_account(
    State(state): State<AppState>,
    Path(id): Path<AccountId>,
) -> ApiResult<AccountResponse> {
    let account = state.engine.account(id).await?;
    Ok(Json(AccountResponse::new(id, account)))
}

/// Cash, underlying, or both. A field left out counts as zero.
#[derive(Debug, Serialize, Deserialize)]
pub struct DepositRequest {
    #[serde(default)]
    pub cash: Cash,
    #[serde(default)]
    pub underlying: Quantity,
}

async fn deposit(
    State(state): State<AppState>,
    Path(id): Path<AccountId>,
    Json(request): Json<DepositRequest>,
) -> ApiResult<AccountResponse> {
    let account = state
        .engine
        .deposit(id, request.cash, request.underlying)
        .await?;
    Ok(Json(AccountResponse::new(id, account)))
}

async fn create_series(
    State(state): State<AppState>,
    Json(draft): Json<SeriesDraft>,
) -> Result<(StatusCode, Json<OptionSeries>), ApiError> {
    let series = state.engine.create_series(draft, Timestamp::now()).await?;
    Ok((StatusCode::CREATED, Json(series)))
}

async fn list_series(State(state): State<AppState>) -> ApiResult<Vec<SeriesInfo>> {
    Ok(Json(state.engine.list_series().await?))
}

/// How many price levels the book endpoint returns per side.
const BOOK_LEVELS: usize = 10;

async fn book(State(state): State<AppState>, Path(id): Path<SeriesId>) -> ApiResult<BookDepth> {
    let (_, depth) = state.engine.series_book(id, BOOK_LEVELS).await?;
    Ok(Json(depth))
}

async fn place_order(
    State(state): State<AppState>,
    Json(draft): Json<OrderDraft>,
) -> Result<(StatusCode, Json<OrderReceipt>), ApiError> {
    let receipt = state.engine.place_order(draft, Timestamp::now()).await?;
    Ok((StatusCode::CREATED, Json(receipt)))
}

async fn cancel_order(
    State(state): State<AppState>,
    Path(id): Path<OrderId>,
) -> ApiResult<CancelReceipt> {
    Ok(Json(state.engine.cancel_order(id).await?))
}

async fn trades(State(state): State<AppState>) -> ApiResult<Vec<Trade>> {
    Ok(Json(state.engine.trades().await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::Collateral;

    fn status_of(error: ExchangeError) -> StatusCode {
        ApiError::from(error).status()
    }

    #[test]
    fn errors_map_to_http_statuses() {
        let series = SeriesId::new(1);
        assert_eq!(
            status_of(ExchangeError::UnknownSeries(series)),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_of(ExchangeError::SeriesExpired(series)),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status_of(ExchangeError::Book(BookError::ZeroQuantity)),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let needed = Collateral::default();
        assert_eq!(
            status_of(ExchangeError::InsufficientCollateral { needed }),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            ApiError::from(EngineError::Stopped).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            ApiError::SpotUnavailable.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
