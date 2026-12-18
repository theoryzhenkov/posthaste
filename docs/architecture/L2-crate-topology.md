---
title: "Crate topology (L2)"
scope: L2
summary: "Crate topology — the one place the workspace's crate set, ownership, dependency direction, and role binaries are named. Describes the mail-kernel workspace: the pure kernel and adapter crates under crates/, the app crates under apps/client, and the tooling/verification crates."
modified: 2026-12-18
reviewed: 2026-12-18
state: active
depends:
  - path: docs/kernel/L1-kernel
dependents:
---

# Crate topology

This spec names the workspace boundary once: which crates exist, what each
owns, the dependency direction, and the role binaries. The legacy split-model
and pre-kernel crates (`posthaste-engine`, `posthaste-imap`,
`posthaste-replica-core`, `posthaste-store`, `posthaste-domain-service`,
`posthaste-provider-call`, `posthaste-call-policy`) have been retired and
replaced by the mail kernel ([L1-kernel](../kernel/L1-kernel.md)).

Naming rules: a crate is named by **what it owns**. The integrated app's
components carry the plain component names — **backend** (the Rust process
that owns all state and evaluates every query), **frontend** (the TypeScript
mirror), **desktop** (the Tauri shell) — and app crates are prefixed
`posthaste-client-*` after the product they assemble. Bin names are
hyphenated, never underscored. A name that overclaims is treated as a bug.

## 1. The crate set

