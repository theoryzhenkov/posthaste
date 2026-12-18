//! Criterion wall-clock benchmarks for the offline kernel-store hot paths.
//!
//! These produce HTML reports and JSON estimates under `target/criterion` for
//! exploration and trend-watching. Deterministic regression *gating* lives in
//! the iai-callgrind bench (`store_iai`), which is immune to runner noise.

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use posthaste_bench::workloads;

fn store_benches(c: &mut Criterion) {
    let count = workloads::DEFAULT_MESSAGE_COUNT;

    c.bench_function("store/ingest", |b| {
        b.iter_batched(
            || workloads::synthetic_chunk(count),
            |chunk| {
                let fixture = workloads::open_empty();
                workloads::apply_chunk(&fixture, &chunk);
            },
            BatchSize::SmallInput,
        )
    });

    let seeded = workloads::open_seeded(count);

    c.bench_function("store/view_all", |b| {
        b.iter(|| workloads::view_all(&seeded))
    });
    c.bench_function("store/view_window", |b| {
        let mut start = 0usize;
        b.iter(|| {
            let visible = workloads::view_window(&seeded, start);
            start = (start + workloads::VIEW_WINDOW) % (count - workloads::VIEW_WINDOW);
            visible
        })
    });
    c.bench_function("store/mailbox_overview", |b| {
        b.iter(|| workloads::mailbox_overview(&seeded))
    });

    let mutated = workloads::open_seeded(count);
    c.bench_function("store/mutate", |b| {
        let mut index = 0usize;
        b.iter(|| {
            workloads::mutate(&mutated, index % count);
            index += 1;
        })
    });
    // Drain the patches `store/mutate` left pending so the round-trip bench
    // below measures one patch per iteration.
    workloads::push(&mutated);
    c.bench_function("store/mutate_and_push", |b| {
        let mut index = 0usize;
        b.iter(|| {
            workloads::mutate_and_push(&mutated, index % count);
            index += 1;
        })
    });

    let authored = workloads::open_seeded(count);
    c.bench_function("store/send_cycle", |b| {
        b.iter(|| workloads::send_cycle(&authored))
    });

    let session = workloads::open_seeded(count);
    c.bench_function("store/session_loop", |b| {
        b.iter(|| workloads::session_loop(&session, workloads::DEFAULT_SESSION_ROUNDS))
    });
}

criterion_group!(benches, store_benches);
criterion_main!(benches);
