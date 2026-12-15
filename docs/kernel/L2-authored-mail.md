---
title: "Authored mail (L2)"
scope: L2
summary: "The lifecycle of mail the user writes: one LocalId for the message's whole life, the words held locally, one at-most-once send machine, and provider copies (draft and Sent) converged by a reconciler that compares desired copies with observed ones. Covers identity, the send machine, copy reconciliation, base copies and the view, and retirement."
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
  reconciler compares the copies the entity wants with the copies sync has
  observed and issues one command at a time until they match.

The split keeps the two kinds of provider work apart. A send cannot be
repeated safely, so every step of it is a transition. A copy can be repeated
and checked, so it converges: a lost answer, a crash, or a copy that sync
shows early is corrected by the next observation instead of stranding a
state.

## 1. Identity

The backend mints a `LocalId` when a compose session starts and returns it
to the caller. The frontend never mints message identity. The `LocalId` never
changes, and every reference to the message, from the UI, from intents
queued against it, and from scripts, uses it.

The identity travels with every copy, so a copy names its owner by itself:

- every draft copy carries `X-Posthaste-Draft-Id: <LocalId>` and
  `X-Posthaste-Draft-Rev: <rev>`, the content revision it holds;
- the sent message's `Message-ID` is derived from the `LocalId` by one
  function in the vocabulary crate, so every dispatch attempt and every draft
  copy of the message carries the same `Message-ID`. The Draft-Id and
  Draft-Rev headers are not sent to recipients.

Sync projects these into indexed base columns: `authored_local_id`,
`authored_rev`, and the `Message-ID` verbatim. Matching a copy to its entity
is an exact lookup on those columns.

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

enum Hold { Monotonic(Instant), Wall(Timestamp) }

struct Copies {
    drafts: BTreeMap<ProviderId, Option<u32>>, // observed draft copies and their rev (None: no rev header)
    sent: Option<ProviderId>,                  // the observed Sent copy
    op: CopyOp,
}

enum CopyOp {
    Settled,                                   // every issued command has a known result
    InFlight     { command: CopyCommand, attempt: u32, call: CallId },
    Backoff      { attempt: u32, at: Instant },
    AwaitingSync { after: Cycle },             // a result is unknown; wait for a fresh observation
    Stuck        { reason: RejectReason },
}

