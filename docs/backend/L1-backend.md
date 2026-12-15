---
title: "Backend (L1)"
scope: L1
summary: "The backend's internal structure: the domain service over the SQLite store, provider gateways, per-account runtimes, the outbox, events and the store generation, query evaluation, and command execution."
modified: 2026-12-15
reviewed: 2026-07-18
state: draft
depends:
  - path: docs/architecture/L1-architecture
  - path: docs/api/L1-api
  - path: docs/state/mail/L1
  - path: docs/kernel/L1-kernel
dependents:
  - path: docs/backend/L2-optimism
  - path: docs/eph/DEVIATION-L2-kernel
---

# Backend

## 1. Boundary

The backend is one Rust process built around the domain core. It owns the
SQLite store, runs provider sync and automation, executes commands, and
serves the API on a loopback port. The Tauri app embeds it; the same binary
runs standalone for development and headless use. Everything below the API
is internal: consumers see queries, commands, the event stream, and blobs —
never the store, the gateways, or the runtimes.

## 2. Domain service

The domain service is the center of the backend and the only component that
touches the store. It hosts the mail kernel ([L1-kernel](../kernel/L1-kernel.md)),
the pure crate that decides every mail lifecycle, and is the kernel's shell:
it turns commands, provider results, sync deltas, and ticks into kernel
events, commits each step, and executes the effects. It also evaluates
automation rules and emits domain events. Every other
component is an adapter around it: the API layer translates HTTP to service
calls, gateways translate provider protocols to the domain model, account
runtimes decide when the service syncs. Adapters own transport and
scheduling; the service owns state and transactions. This seam is what makes
the backend testable — the service runs complete against in-memory ports,
and the same tests drive it against a real provider.

## 3. Provider gateways

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

One gateway contract abstracts the providers: JMAP (over the engine) and
IMAP/SMTP implement the same interface, normalizing provider objects into
the domain model — messages, mailboxes, stable ids — so the service is
provider-agnostic. Gateways are stateless with respect to mail: they fetch
from a checkpoint they are given and execute one command at a time, and they
never read the store ([L2-sync](../kernel/L2-sync.md)).
Push inputs (JMAP EventSource, IMAP IDLE) surface as sync triggers. Every provider call goes through the call-policy envelope: a
per-class deadline, typed failure classification, and the send-class rule
that a timeout after dispatch is *uncertain*, parked rather than retried —
the exactly-once discipline lives at this seam.

## 4. The store

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

One SQLite database holds three planes: base (provider truth), the op log
(the outbox — the intents themselves), and the derived view (the overlay —
`replay(log, base)`, the folded effect of the log's pending ops over base).
The ownership rules are absolute. Sync writes base and nothing else does,
enforced at compile time by a write capability (`BaseWrite`). The kernel's
commit path writes the overlay and nothing else does, enforced the same way
(`OverlayWrite`). Nothing ever copies overlay state into base. When a provider
confirms an intent, sync writes the resulting truth into base, and the same
commit applies the view diff that retires the overlay entry. The overlay owns
nothing and is wipeable at any moment; a full rebuild from kernel state is
always legal and is the recovery path. Every kernel step commits its state,
its effects, and its view diff in one transaction, so a concurrent sync or a
sibling command cannot leave a stale entry (SQLite serializes writers). All reads go through effective views
that serve base + overlay already folded. The schema carries a version and
there are no migrations: a database from an older schema is deleted and
recreated on open (base re-syncs), and an older binary refuses a newer
database cleanly. The full state model — projections, freshness, query semantics — is
specified in the mail-state docs; this document's contract is the ownership
rules above.

Repair and catch-up work runs DEFERRED, after the store is open and serving,
never on the open path: an unbounded scan there would block the first read of
every startup. Each pass is idempotent and best-effort, so a failed or
interrupted one is simply re-run next startup, and each answers "is there work?"
cheaply — an indexed probe, or, where the work's absence is indistinguishable
from ordinary data, a recorded completion marker rather than a scan. This is
where a field added to the message projection reaches mail that was already
synced: delta sync never re-fetches an unchanged message, so a new
header-derived column is re-derived from the raw MIME the body cache already
retains, with no provider round trip. The same repair is exposed as a manual
action for the case where the automatic pass has already run.

## 5. Account runtimes

Each enabled account runs under a supervisor that owns its provider
connections and decides when it syncs: on push, on an interval fallback, on
explicit request, and after mutations flush. The supervisor keeps the push
connection alive with backoff and reconnect, reports account health as
queryable status, and recovers from provider failures by degrading to
polling rather than stopping. Enabling, disabling, or re-crediting an
account restarts its runtime; no other component notices.

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K13]

