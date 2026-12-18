# posthaste-bench

Profiling and regression-gating harness for PostHaste's **offline** store hot
paths. Every workload drives the mail kernel's SQLite store
(`posthaste-kernel-store`) through its public transactions and view reads
against synthetic, deterministic fixtures — no network, no external services.
The workload plays the provider: it answers each claimed command with an
`Applied` / `Accepted` outcome.

This crate is a workspace member but is **kept out of the default build**
(`default-members` in the root `Cargo.toml`) and out of the main `ci.yml` Rust
job, because it pulls profiling-only dependencies and a Valgrind-backed bench
harness. It is exercised by the `profile.yml` workflow instead.

## Operations under profile

Defined once in [`src/workloads.rs`](src/workloads.rs) and reused by all tools:

| Operation          | Kernel-store path exercised                                                        |
| ------------------ | ---------------------------------------------------------------------------------- |
| `ingest`           | `run_ingest` — the applier merges a chunk of N facts + metas into base             |
| `view_all`         | `view_all_messages` — effective state of every message (view SQL over base+patch)  |
| `view_window`      | `view_message` × 50 — point reads for one screenful                                |
| `mailbox_overview` | `view_mailboxes` + `view_mailbox_counts` — the sidebar                             |
| `mutate`           | `view_message` + `run_user` — compose a `$flagged` flip into the patch plane        |
| `mutate_and_push`  | `mutate` + `run_claim` + `run_settle` — write-through and patch retirement         |
| `send_cycle`       | compose → send → claim/settle → ingest Sent copy → adopting claim (authored plane) |
| `session_loop`     | view reads, `mutate_and_push`, and delta ingest interleaved over N rounds          |

The iai-callgrind gate covers `ingest`, `view_all`, `view_window`, `mutate`,
`mutate_and_push`, and `send_cycle`.

Message lists, search, and FTS are not store operations in the kernel: the
backend evaluates them with its own SQL over the store's views
(`apps/client/backend/src/store`), so they are out of this crate's reach.

## Techniques

Four complementary, CI-friendly techniques (no `perf`/root required):

| Tool            | Answers                       | Artifact                          |
| --------------- | ----------------------------- | --------------------------------- |
| `pprof`         | where CPU time goes           | `<op>.cpu.flamegraph.svg` + `.pb` |
| `dhat`          | where allocations/memory go   | `<op>.dhat-heap.json`             |
| `criterion`     | wall-clock timing + trend     | `target/criterion/**` (HTML/JSON) |
| `iai-callgrind` | deterministic regression gate | Callgrind instruction counts      |

`perf`/`cargo-flamegraph` is available as a local-only deep-dive recipe.

## Running locally

```sh
# CPU flamegraphs + pprof protobufs + dhat heap profiles for every operation.
just lab profile                 # -> target/profile/<timestamp>/
just lab profile --out /tmp/prof # custom output dir

# Criterion wall-clock benchmarks (HTML + JSON under target/criterion).
just lab bench

# Deterministic regression gate. Requires valgrind and a matching runner:
#   cargo install iai-callgrind-runner --version 0.16.1
just lab bench-gate

# Local-only perf flamegraph (requires perf + `cargo install flamegraph`).
just lab flamegraph-perf
```

The `pprof` flamegraph SVG is the headline artifact: open it in a browser and
click frames to zoom. The `.pprof.pb` opens in [pprof](https://github.com/google/pprof)
or [speedscope](https://www.speedscope.app/); the `dhat-heap.json` opens in the
[DHAT viewer](https://nnethercote.github.io/dh_view/dh_view.html).

## CI (`profile.yml`)

- **regression-gate** (pull requests touching store/domain/bench): runs the
  iai-callgrind gate, comparing the PR head against its base via saved baselines.
  Instruction counts are deterministic, so this is reliable on noisy shared
  runners. Fails the build when total instructions (`Ir`) regress > 5%.
- **artifacts** (push to `main`, weekly schedule, manual dispatch): produces
  flamegraphs, heap profiles, and Criterion reports on a Linux + macOS matrix
  ("different machines") and uploads them.

## Lab integration

Two suites in `tools/lab/suites.toml` (tagged `profile`, not `lab-smoke`) run
the workloads and Criterion benches through the lab runner, which captures the
emitted `POSTHASTE_LAB_ARTIFACT_PATH=` markers into the run manifest:

```sh
just lab verify --tag profile --run-root target/lab/profile
```

## Scope and next steps

Phase 1 covers `posthaste-kernel-store` offline operations only. Live IMAP/JMAP
network operations are intentionally deferred (non-reproducible across
machines). Future phases can add the backend's query evaluation (lists, search,
FTS over the kernel views) and adapter parsing paths by adding to `workloads.rs`
and registering new benches.
