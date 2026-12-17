---
title: "Mail kernel (L1)"
scope: L1
summary: "The mail core as a fixed-function pipeline: one data shape (a message's mailboxes and keywords), one delta algebra, versioned provider facts merged by a join, pure units that plan one batched command at a time, and one sequential driver per account. Provider differences stop at the port. Covers the pipeline, the planes, the units, the loop, the laws every unit obeys, identity, the CI guardrails that keep the structure fixed, and the invariants."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/architecture/L1-architecture
  - path: docs/state/mail/L1
dependents:
  - path: docs/kernel/L2-algebra
  - path: docs/kernel/L2-port
  - path: docs/kernel/L2-planner
  - path: docs/kernel/L2-authored-mail
  - path: docs/kernel/L2-driver
  - path: docs/backend/L2-optimism
  - path: docs/backend/L1-backend
  - path: docs/architecture/L2-crate-topology
  - path: docs/eph/DEVIATION-L2-kernel
---

# Mail kernel

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K1]

Almost everything a mail client does to existing mail is one operation:
change a message's mailboxes and keywords. Archive, move, label, flag, mark
read, trash, and their bulk and thread forms all add and remove elements of
two sets. Remote changes have the same shape: the provider reports a
message's current sets. So the core is built like a GPU rather than a CPU.
It has one data shape, one algebra over it, and a fixed pipeline that every
change flows through as data. There are no per-action handlers.

The few things that are not set changes get small fixed-function units of
their own: sending, which cannot be repeated safely; mailbox management; and
message bodies, which never change. Provider differences stop at the port:
each adapter translates its protocol into the same versioned facts and
commands, the way a GPU driver translates every graphics API into the same
primitives.

The aim is a core small enough to prove. The algebra's laws are proven, the
pipeline is model-checked against a provider model, and CI checks the
structure itself, so a later change cannot quietly add a path around it.

## 1. The pipeline

```text
 user action ──Delta──▶ [patch plane] ──┐
                                        ├──▶ view = base ⊕ patch   (SQL)
 provider ──pull──▶ Applier ──join──▶ [base plane] ──┘
    ▲                                   │
    │                       Planner: residual = patch − base,
    │                       grouped by identical residual
    │                                   │ one batched command
    └──── Adapter ◀──── Driver (one per account, one command at a time)
            │                 ▲
            └─ outcome + version ─▶ write-through into base

 fixed-function units beside the planner: Send, Mailboxes
 off the pipeline: body cache (immutable, fetched in parallel)
```

Data moves in one direction. The user writes only the patch plane and the
authored plane. The provider writes only the base plane, through the
applier. The view is computed from the planes. Every provider command is
chosen by a pure unit at the moment the driver is ready to run it, and its
answer flows back into base as a versioned fact.

## 2. The planes