The runtime is itself a reducer: one `AccountRuntime` enum (stopped,
connecting, syncing, idle with a push state, backing off, halted) and a pure
`step(state, input) -> (state, effects)`. The tokio loop only gathers inputs
(timers, push frames, command requests, completions) and executes effects.
Account health is derived from that state rather than written from many
sites. Push reconnection is a `PushState` enum on the same pattern, and the
provider-call circuit breaker records an outcome for every admitted call,
including a call cancelled by a deadline.

## 6. The outbox

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K2]

The outbox is the kernel's local plane: pending intents on existing mail
([L2-intents](../kernel/L2-intents.md)) and authored messages
([L2-authored-mail](../kernel/L2-authored-mail.md)), persisted as kernel
state. Acceptance is a kernel step. The command is validated against the
folded view, the new state and its view diff commit together, and the reply
carries the resulting generation. The flusher is the effect executor: it
runs the committed `Execute` effects through the gateways and feeds each
`ProviderOutcome` back as an event. It makes no decisions about what an
outcome means.

Intents are deltas, dispatched in order per message with a finite retry
budget, and they retire causally. Authored messages follow one explicit
machine. An undo-send hold or send-later date is the `Held` state, left on a
`Tick`. A send in flight at a crash becomes `Uncertain` and is never blindly
re-sent. A Sent copy seen by sync files it. The intent or message id is the
idempotency key end to end, up to the provider-visible `Message-ID`.
Readiness uses two clocks, both delivered as ticks: undo holds on the
monotonic clock and send-later on wall time, so clock skew can never fire a
send early or strand it.

## 7. Events and the generation

Every committed write emits domain events on an in-process bus and advances
the store generation — an atomic counter scoped to one backend run, paired
with a run id minted at startup. The SSE adapter subscribes to the bus and
broadcasts to all connected clients, coalescing bursts so a sync storm
becomes a handful of messages; a generation-only heartbeat covers silence.
Query answers are stamped with the generation observed *before* evaluation:
if a write lands mid-read, the stamp is conservative and the next stream
message triggers a refetch — staleness always resolves toward a refetch,
never toward trusting an old answer.

## 8. Query evaluation

The API's typed queries map one-to-one onto reads over the effective views:
mail lists and search (the query grammar compiled to SQL, including FTS),
threads, message details, mailbox counts (derived live over the effective
views, indexed and bounded by the account's membership rows), accounts and
their health, and pending operations (the outbox with verdicts). Mail-list
queries are windowed by limit and keyset cursor and return a screenful
bounded by the window, never by mailbox size; the remaining families are
small, bounded enumerations answered whole. There is no query
cache and no materialized per-client state: every answer is evaluated fresh
from the store, stamped with the generation, and forgotten.

## 9. Command execution

A command arrives as a typed envelope with a client-generated id. Execution
is: decode to the intent vocabulary, check the caller's capability set
(staged with the scoped-token surface — today the session secret grants the
full surface), apply, reply with the resulting generation. Mail mutations
apply through the outbox path (§6); configuration commands — accounts,
settings, rules — apply directly in the service. Replaying an id returns an
acceptance without re-applying; for a send, the command id is also the
outbox operation id, so the dedupe is durable across restarts for as long
as the outbox holds the intent. The reply means "recorded and visible at
this generation"; provider-side results arrive later as verdict state,
never as a late HTTP response.

## 10. Config, secrets, lifecycle

Configuration is file-based in the app data directory; secrets live in the
OS keychain behind a secret-store port. Startup order: open the store (resetting
it if its schema is older), start the domain service, start account runtimes, bind the API port,
write the connection-info file. Shutdown reverses it: stop intake, stop
runtimes, flush, remove the connection info. A watchdog observes sync loops
and stream health and restarts stalled account runtimes; the API staying up
while an account degrades is the designed failure mode — clients keep
reading state, and account health is itself a query.
