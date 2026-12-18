//! iai-callgrind regression gate for the offline kernel-store hot paths.
//!
//! Callgrind instruction counts are deterministic, so this gate gives reliable
//! pass/fail signal on noisy shared CI runners where wall-clock benches cannot.
//! `soft_limits` fails the run when any benchmark's instruction count regresses
//! beyond the threshold versus the saved baseline (see `profile.yml`).
//!
//! Requires Valgrind and `iai-callgrind-runner` at runtime; compilation does not.

use std::collections::BTreeMap;
use std::hint::black_box;

use iai_callgrind::{
    library_benchmark, library_benchmark_group, main, Callgrind, EventKind, LibraryBenchmarkConfig,
};
use posthaste_algebra::MessageState;
use posthaste_bench::workloads;
use posthaste_port::Chunk;
use posthaste_vocab::ProviderId;

/// Smaller than the Criterion population: Callgrind instruments execution and is
/// ~50x slower, and instruction counts are scale-stable for regression signal.
const COUNT: usize = 1_000;

fn ingest_setup() -> (workloads::Fixture, Chunk) {
    (workloads::open_empty(), workloads::synthetic_chunk(COUNT))
}

fn seeded() -> workloads::Fixture {
    workloads::open_seeded(COUNT)
}

#[library_benchmark]
#[bench::default(setup = ingest_setup)]
fn ingest((fixture, chunk): (workloads::Fixture, Chunk)) {
    workloads::apply_chunk(black_box(&fixture), black_box(&chunk));
}

#[library_benchmark]
#[bench::default(setup = seeded)]
fn view_all(fixture: workloads::Fixture) -> BTreeMap<ProviderId, MessageState> {
    workloads::view_all(black_box(&fixture))
}

#[library_benchmark]
#[bench::default(setup = seeded)]
fn view_window(fixture: workloads::Fixture) -> usize {
    workloads::view_window(black_box(&fixture), 0)
}

#[library_benchmark]
#[bench::default(setup = seeded)]
fn mutate(fixture: workloads::Fixture) {
    workloads::mutate(black_box(&fixture), 1);
}

#[library_benchmark]
#[bench::default(setup = seeded)]
fn mutate_and_push(fixture: workloads::Fixture) {
    workloads::mutate_and_push(black_box(&fixture), 1);
}

#[library_benchmark]
#[bench::default(setup = seeded)]
fn send_cycle(fixture: workloads::Fixture) {
    workloads::send_cycle(black_box(&fixture));
}

fn gate_config() -> LibraryBenchmarkConfig {
    let mut callgrind = Callgrind::default();
    // Fail the run if total instructions (Ir) regress by more than 5% vs baseline.
    callgrind.soft_limits([(EventKind::Ir, 5.0)]);
    let mut config = LibraryBenchmarkConfig::default();
    config.tool(callgrind);
    config
}

library_benchmark_group!(
    name = store;
    benchmarks = ingest, view_all, view_window, mutate, mutate_and_push, send_cycle
);

main!(config = gate_config(); library_benchmark_groups = store);