enum CopyCommand { SaveDraft, DestroyCopy(ProviderId), FileSent }
```

`SendFiling` says who files the Sent copy: the provider (JMAP
`onSuccessUpdateEmail`, Gmail) or the client (an IMAP `APPEND` to Sent).

## 3. The send machine

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

Every event is stamped with `Clocks` ([L1-kernel §4](L1-kernel.md#4-time));
`now` below is that stamp. Effects are emitted by the transition and persisted
with it ([L1-kernel §3](L1-kernel.md#3-commit-discipline)).

| From | Event | To | Effects |
|---|---|---|---|
| — | `User(Compose { id, content })` | `Composing` | — |
| — | `User(AdoptDraft { id, row })` | `Composing`, `copies.drafts = { row }` | — |
| Composing, Failed | `User(Edit { content })` | `Composing`, `rev + 1` | — |
| Composing | `User(Send { due: Some(hold) })` | `Held { due: hold }` | — |
| Composing | `User(Send { due: None })` | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Held | `Tick`, `due` passed | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Held | `User(CancelSend)` | `Composing` | — |
| Held | `Restarted` | `Held`, a `Monotonic` due re-armed to `now + undo window` | — |
| Dispatching | `Send(Accepted { filing })` | `Delivered { filing }` | — |
| Dispatching | `Send(NotDispatched)`, `attempt < cap` | `Retrying { attempt, at: now + backoff(attempt) }` | — |
| Dispatching | `Send(NotDispatched)` at `cap`, or `Send(Rejected)` | `Failed` | `Notify` |
| Dispatching | `Send(Uncertain)` or `Restarted` | `Uncertain` | `Notify` |
| Retrying | `Tick`, `at` passed | `Dispatching { attempt + 1 }` | `Execute(Send)` |
| Retrying | `Restarted` | `Retrying { at: now + backoff(attempt) }` | — |
| Uncertain, Failed | `User(Retry)` | `Dispatching { attempt: 1 }` | `Execute(Send)` |
| Dispatching, Retrying, Uncertain, Failed | a Sent copy is observed ([§4](#4-copies)) | `Delivered { filing: Provider }` | — |
| Composing, Uncertain, Failed | `User(Discard)` | `Discarded` | — |

`Execute(Send)` carries the content and the derived `Message-ID`. It touches
no draft copy; disposing of drafts is the reconciler's job once the send is
`Delivered`. On JMAP the adapter creates the email in Drafts and submits it
with `onSuccessUpdateEmail` moving it to Sent; if the submission fails, the
created email is a draft copy without a rev and the reconciler removes it.

A Sent copy carrying our `Message-ID` proves delivery, whatever the send
machine believed: an answer that was lost, a `NotDispatched` or `Rejected`
that was wrong. The send becomes `Delivered`, and a dispatch answer that
arrives afterwards is superseded ([L1-kernel §2](L1-kernel.md#2-the-step-contract)).

A user `Retry` is a new decision to send and starts a fresh attempt budget.
Every attempt carries the same `Message-ID`. The undo window, the attempt cap,
and the backoff schedule are shell configuration passed to `step`; the cap is
finite. A send never retries automatically after `Uncertain`.

## 4. Copies

**Observing.** While applying a remote delta ([L2-sync §4](L2-sync.md#4-applying)),
each row is classified against the live entities by exact lookup. The shell
resolves the roles of the row's mailboxes, the same way it resolves
`BaseFacts`.

- A **draft copy** of entity `L`: the row has the `$draft` keyword or is in
  the Drafts mailbox, and its `authored_local_id` is `L` or its `Message-ID` is
  `L`'s. Its rev is `authored_rev`, absent if the header is missing.
- A **Sent copy** of `L`: the row is in the Sent mailbox, has no `$draft`, and
  its `Message-ID` is `L`'s.
- Any other row is ordinary mail, including a message the user sent to
  themselves and received in Inbox.

Upserts add to `copies.drafts` or set `copies.sent`. Removals, and ids absent
from a `CompleteIdSet` of their scope, remove them. Observation runs in every
state of `send` and `op`. Recording an id that is already known is a no-op, so
sync may show a copy before the command that created it answers.

**Desired copies** are a function of `send` and `content.rev`:

| `send` | Draft copies | Sent copy |
|---|---|---|
| Composing, Uncertain, Failed | exactly one, at `content.rev` | — |
| Held, Dispatching, Retrying | as they are: no copy command is issued | — |
| Delivered (client files) | none | one |
| Delivered (provider files) | none | — (awaited, never created) |
| Discarded | none | — |

**Reconciling** is a pure function, run after every step for every entity
whose `op` is `Settled`. It returns at most one command, chosen in this
order:

1. a draft copy is wanted at `content.rev` and none is observed at that rev:
   `SaveDraft`, which carries the content and `rev`;
2. an observed draft copy is not wanted (any copy when none is wanted; any
   copy at another rev, or a second copy at the wanted rev, otherwise):
   `DestroyCopy` of the lowest such id;
3. a Sent copy is wanted and none is observed: `FileSent`;
4. otherwise nothing: the copies have converged.

Saving before destroying means a draft that has been saved always has a copy
on the provider. A Sent copy is never destroyed.

**The copy op.** One copy command is in flight per entity at a time, so a
save can never race a destroy of the same message.

| From | Event | To | Effects |
|---|---|---|---|
| Settled | reconcile returns `command` | `InFlight { command, attempt: 1 }` | `Execute(command)` |
| InFlight | `Copy(Done { readback })` | `Settled`, readback recorded as an observation | — |
| InFlight | `Copy(NotApplied)`, `attempt < cap` | `Backoff { attempt, at: now + backoff(attempt) }` | — |
| InFlight | `Copy(NotApplied)` at `cap`, or `Copy(Rejected)` | `Stuck` | `Notify` |
| InFlight | `Copy(Unknown)` or `Restarted` | `AwaitingSync { after: next cycle }` | — |
| Backoff | `Tick`, `at` passed | `InFlight { reconcile's command, attempt + 1 }`, or `Settled` if it returns none | `Execute(command)` |
| Backoff | `Restarted` | `Backoff { at: now + backoff(attempt) }` | — |
| AwaitingSync | a cycle that started at or after `after` completes | `Settled` | — |
| Stuck | `User(Retry)`, `User(Edit)`, or `Restarted` | `Settled` | — |

`Done` carries what the command did: `SaveDraft` returns the new copy's id and
rev, `DestroyCopy` returns the id it removed (a copy that was already gone
counts as removed), and `FileSent` returns the Sent copy's id. A command whose
result is unknown is never repeated on a stale observation: the op waits for a
sync cycle that started after the uncertainty ([L2-sync §5](L2-sync.md#5-cycles)).
A save that lands twice leaves an extra copy, and step 2 removes it.

## 5. Base copies and the view

The view shows the **entity**, never its copies. A base row classified as a
copy of a live entity is hidden, and the entity's row is shown in its place.
This rule replaces tombstones for authored mail. When the entity retires, its
Sent copy becomes the visible row.

A draft copy whose `authored_local_id` names no entity, whether written by
another device or left behind by an older build, is ordinary base mail.
Opening it for editing sends `AdoptDraft` with the base row, and the kernel
creates an entity with that `LocalId` whose `copies.drafts` holds the row.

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
op adds a "not saved to the server" mark and a retry action; the words are
safe locally either way.

## 6. Retirement

An entity retires when its send is `Delivered` or `Discarded`, its op is
`Settled`, and reconciling returns nothing, which for a delivered message
means a Sent copy is observed. Retirement is `Adopted` for a delivered
message and `Destroyed` for a discarded one
([L2-intents §4](L2-intents.md#4-retirement)). On `Adopted`, intents still
targeting `Authored(L)` are retargeted to `Remote(sent)`.

A discarded entity whose op is `Stuck` retires when the user dismisses the
notice; the copy that could not be removed then shows as ordinary mail.

## 7. Open questions

- **Concurrent edits from two devices.** A copy of ours edited on another
  device and saved with our headers but another rev is not wanted, and step 2
  removes it (last writer wins). Merging is out of scope until there is a
  second client that edits drafts.
- **Edit after `Failed`.** The `Message-ID` does not change across edits, so a
  Sent copy of an earlier attempt that `Rejected` wrongly reported would mark
  the edited message `Delivered`. This needs a provider that lies about
  rejection; revisit if one is found.
- **Cap and backoff numbers** for sends and copy commands are shell
  configuration; the kernel only requires that the caps are finite.

## 8. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| local-id-stable | MUST | An authored message keeps one `LocalId` from compose until retirement; no code rewrites it. |
| local-id-backend-minted | MUST | Only the backend mints `LocalId`s. |
| local-id-recoverable | MUST | Any copy's entity is recoverable from base alone (`authored_local_id` or `Message-ID`), with no side table. |
| message-id-stable | MUST | Every dispatch attempt of one authored message carries the same `Message-ID`, built by the one vocabulary function. |
| held-is-state | MUST | A held send is the `Held` state; leaving it is a `Tick` or `CancelSend` transition. |
| cancel-only-held | MUST | `CancelSend` is accepted only in `Held`. |
| restart-in-flight-uncertain | MUST | `Restarted` moves `Dispatching` to `Uncertain`; a send in flight at a crash is never re-dispatched without a user `Retry`. |
| restart-rearms | MUST | `Restarted` re-arms every monotonic deadline from the restart's clock; no deadline from before the crash is compared with a monotonic reading taken after it. |
| not-dispatched-only-retries | MUST | Automatic retry (`Retrying`) follows only a `NotDispatched` outcome, which the adapter may report only when the provider provably did not receive the message. |
| copy-proves-delivery | MUST | An observed Sent copy moves `Dispatching`, `Retrying`, `Uncertain`, or `Failed` to `Delivered`. |
| copies-reconciled | MUST | Every copy command is chosen by the reconcile function from desired and observed copies; no transition of `send` issues one. |
| one-copy-op | MUST | At most one copy command per entity is in flight. |
| no-repeat-on-stale | MUST | After a copy command's result is unknown, no copy command is issued for that entity until a sync cycle that started after it completes. |
| save-before-destroy | MUST | While a draft copy is wanted, the last observed draft copy is not destroyed before a copy at the current rev is observed. |
| sent-copy-kept | MUST | No command destroys a Sent copy. |
| copies-converge | MUST | With a healthy provider, advancing ticks, and completing sync cycles, observed copies equal desired copies within a bounded number of steps. |
| entity-over-copies | MUST | A base row classified as a copy of a live entity is never visible; the entity's row is. |
| words-never-dropped | MUST | `content` is retained until retirement; only `Discard` leads to its removal. |
| retire-when-converged | MUST | An entity retires only from `Delivered` or `Discarded` with a settled op and converged copies, or by dismissal of a stuck discard. |