Twenty-one Rust crates: eighteen libraries/tools under `crates/` and three app
crates under `apps/client/` (the frontend and CLI/MCP tools are TypeScript,
not Rust crates). Every normal dependency edge is pinned by
`tools/crate-graph.allow` ([L1-kernel §7](../kernel/L1-kernel.md#7-guardrails)).

### 1.1 Mail kernel — pure core (no I/O, no clock, no async runtime)

| Crate | Owns | May depend on |
|---|---|---|
| `posthaste-vocab` | Closed IDs (`AccountId`, `MailboxId`, `ProviderId`, `LocalId`, `BlobId`, `ThreadId`, `MessageRef`, `MessageIdHeader`), typed `Keyword`, `MailboxRole`, sortable `Timestamp`, `Instant`, `Clocks`. | — |
| `posthaste-algebra` | Message-state join-semilattice, net `Delta` composition, `residual`, `Fact`, `Version`, `RemoveAbsent`. | `posthaste-vocab` |
| `posthaste-port` | Provider `Port` trait, `Promises`/`Tier`, `Chunk`, `Command`, `Outcome`, `Notice`, `Content`, off-pipeline body/attachment types. | `posthaste-algebra`, `posthaste-vocab` |
| `posthaste-planner` | Patch plane, batching by residual, settlement/retirement, and the mailbox unit. | `posthaste-algebra`, `posthaste-port`, `posthaste-vocab` |
| `posthaste-send` | Authored-message and send state machine (`Composing`, `Held`, `Sending`, `Delivered`, `Uncertain`, `Failed`). | `posthaste-port`, `posthaste-vocab` |
| `posthaste-kernel` | Pure composition of the five kernel transactions (`user`, `ingest`, `claim`, `settle`, `restart`). | `posthaste-algebra`, `posthaste-planner`, `posthaste-port`, `posthaste-send`, `posthaste-vocab` |

### 1.2 Mail kernel — store, driver, and provider adapters

| Crate | Owns | May depend on |
|---|---|---|
| `posthaste-kernel-store` | SQLite WAL store for the base, patch, authored, and journal planes (`KernelStore`), single-writer table modules, and the SQL `view_*` layer. | `posthaste-algebra`, `posthaste-kernel`, `posthaste-planner`, `posthaste-port`, `posthaste-send`, `posthaste-vocab` |
| `posthaste-driver` | Per-account sequential `Driver` loop over `KernelStore` and `Port`, reconnect/backoff, and `DriverHandle` / `DriverSnapshot`. | `posthaste-kernel`, `posthaste-kernel-store`, `posthaste-planner`, `posthaste-port`, `posthaste-send`, `posthaste-vocab` |
| `posthaste-jmap` | Stateless JMAP `Port` (`JmapAdapter`, `Tier::Linearizable`) using RFC 8621 patch paths, plus off-pipeline `JmapReader` (bodies, blobs, EventSource push). | `posthaste-algebra`, `posthaste-port`, `posthaste-vocab` |
| `posthaste-gmail` | Stateless Gmail IMAP+SMTP `Port` (`GmailAdapter`, `Tier::Versioned`, `CONDSTORE` + `X-GM-EXT-1`), plus off-pipeline `GmailReader` (`BODY.PEEK[]`, `IDLE`). | `posthaste-algebra`, `posthaste-port`, `posthaste-vocab` |

### 1.3 Shared domain, config, query, and telemetry

| Crate | Owns | May depend on |
|---|---|---|
| `posthaste-domain-model` | App-level domain models: account/app settings, smart mailboxes, automation rules, query AST, rev-log records, notifications, typed API/config errors. | `posthaste-vocab` |
| `posthaste-observability` | Telemetry: tracing/log setup and structured log contract helpers. | — |
| `posthaste-config` | TOML config persistence (`TomlConfigRepository`, `ConfigRepository`, `SecretStore`, snapshot/automation validation, daemon tuning). | `posthaste-domain-model`, `posthaste-observability` |
| `posthaste-query-grammar` | Search query tokenizer + parser compiling human-readable queries into `MailQueryRule` trees. | `posthaste-domain-model` |

### 1.4 App tier (`apps/client`)

| Crate / part | Owns | May depend on |
|---|---|---|
| `posthaste-client-models` (`apps/client/models`) | Typed localhost API vocabulary (`Query`, `Command`, `CommandAccepted`, `PendingWorkResult`, SSE events). The `export-ts` bin generates `apps/client/protocol/src/gen/`. | `posthaste-domain-model` |
| `posthaste-client-backend` (`apps/client/backend`) | **The backend**: owns `KernelStore`, companion `AppStore` (FTS5, bodies, snooze, rev-log, address book, backfill jobs), `AccountSupervisor`, OAuth refresh, and the loopback HTTP + SSE API. | kernel crates, `posthaste-client-models`, `posthaste-config`, `posthaste-domain-model`, `posthaste-query-grammar`, `posthaste-observability` |
| `posthaste-client-desktop` (`apps/client/desktop`) | **The desktop shell**: Tauri app embedding `posthaste-client-backend` in-process and hosting the frontend webview; updater/notification plumbing. | `posthaste-client-backend`, `posthaste-observability` |
| `apps/client/frontend` (TypeScript) | **The frontend**: React mirror over the localhost HTTP + SSE API. | `@posthaste/protocol` (over localhost only) |
| `apps/tools` (TypeScript) | CLI (`posthastectl`) and MCP server over the localhost HTTP + SSE API. | `@posthaste/protocol` (over localhost only) |

### 1.5 Verification and tooling tier

| Crate | Owns | May depend on |
|---|---|---|
| `posthaste-kernel-check` | Stateright exhaustive model checker over the real `posthaste-kernel` transactions (fast CI scenarios + deep/liveness nightly scenarios). | pure kernel crates |
| `posthaste-testkit` | Dev-only shared test support (`[dev-dependencies]` only): `Harness` (`TomlConfigRepository` + `KernelStore`), TOML fixtures, `StalwartFixture`, `GmailImapFixture` (+ `mock-gmail` bin), `TestSecretStore`. | `posthaste-algebra`, `posthaste-config`, `posthaste-domain-model`, `posthaste-kernel-store`, `posthaste-port`, `posthaste-vocab` |
| `posthaste-bench` | Offline profiling (`posthaste-profile`) and Criterion/iai-callgrind benchmarks over `KernelStore`. | `posthaste-algebra`, `posthaste-kernel`, `posthaste-kernel-store`, `posthaste-planner`, `posthaste-port`, `posthaste-send`, `posthaste-vocab` |
| `posthaste-lab` | Dev-stack launcher and config validator (`posthaste-lab`). | `posthaste-config` |

### 1.6 Role binaries

A binary is named after the component it runs — no more, no less:

| Binary | Runs | Ships from |
|---|---|---|
| `posthaste-client` | The desktop app: Tauri shell + embedded backend + frontend. The nightly artifact. | `apps/client/desktop` |
| `posthaste-client-backend` | The backend, standalone (dev / headless / browser-tab frontend). | `apps/client/backend` |

Tool bins (`posthaste-lab`, `posthaste-profile`, `export-ts`, `mock-gmail`)
keep their names. Bin names are hyphenated, never underscored.

## 2. Dependency direction

```
posthaste-vocab ─► posthaste-algebra ─► posthaste-port ─┬─► posthaste-planner ─┐
                                                        ├─► posthaste-send ────┼─► posthaste-kernel ─► posthaste-kernel-store ─► posthaste-driver
                                                        ├─► posthaste-jmap ────┤
                                                        └─► posthaste-gmail ───┘
posthaste-vocab ─► posthaste-domain-model ─┬─► posthaste-config
                                           ├─► posthaste-query-grammar
                                           └─► posthaste-client-models ────────┴─► posthaste-client-backend ─► posthaste-client-desktop
```

Rules:

- **No upward edges.** Pure kernel crates depend only on lower pure kernel
  crates and the purity allowlist (`tools/check-pure.sh`). Adapters never
  depend on `posthaste-kernel-store` or `posthaste-driver`. Nothing depends on
  an app crate except `posthaste-client-desktop -> posthaste-client-backend`.
- **Single-writer SQLite ownership.** Every table in `KernelStore` and
  `AppStore` has exactly one writer module enforced by
  `tools/check-table-writers.sh` (`tools/table-writers.map`).
- **One schema pipeline.** The frontend and CLI/MCP types are generated from
  `posthaste-client-models` (`export-ts`); no second codegen path exists.
- **Testkit is dev-only.** `posthaste-testkit` appears only under
  `[dev-dependencies]`; production crates never depend on it.

## 3. Assertions

| id | assertion |
|---|---|
| `crate-named-by-ownership` | Every crate name states what the crate owns; app crates carry the `posthaste-client-*` product prefix. |
| `binary-named-by-component` | Every role binary is named exactly after the component it runs (§1.6); hyphenated. |
| `no-upward-deps` | The dependency graph matches `tools/crate-graph.allow` and §2; adding an edge is a spec change. |
| `pure-core-isolation` | The six pure kernel crates carry no I/O, clock, async runtime, or database dependencies (`tools/check-pure.sh`). |
| `no-parallel-namespaces` | No crate re-exports another crate's public surface; the frontend's types come from the one `posthaste-client-models` pipeline. |
| `testkit-dev-only` | `posthaste-testkit` is referenced only from `[dev-dependencies]`. |
