//! Benchmarks of chain pricing: one thread against several.
//!
//! This is what justifies `PARALLEL_THRESHOLD` in `src/pricing.rs`: for a
//! small chain, starting threads costs more than the pricing itself.
//!
//! Run with `cargo bench --bench pricing`.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use optbook::pricing::{
    implied_volatility, inputs_for, price_chain_parallel, price_chain_sequential, MarketParams,
};
use optbook::types::{OptionKind, OptionSeries, Price, SeriesId, Timestamp};
use pprof::criterion::{Output, PProfProfiler};
use std::hint::black_box;
use std::thread;

const MARKET: MarketParams = MarketParams {
    spot: Price::from_cents(9_000_000),
    volatility: 0.6,
    rate: 0.0,
    now: Timestamp::from_secs(0),
};

/// Calls and puts over a range of strikes and expiries from 1 to 90 days.
fn chain(len: u64) -> Vec<OptionSeries> {
    (0..len)
        .map(|i| OptionSeries {
            id: SeriesId::new(i),
            kind: if i % 2 == 0 {
                OptionKind::Call
            } else {
                OptionKind::Put
            },
            strike: Price::from_cents(6_000_000 + (i % 600) * 10_000),
            expiry: Timestamp::from_secs(86_400 * (1 + i % 90)),
        })
        .collect()
}

fn bench_chain(c: &mut Criterion) {
    let threads = thread::available_parallelism().map_or(1, |count| count.get());
    let mut group = c.benchmark_group("price_chain");
    for len in [100_u64, 1_000, 10_000, 100_000] {
        let chain = chain(len);
        group.throughput(Throughput::Elements(len));
        group.bench_with_input(BenchmarkId::new("sequential", len), &chain, |b, chain| {
            b.iter(|| price_chain_sequential(black_box(chain), &MARKET));
        });
        group.bench_with_input(BenchmarkId::new("parallel", len), &chain, |b, chain| {
            b.iter(|| price_chain_parallel(black_box(chain), &MARKET, threads));
        });
    }
    group.finish();
}

/// One implied volatility is 60 bisection steps, each a full pricing.
fn bench_implied_volatility(c: &mut Criterion) {
    let series = chain(1)[0];
    let inputs = inputs_for(&series, &MARKET);
    c.bench_function("implied_volatility", |b| {
        b.iter(|| implied_volatility(series.kind, black_box(30_500.0), &inputs));
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default().with_profiler(PProfProfiler::new(1_000, Output::Flamegraph(None)));
    targets = bench_chain, bench_implied_volatility
}
criterion_main!(benches);