All state lives in one SQLite database, in four planes. Each table has
exactly one writer ([§7](#7-guardrails)).

| Plane | Holds | Written by |
|---|---|---|
| **base** | Provider truth: messages (immutable metadata plus a versioned `MessageState`), mailboxes, threads, tombstones, the checkpoint | the applier, from pulls and from write-through ([L2-port §5](L2-port.md#5-the-applier)) |
| **patch** | One net `Delta` (or `Destroy`) per message the user changed and the provider does not yet show, with its attempt count | the planner ([L2-planner](L2-planner.md)) |
| **authored** | Messages the user writes: content, revision, send state; pending mailbox commands | the send and mailbox units ([L2-authored-mail](L2-authored-mail.md), [L2-planner §6](L2-planner.md#6-the-mailbox-unit)) |
| **journal** | The one command the driver has claimed and not yet settled, per account; notices for the user | the driver ([L2-driver](L2-driver.md)) |

Message bodies and attachments live in a separate cache keyed by blob id.
They never change, so fetching them is not part of the pipeline.

The **view** is a set of SQL views over the planes. A message's visible
state is `apply(base, patch)`, an authored message is shown in place of any
base row carrying its `Message-ID`, and pending mailbox commands are shown
as pending. Queries and search run in SQLite over the view. The view holds
no state and decides nothing beyond this fold; the model checker compares it
with the Rust `apply` ([§9](#9-assertions)).

## 3. The units

| Unit | Crate | Pure | Input → output |
|---|---|---|---|
| Algebra | `posthaste-algebra` | yes | `MessageState`, `Delta`, `Version`, `Fact`, `Entry`; `apply`, `compose`, `residual`, `diff`, `join` ([L2-algebra](L2-algebra.md)) |
| Applier | `posthaste-kernel` (merge), `posthaste-kernel-store` (commit) | merge is pure | facts + checkpoint → base plane |
| Planner | `posthaste-planner` | yes | user deltas → patch plane; planes → next batched `Change` or `Destroy`; outcome → patch and write-through |
| Mailbox unit | `posthaste-planner` | yes | mailbox commands → pending rows → next mailbox command |
| Send unit | `posthaste-send` | yes | compose, edit, send, discard → authored plane; planes → next `Send`; outcome → send state |
| Kernel | `posthaste-kernel` | yes | composes the units into the five transactions: user, ingest, claim, settle, restart. Each takes the rows it needs and returns the rows to write ([L2-driver §2](L2-driver.md#2-the-loop)) |
| Driver | `posthaste-driver` | no | the loop: wake, pull, claim, execute, settle; loads each transaction's rows from the store, calls the kernel, writes the result ([L2-driver](L2-driver.md)) |
| Port | `posthaste-port` | types only | the commands, outcomes, facts, and promises every adapter implements ([L2-port](L2-port.md)) |
| Adapters | `posthaste-jmap`, `posthaste-gmail` | no | protocol ⇄ port; stateless apart from the connection |
| Store | `posthaste-kernel-store` | no | the schema, one writer module per table, the view SQL (replaces legacy `posthaste-store` at cutover) |

The pure units have no I/O, no clock, no randomness, and no async runtime.
Time reaches them as a `Clocks { mono: Instant, wall: Timestamp }` argument.
Each unit exposes a `poll(planes, now)` that returns the next command it
wants run, or the deadline at which it will want one, or nothing.

## 4. The loop

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K3]

Each account has one driver, and it runs one sequential loop:

1. **Wait** until woken (a user change, a push notification, a sync timer) or
   until the earliest unit deadline.
2. **Pull** if a pull is wanted. Each chunk of facts is merged and committed
   with its checkpoint.
3. **Claim.** In one write transaction, poll the units in a fixed order
   (send, mailboxes, patches), take the first command, record it in the
   journal, and move the unit's state to "executing".
4. **Execute** the command through the adapter.
5. **Settle.** In one write transaction, hand the outcome to the unit, merge
   any write-through facts into base, and clear the journal row.

User actions commit in their own transactions at any time. SQLite serializes
them with the claim, so a user action either lands before the claim (and the
claim sees it) or after it (and is checked against the claimed state; for
example, cancelling a send that is already executing is refused).

There is never more than one provider command in flight per account, and no
command is decided before the driver is ready to run it. Nothing waits in a
queue between deciding and doing.

## 5. Laws

These hold for every unit and every adapter. Each is checked by a proof, the
model checker, or CI ([§9](#9-assertions)).

**One shape.** All mutable state of an existing message is a
`MessageState`. Every local change to it is a `Delta` or `Destroy`, and
every remote change is a versioned fact. There is no other way to change a
message.

**Versions, not clocks.** Base merges facts by the server's version, never
by arrival time or a timer. A fact that reflects an older server state can
never overwrite a newer one. Time decides only two things: when a held send
is due, and when a refused command is retried.

**The server decides absence.** No unit concludes that something is not on
the server from base. Where a command depends on absence ("send this unless
it was already sent", "create this mailbox unless it exists"), the adapter
checks the server inside the command.

**Decide at execution time.** A command is planned from the planes at the
moment the driver claims it. User changes that arrive while a command is in
flight compose into the patch and are planned next.

**Known, refused, or unknown.** Every outcome is one of three classes. A
known outcome carries what changed and the version at which it changed. A
refused outcome proves nothing changed. Anything else, including a crash
with a command in flight, is unknown. An unknown delta or destroy is simply
planned again, because deltas are idempotent. An unknown send becomes
`Uncertain` and is never repeated without the user.

**Offline is not an outcome.** The driver does not claim while the account
cannot be reached. A connection that fails before a command is sent changes
nothing. Only a connection that fails while a command is in flight produces
an unknown outcome.

## 6. Identity

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

A message reference is `Remote(ProviderId)` or `Authored(LocalId)`.

- A `ProviderId` is stable for the life of the message on the provider: a
  move or a label change does not change it. The port requires this of every
  adapter ([L2-port §2](L2-port.md#2-promises)). JMAP ids and Gmail's
  `X-GM-MSGID` meet it natively; servers that need a UID map are a later
  adapter, not a change to the core.
- A `LocalId` is minted at random by the backend when the user starts
  writing, and never changes ([L2-authored-mail §1](L2-authored-mail.md#1-identity)).

Id newtypes have private fields and no `Default`; an empty or mixed-kind id
is not constructible.

## 7. Guardrails

The structure is kept fixed by checks that run in CI, not by convention.
Each one fails the build when a change breaks the layout.

| Guardrail | Check | What it prevents |
|---|---|---|
| **Closed vocabulary** | Commands, outcomes, facts, and unit states are closed enums matched exhaustively; the core crates define no traits meant for extension | Per-action handlers and hooks. A new capability means editing the one enum, and the compiler lists every affected site |
| **Crate graph** | `tools/check-crate-graph.sh` compares the workspace's dependency edges with an allowlist that mirrors [§1](#1-the-pipeline) | New wires between stages |
| **Single-writer tables** | `tools/check-table-writers.sh`: every `INSERT`, `UPDATE`, `DELETE`, or `REPLACE` naming a table appears only in that table's writer module in `posthaste-store` | Writing a row from wherever is convenient, which is how hidden replicas start |
| **Purity** | The pure crates' dependencies match `pure-allowlist.txt`; `clippy.toml` bans clocks, randomness, and I/O | Side effects inside decisions |
| **Executable laws** | Exhaustive proofs of the algebra's laws; the Stateright model of the loop; property tests of the view SQL against `apply` | Behavior drifting while the code still compiles |
| **Size budgets** | `tools/size-budgets.toml`: a line and complexity ceiling per core crate, checked in CI | Slow growth. Raising a budget is an explicit, reviewed change |

Adding a unit, a stage, or an edge is allowed. It means editing the pipeline
in this spec, the allowlist, and the budgets in the same change, so the
growth is visible.

## 8. What the core leaves out

These are later units or adapters built on the same port and planes, not
parts of the core: drafts synced to the provider, IMAP servers without
stable ids (iCloud, Outlook), backfill of old mail in a separate order,
server-side search, and server preconditions (JMAP `ifInState`, IMAP
`UNCHANGEDSINCE`).

## 9. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| one-shape | MUST | A message's mutable state changes only through a `Delta`, a `Destroy`, or a versioned fact. |
| algebra-proven | MUST | The laws of [L2-algebra §4](L2-algebra.md#4-laws) are proven by exhaustive enumeration and run in CI. |
| version-join | MUST | Base merges facts only through `join`; a fact never overwrites a fact with a higher version. |
| no-clock-decisions | MUST | Elapsed time decides only send holds and retry backoff; no unit uses a timer to infer provider state. |
| server-decides-absence | MUST | No unit issues a command because base lacks something; absence-dependent commands carry ensure semantics checked by the adapter. |
| decide-at-claim | MUST | Every provider command is chosen by a unit's `poll` inside the claim transaction; no command is decided earlier. |
| one-in-flight | MUST | At most one provider command per account is claimed and unsettled. |
| outcome-classified | MUST | Every outcome is known, refused, or unknown, and each unit handles all three. |
| unknown-send-uncertain | MUST | An unknown outcome of a send moves it to `Uncertain`; it is not re-sent without a user `RetrySend`. |
| offline-not-outcome | MUST | Failing to reach the provider before a command is sent produces no outcome and changes no state. |
| pure-units | MUST | The algebra, planner, send, port, and kernel crates have no I/O, clock, randomness, or async runtime, enforced by the dependency allowlist and clippy bans. |
| single-writer | MUST | Each table is written only by its writer module, enforced in CI. |
| crate-graph | MUST | The workspace's dependency edges match the allowlist, enforced in CI. |
| size-budgets | SHOULD | Each core crate stays within its recorded line and complexity budget. |
| view-matches-apply | MUST | The view SQL agrees with `apply(base, patch)` on every state the model checker reaches. |
| model-checked | MUST | The loop, the units, and a provider model with stale reads, late landings, foreign writers, restarts, and offline periods are checked by Stateright in CI. |
