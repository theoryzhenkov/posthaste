---
title: "Authored mail (L2)"
scope: L2
summary: "The lifecycle of mail the user writes: one LocalId for the message's whole life, the words held locally, one at-most-once send machine, and provider copies (draft and Sent) converged by a reconciler that compares desired copies with observed ones under the kernel's causal rule. Covers identity, the send machine, copy reconciliation, base copies and the view, and retirement."
modified: 2026-12-15
reviewed: 2026-12-14
state: draft
depends:
  - path: docs/kernel/L1-kernel
dependents:
  - path: docs/eph/DEVIATION-L2-kernel
---

# Authored mail

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

A message the user writes is one **entity** with one identity, from the first
keystroke until its Sent copy is synced. It differs from all other mail in
one way: its truth is local. The words live on this device, and the provider
holds copies of them, on a store that cannot edit a message in place. Every
draft save creates a new copy and destroys the old one, and each copy gets a
new provider id.

So an entity holds three independent parts:

- **content**, the words, which only the user changes;
- **send**, the one irreversible act, an explicit machine that dispatches at
  most once per user decision;
- **copies**, the provider copies, which are not a lifecycle at all: a
  reconciler compares the copies the entity wants with the copies it has
  observed and issues one command at a time until they match.

The split keeps the two kinds of provider work apart. A send cannot be
repeated safely, so every step of it is a transition. A copy can be repeated
and checked, so it converges: a lost answer, a crash, or a copy that sync
shows early is corrected by a later observation instead of stranding a
state. What makes an observation safe to act on is the kernel's causal rule
([L1-kernel §4](L1-kernel.md#observations-and-causality)); this document
applies it to the scope `Copies(LocalId)`, which every command of the entity,
the send included, declares.

## 1. Identity

The backend mints a `LocalId` when a compose session starts and returns it
to the caller. The frontend never mints message identity. The `LocalId` never
changes, and every reference to the message, from the UI, from intents
queued against it, and from scripts, uses it. It is random, because the
`Message-ID` derived from it is visible to recipients.

The identity travels with every copy, so a copy names its owner by itself:

- every draft copy carries `X-Posthaste-Draft-Id: <LocalId>` and
  `X-Posthaste-Draft-Rev: <rev>`, the content revision it holds;
- the sent message's `Message-ID` is derived from the `LocalId` by one
  function in the vocabulary crate, so every dispatch attempt and every draft
  copy of the message carries the same `Message-ID`. The Draft-Id and
  Draft-Rev headers are not sent to recipients.

Sync projects these into indexed base columns: `authored_local_id`,
`authored_rev`, and the normalized `Message-ID`
([L2-sync §4](L2-sync.md#4-applying)). Matching a copy to its entity is an
exact lookup on those columns.

## 2. State

```rust
struct Authored {
    content: Content,                 // the full message and its revision `rev`
    send: Send,
    copies: Copies,
}

enum Send {
    Composing,
    Held        { due: Hold },
    Dispatching { attempt: u32, call: CallId },
    Retrying    { attempt: u32, at: Instant },
    Uncertain   { cause: Uncertainty },
    Failed      { reason: FailReason },
    Delivered   { filing: SendFiling },
    Discarded,
}

enum Hold        { Monotonic(Instant), Wall(Timestamp) } // computed by the kernel
enum HoldRequest { UndoWindow, Until(Timestamp) }        // what a Send command asks for

struct Copies {
    objects: BTreeMap<ProviderId, Observed<CopyState>>, // the latest observation of each copy (L1-kernel §4)
    op: CopyOp,
    observations: Observations,                // L1-kernel §4: Current | Unsettled { since, settle_at }
}

enum CopyState { Draft(Option<Rev>), Sent, Gone } // Draft(None): no rev header

enum CopyOp {
    Idle,
    InFlight { command: CopyCommand, attempt: u32, call: CallId },
    Backoff  { attempt: u32, at: Instant },
    Stuck    { reason: StuckReason },
}

enum CopyCommand { SaveDraft { rev: Rev }, DestroyCopy(ProviderId), FileSent }
enum StuckReason { Rejected(RejectReason), AttemptsExhausted }
```

`SendFiling` says who files the Sent copy: the provider (JMAP
`onSuccessUpdateEmail`, Gmail) or the client (an IMAP `APPEND` to Sent).
Below, the **observed draft copies** are the objects whose state is `Draft`,
and **a Sent copy is observed** when some object's state is `Sent`.

A command **may be issued** to the scope when `observations` is `Current`, or
when it is `Unsettled` and the stamp has passed `settle_at` (rule 1 of the
causal rule). A decision **may use the observations** only when they are
`Current` (rule 2).

## 3. The send machine

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

Every event is stamped with `Clocks`
([L1-kernel §4](L1-kernel.md#4-time-and-causality)); `now` below is that
stamp. Effects are emitted by the transition and persisted with it
([L1-kernel §3](L1-kernel.md#3-commit-discipline)).

| From | Event | To | Effects |
|---|---|---|---|
| — | `User(Compose { id, content })` | `Composing` | — |
| — | `User(AdoptDraft { id, row, content })` | `Composing`, `copies.objects = { row: Draft(row's rev) }` | — |
| Composing, Failed | `User(Edit { content })` | `Composing`, `rev + 1` | — |
| Composing | `User(Send { due: Some(UndoWindow) })` | `Held { Monotonic(now + undo window) }` | — |
| Composing | `User(Send { due: Some(Until(t)) })` | `Held { Wall(t) }` | — |
| Composing | `User(Send { due: None })`, commands may be issued | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Composing | `User(Send { due: None })`, before `settle_at` | `Held { Monotonic(settle_at) }` | — |
| Held | `Tick`, `due` passed, commands may be issued | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Held | `User(CancelSend)` | `Composing` | — |
| Held | `Restarted` | `Held`, a `Monotonic` due re-armed to `now + undo window` | — |
| Dispatching | `Send(Accepted { filing, readback })` | `Delivered { filing }`, readback recorded | — |
| Dispatching | `Send(NotDispatched { readback })`, `attempt < cap` | `Retrying { attempt, at: now + backoff(attempt) }`, readback recorded | — |
| Dispatching | `Send(NotDispatched)` at `cap`, or `Send(Rejected { readback })` | `Failed`, readback recorded | `Notify` |
| Dispatching | `Send(Unknown)`, an answer that does not fit, or `Restarted` | `Uncertain`; the scope becomes `Unsettled` | `Notify` |
| Retrying | `Tick`, `at` passed, commands may be issued | `Dispatching { attempt + 1 }` | `Execute(Send)` |
| Retrying | `Restarted` | `Retrying { at: now + backoff(attempt) }` | — |
| Uncertain, Failed | `User(RetrySend)`, commands may be issued | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Retrying, Uncertain, Failed, Discarded | a Sent copy is observed ([§4](#4-copies)) | `Delivered { filing: Provider }` | — |
| Composing, Uncertain, Failed | `User(Discard)` | `Discarded` | — |

A `Tick` row whose deadline has passed while the scope is still before
`settle_at` waits; `next_deadline()` reports the later of the two.
`RetrySend` before `settle_at` is rejected with the time it becomes possible.

`AdoptDraft` is rejected when the row is not a draft copy, when its
`authored_local_id` names a different id, or when it is already a copy of
another live entity. Its rev is the row's `authored_rev`, absent if the row
has none.

`Execute(Send)` carries the content and the derived `Message-ID`. It touches
no draft copy the reconciler made. On JMAP the adapter creates the email in
Drafts and submits it with `onSuccessUpdateEmail` moving it to Sent, and the
outcome's readback reports where that email ended up: in Sent on `Accepted`,
still in Drafts (a draft copy without a rev) on a refusal. On an unknown
outcome nobody knows, so the scope is `Unsettled` and nothing acts on that
email until a cycle that started after `settle_at` shows where it is.

While in Drafts, that email is a draft copy like any other (§4 rule 2). This
is deliberate, and it is safe for two reasons: once the send is answered, the
readback's observation outranks any older fetch that still shows the email in
Drafts; and while the answer is unknown, the scope is unsettled, so nothing
destroys it.

The `Delivered` row on an observed Sent copy is monotonic evidence: a Sent
copy carrying our `Message-ID` proves delivery whatever the send machine
believed, so it needs no `Current` witness. It is evaluated after every step,
so it fires as soon as both the state and the observation hold, whichever
came first. That includes `Discarded`: discarding an uncertain send that
turns out to have been delivered shows it as sent, because it was.

The row does not apply to `Dispatching`. A Sent copy seen while a dispatch is
in flight may belong to an earlier attempt (the user retried an uncertain
send that had in fact gone out), and the call in flight may still create its
own email. Leaving `Dispatching` would forget that call, and the model
checker found both outcomes: the new email destroyed as a draft copy while it
became the Sent copy, and an entity retiring around a send still in flight.
So the dispatch's answer resolves the call first, and the row fires from
whatever state the answer leaves.

A user `RetrySend` is a new decision to send and starts a fresh attempt
budget. Every attempt carries the same `Message-ID`. The undo window, the
attempt cap, the backoff schedule, and the settle bound `T` are shell
configuration passed to `step`; the caps are finite. A send never retries
automatically after `Uncertain`.

## 4. Copies

**Observing.** Rows reach an entity from remote deltas
([L2-sync §4](L2-sync.md#4-applying)) and from readbacks. Each row is
classified against the live entities by exact lookup, with the roles of its
mailboxes resolved by the shell, in this order:

1. a **Sent copy** of `L`: the row is in the Sent mailbox, has no `$draft`,
   and its `Message-ID` is `L`'s;
2. a **draft copy** of `L`: the row has the `$draft` keyword or is in the
   Drafts mailbox, and its `authored_local_id` is `L`, its `Message-ID` is
   `L`'s, or its id is already recorded as one of `L`'s draft copies (an
   adopted foreign draft has no headers of ours). Its rev is `authored_rev`,
   absent if the header is missing;
3. any other row is not a copy, including a message the user sent to
   themselves and received in Inbox.

Each classified row is recorded in `copies.objects` as `Draft(rev)` or
`Sent`, stamped with the row's `Seq`. A removal or an id absent from a
`CompleteIdSet` of its scope, for an id already recorded, and a recorded id
that now classifies as neither, are recorded as `Gone`; ids never recorded
stay unrecorded, so unrelated mail does not grow the map. A readback's
present and removed objects are recorded the same way, stamped with the `Seq`
of the outcome, removals always. Every record obeys the ordering rule of
[L1-kernel §4](L1-kernel.md#observations-and-causality): it replaces the
object's current record only if its `Seq` is greater, or equal and delivered
later within the same cycle. A `Gone` record is
dropped once a cycle that started after it completes. Observation runs in
every state of `send`, `op`, and `observations`, so sync may show a copy
before the command that created it answers.

**Settling.** `observations` follows the causal rule:

| From | Event | To |
|---|---|---|
| any | an unknown outcome of a copy command or of the send | `Unsettled { since: call, settle_at: now + T }`, never earlier than an existing `settle_at` |
| any | `Restarted` with a copy command or the send in flight, or while `Unsettled` | `Unsettled { since: restart, settle_at: now + T }`; a pre-crash `settle_at` is replaced, not compared |
| Unsettled | a cycle that started at or after `settle_at` completes | `Current` |

**Desired copies** are a function of `send` and `content.rev`:

| `send` | Draft copies | Sent copy |
|---|---|---|
| Composing, Uncertain, Failed | exactly one, at `content.rev` | — |
| Held, Dispatching, Retrying | as they are: no copy command is issued | — |
| Delivered (client files) | none | one |
| Delivered (provider files) | none | — (awaited, never created) |
| Discarded | none | — |

**Reconciling** is a pure function of the desired copies and a `Current`
witness for the observed ones. It runs after every step for every entity
whose `op` is `Idle` and whose observations are `Current`, and returns at
most one command, chosen in this order:

1. a draft copy is wanted at `content.rev` and none is observed at that rev:
   `SaveDraft { rev }`, which carries the content;
2. an observed draft copy is not wanted (any copy when none is wanted; any
   copy at another rev, or a second copy at the wanted rev, otherwise):
   `DestroyCopy` of the lowest such id;
3. a Sent copy is wanted and none is observed: `FileSent`;
4. otherwise nothing: the copies have converged.

Every choice is a decision on absence ("none is observed") or on a mutable
property ("is a draft copy"), which is why reconcile needs the witness.
Saving before destroying means a draft that has been saved always has a copy
on the provider. A Sent copy is never destroyed.

**The copy op.** One copy command is in flight per entity at a time, so a
save can never race a destroy of the same message.

| From | Event | To | Effects |
|---|---|---|---|
| Idle | reconcile returns `command` | `InFlight { command, attempt: 1 }` | `Execute(command)` |
| InFlight | `Copy(Done { readback })` that answers `command` | `Idle`, readback recorded | — |
| InFlight | `Copy(NotApplied)`, `attempt < cap` | `Backoff { attempt, at: now + backoff(attempt) }` | — |
| InFlight | `Copy(NotApplied)` at `cap` | `Stuck { AttemptsExhausted }` | `Notify` |
| InFlight | `Copy(Rejected { reason })` | `Stuck { Rejected(reason) }` | `Notify` |
| InFlight | `Copy(Unknown)`, an answer that does not fit, or `Restarted` | `Idle`; the scope becomes `Unsettled` | — |
| Backoff | `Tick`, `at` passed, observations `Current` | `InFlight { reconcile's command, attempt + 1 }`, or `Idle` if it returns none | `Execute(command)` |
| Backoff | `Tick`, `at` passed, observations `Unsettled` | `Idle` | — |
| Backoff | `Restarted` | `Backoff { at: now + backoff(attempt) }` | — |
| Stuck | `User(RetryCopy)`, `User(Edit)`, or `Restarted` | `Idle` | — |

`Done` carries what the command did: `SaveDraft { rev }` reads back the new
copy with that rev, `DestroyCopy` reads back the id it removed (a copy that
was already gone counts as removed), and `FileSent` reads back the Sent
copy. A save that lands twice leaves an extra copy, and step 2 removes it.

## 5. Base copies and the view

The view shows the **entity**, never its copies. A base row classified as a
copy of a live entity is hidden, and the entity's row is shown in its place.
This rule replaces tombstones for authored mail. When the entity retires, its
Sent copy becomes the visible row.

A draft copy whose `authored_local_id` names no entity, whether written by
another device or left behind by an older build, is ordinary base mail.
Opening it for editing sends `AdoptDraft` with the base row and its parsed
content, and the kernel creates an entity with that `LocalId` whose
`copies.objects` holds the row.

| `send` | Drafts | Sent | Needs attention | Editable | Cancelable |
|---|---|---|---|---|---|
| Composing | yes | — | — | yes | — |
| Held | yes, marked "sending in …" | — | — | — | yes |
| Dispatching, Retrying | — | yes | — | — | — |
| Uncertain | — | yes | yes: retry or discard | — | — |
| Failed | yes, marked failed | — | yes: retry or discard | yes | — |
| Delivered | — | yes | — | — | — |
| Discarded | — | — | — | — | — |

The entity's row is rendered from `content` until retirement. A `Stuck` copy
op adds a "not saved to the server" mark and a `RetryCopy` action; the words
are safe locally either way.

## 6. Retirement

An entity retires when its send is `Delivered` or `Discarded`, its op is
`Idle`, its observations are `Current`, and reconciling returns nothing,
which for a delivered message means a Sent copy is observed. "Nothing is
left" is a decision on absence, so retirement needs the same witness as
reconcile. Retirement is `Adopted` for a delivered message and `Destroyed`
for a discarded one ([L2-intents §4](L2-intents.md#4-retirement)), reported
in `Step.retired`. On `Adopted`, intents still targeting `Authored(L)` are
retargeted to `Remote(sent)`.

A discarded entity whose op is `Stuck` retires when the user dismisses the
notice; the copy that could not be removed then shows as ordinary mail.

## 7. Open questions

- **Concurrent edits from two devices.** A copy of ours edited on another
  device and saved with our headers but another rev is not wanted, and step 2
  removes it (last writer wins, axiom P7). Merging is out of scope until
  there is a second client that edits drafts.
- **Edit after `Failed`.** The `Message-ID` does not change across edits, so a
  Sent copy of an earlier attempt that `Rejected` wrongly reported would mark
  the edited message `Delivered`. That needs a provider breaking axiom P3;
  revisit if one is found.
- **Cap, backoff, and settle-bound numbers** are shell configuration; the
  kernel only requires that the caps are finite and that `T` satisfies P4.

## 8. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| local-id-stable | MUST | An authored message keeps one `LocalId` from compose until retirement; no code rewrites it. |
| local-id-backend-minted | MUST | Only the backend mints `LocalId`s, at random. |
| local-id-recoverable | MUST | Any copy's entity is recoverable from base alone (`authored_local_id` or `Message-ID`), with no side table. |
| message-id-stable | MUST | Every dispatch attempt of one authored message carries the same `Message-ID`, built by the one vocabulary function. |
| held-is-state | MUST | A held send is the `Held` state; leaving it is a `Tick` or `CancelSend` transition. |
| hold-from-stamp | MUST | A monotonic hold is computed from the event stamp; no command carries an `Instant`. |
| cancel-only-held | MUST | `CancelSend` is accepted only in `Held`. |
| restart-in-flight-uncertain | MUST | `Restarted` moves `Dispatching` to `Uncertain`; a send in flight at a crash is never re-dispatched without a user `RetrySend`. |
| restart-rearms | MUST | `Restarted` re-arms every monotonic deadline from the restart's stamp. |
| not-dispatched-only-retries | MUST | Automatic retry (`Retrying`) follows only a `NotDispatched` outcome (axiom P3). |
| retries-are-separate | MUST | `RetrySend` acts only on the send machine and `RetryCopy` only on a stuck copy op. |
| copy-proves-delivery | MUST | An observed Sent copy moves `Retrying`, `Uncertain`, `Failed`, or `Discarded` to `Delivered`, without a `Current` witness; `Dispatching` waits for its answer. |
| copy-records-ordered | MUST | A copy's record changes only to an observation with a greater `Seq`; a fetch older than a readback never reclassifies the copy. |
| copies-reconciled | MUST | Every copy command is chosen by the reconcile function from desired copies and a `Current` witness; no transition of `send` issues one. |
| one-copy-op | MUST | At most one copy command per entity is in flight. |
| save-before-destroy | MUST | While a draft copy is wanted, the last observed draft copy is not destroyed before a copy at the current rev is observed. |
| sent-copy-kept | MUST | No command destroys a Sent copy. |
| copies-converge | MUST | With a healthy provider, advancing ticks, and completing sync cycles, observed copies equal desired copies within a bounded number of steps. |
| entity-over-copies | MUST | A base row classified as a copy of a live entity is never visible; the entity's row is. |
| words-never-dropped | MUST | `content` is retained until retirement; only `Discard` leads to its removal. |
| retire-when-converged | MUST | An entity retires only from `Delivered` or `Discarded` with an idle op, `Current` observations, and converged copies, or by dismissal of a stuck discard. |
