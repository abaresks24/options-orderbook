//! `optbook`: an off-chain order book and matching engine for fully
//! collateralized European options, exposed over HTTP.
//!
//! The crate is layered from pure logic outwards: synchronous core modules
//! with no I/O and no clock, one thread that owns the exchange, and an async
//! shell around it. See the README for the full picture.

#![forbid(unsafe_code)]
// No `unwrap()` or `expect()` outside of tests: errors must be handled.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod api;
pub mod book;
pub mod config;
pub mod engine;
pub mod exchange;
pub mod feed;
pub mod ledger;
pub mod market_maker;
pub mod persist;
pub mod pricing;
pub mod server;
pub mod types;
