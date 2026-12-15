---
title: "Backend (L1)"
scope: L1
summary: "The backend's internal structure: the domain service hosting the mail core over the SQLite store, provider adapters, per-account drivers, local work, events and the store generation, query evaluation, and command execution."
modified: 2026-12-15
reviewed: 2026-12-15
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
never the store, the adapters, or the drivers.

## 2. Domain service

The domain service is the center of the backend and the only component that
touches the store. It hosts the mail core ([L1-kernel](../kernel/L1-kernel.md)):
the pure units that decide what happens to mail, the store's single-writer
modules, and one driver per account. User commands go through the units'
pure functions and commit in one transaction each; the drivers move changes
to and from the providers. The service also evaluates automation rules and
emits domain events. Every other component is an adapter around it: the API
layer translates HTTP to service calls, and provider adapters translate
protocols to the port. This seam is what makes the backend testable — the
service runs complete against an in-memory provider model, and the same
tests drive it against a real provider.

## 3. Provider adapters

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

One port abstracts the providers ([L2-port](../kernel/L2-port.md)). Each
adapter (JMAP for Stalwart and Fastmail, IMAP and SMTP for Gmail) turns its
protocol into versioned facts and runs the core's commands, and declares its
promises and ordering tier per account. Adapters keep no mail state: they
pull from a checkpoint they are given, execute one command at a time, and
never read the store. Push (JMAP EventSource, IMAP IDLE) only wakes the
driver. Every provider call goes through the call-policy envelope: a
per-class deadline and typed failure classification into known, refused,
and unknown outcomes.

## 4. The store

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

One SQLite database holds the planes of [L1-kernel §2](../kernel/L1-kernel.md#2-the-planes):
base (provider truth, merged by version), the patch and authored planes
(local work), and the journal. Each table has one writer module, checked in
CI. The applier writes base and nothing else does. All reads go through
effective views that fold local work over base in SQL; the views store
nothing. The schema carries a version and there are no migrations: a
database from an older schema is deleted and recreated on open (base
re-syncs), and an older binary refuses a newer database cleanly. The full
state model — projections, query semantics — is specified in the mail-state
docs; this document's contract is the ownership rules above.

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

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K13]

Each enabled account runs one driver ([L2-driver](../kernel/L2-driver.md)),
its push listener, and its body cache, under a supervisor that only starts
and stops them. The driver is a sequential loop, so account state (offline,
pulling, executing, idle) is a value it reports, and account health is
derived from it rather than written from many sites. Enabling, disabling, or
re-crediting an account restarts its driver; no other component notices.

## 6. Local work

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K2]

Local work is the patch plane ([L2-planner](../kernel/L2-planner.md)) and the
authored plane ([L2-authored-mail](../kernel/L2-authored-mail.md)). A mail
command is validated against the view, composed into its plane, and
committed in one transaction, and the reply carries the resulting
generation. No provider command is decided at that point: the driver asks
the units for the next command when it is ready to run one.

Changes to existing mail are net deltas per message, sent in batches by
residual with a finite retry budget, and retired when base shows them.
Authored messages follow one explicit machine. An undo-send hold or
send-later date is the `Held` state (the outbox). A send in flight at a
crash becomes `Uncertain` and is never re-sent without the user; a retry is
checked against the server first. The `LocalId` is the identity end to end,
up to the provider-visible `Message-ID`. Undo holds use the monotonic clock
and send-later uses wall time, so clock skew can never fire a send early or
strand it.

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
their health, and pending work (patches, the outbox, and their notices). Mail-list
queries are windowed by limit and keyset cursor and return a screenful
bounded by the window, never by mailbox size; the remaining families are
small, bounded enumerations answered whole. There is no query
cache and no materialized per-client state: every answer is evaluated fresh
from the store, stamped with the generation, and forgotten.

## 9. Command execution

A command arrives as a typed envelope with a client-generated id. Execution
is: decode to the intent vocabulary, check the caller's capability set
(staged with the scoped-token surface — today the session secret grants the
full surface), apply, reply with the resulting generation. Mail commands
apply through local work (§6); configuration commands — accounts,
settings, rules — apply directly in the service. Replaying an id returns an
acceptance without re-applying. A send is addressed by its `LocalId`, so
sending twice is a rejected transition, not a second send. The reply means "recorded and visible at
this generation"; provider-side results arrive later as verdict state,
never as a late HTTP response.

## 10. Config, secrets, lifecycle

Configuration is file-based in the app data directory; secrets live in the
OS keychain behind a secret-store port. Startup order: open the store (resetting
it if its schema is older), start the domain service, start account runtimes, bind the API port,
write the connection-info file. Shutdown reverses it: stop intake, stop
drivers, remove the connection info. A watchdog observes sync loops
and stream health and restarts stalled account runtimes; the API staying up
while an account degrades is the designed failure mode — clients keep
reading state, and account health is itself a query.
