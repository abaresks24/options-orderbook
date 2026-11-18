//! Benchmarks of the order book, the hot path of the exchange.
//!
//! Run with `cargo bench --bench matching`. To produce a flamegraph:
//! `cargo bench --bench matching -- --profile-time 5`, then open
//! `target/criterion/<benchmark>/profile/flamegraph.svg`.

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use optbook::book::OrderBook;
use optbook::types::{AccountId, OrderId, OrderKind, Price, Quantity, Side};
use pprof::criterion::{Output, PProfProfiler};
use std::hint::black_box;

/// One order of a pre-generated flow.
#[derive(Clone, Copy)]
struct Incoming {
    id: OrderId,
    side: Side,
    kind: OrderKind,
    quantity: Quantity,
}

/// Xorshift64, so every run benchmarks exactly the same order flow.
fn next_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Limit orders spread over 100 price levels around 10.00. With
/// `crossing = false` bids stay below 10.00 and asks above, so nothing ever
/// trades; with `crossing = true` both sides overlap and most orders match.
fn order_flow(count: u64, crossing: bool) -> Vec<Incoming> {
    let mut state = 0x9E37_79B9_7F4A_7C15;
    (1..=count)
        .map(|id| {
            let random = next_random(&mut state);
            let side = if random & 1 == 0 {
                Side::Buy
            } else {
                Side::Sell
            };
            let offset = (random >> 8) % 100;
            let cents = match (crossing, side) {
                (true, _) => 950 + offset,
                (false, Side::Buy) => 900 + offset,
                (false, Side::Sell) => 1_001 + offset,
            };
            Incoming {
                id: OrderId::new(id),
                side,
                kind: OrderKind::Limit {
                    price: Price::from_cents(cents),
                },
                quantity: Quantity::new(1 + (random >> 20) % 10),
            }
        })
        .collect()
}

fn submit_all(book: &mut OrderBook, flow: &[Incoming]) -> usize {
    let account = AccountId::new(1);
    let mut fills = 0;
    for order in flow {
        if let Ok(result) = book.submit(order.id, account, order.side, order.kind, order.quantity) {
            fills += result.fills.len();
        }
    }
    fills
}

/// Inserting orders that never match: the cost of resting in the book.
fn bench_resting(c: &mut Criterion) {
    let mut group = c.benchmark_group("rest_orders");
    for count in [1_000_u64, 10_000, 100_000] {
        let flow = order_flow(count, false);
        group.throughput(Throughput::Elements(count));
        group.bench_with_input(BenchmarkId::from_parameter(count), &flow, |b, flow| {
            b.iter(|| {
                let mut book = OrderBook::new();
                black_box(submit_all(&mut book, flow))
            });
        });
    }
    group.finish();
}

/// A realistic mix: orders cross, partially fill and rest.
fn bench_matching(c: &mut Criterion) {
    let mut group = c.benchmark_group("match_orders");
    for count in [1_000_u64, 10_000, 100_000] {
        let flow = order_flow(count, true);
        group.throughput(Throughput::Elements(count));
        group.bench_with_input(BenchmarkId::from_parameter(count), &flow, |b, flow| {
            b.iter(|| {
                let mut book = OrderBook::new();
                black_box(submit_all(&mut book, flow))
            });
        });
    }
    group.finish();
}

/// Cancelling every order of a full book. Each cancel scans its price level,
/// so this is the operation that suffers most from deep levels.
fn bench_cancel(c: &mut Criterion) {
    let mut group = c.benchmark_group("cancel_orders");
    for count in [1_000_u64, 10_000] {
        let flow = order_flow(count, false);
        let mut full_book = OrderBook::new();
        submit_all(&mut full_book, &flow);
        group.throughput(Throughput::Elements(count));
        group.bench_with_input(BenchmarkId::from_parameter(count), &flow, |b, flow| {
            b.iter_batched(
                || full_book.clone(),
                |mut book| {
                    for order in flow {
                        let _ = black_box(book.cancel(order.id));
                    }
                    book
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().with_profiler(PProfProfiler::new(1_000, Output::Flamegraph(None)));
    targets = bench_resting, bench_matching, bench_cancel
}
criterion_main!(benches);
