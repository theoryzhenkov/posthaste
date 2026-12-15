---
title: "Authored mail (L2)"
scope: L2
summary: "The lifecycle of mail the user writes: one LocalId for the message's whole life, one state machine from Draft through Held, Sending, Delivered, and Filed (or Uncertain, Failed, Discarded), the full transition table with effects, and the view rules that place each state in Drafts or Sent."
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

A message the user writes is one **entity** with one identity and one state
machine, from the first keystroke until its Sent copy is synced. Saving,
scheduling, sending, retrying, and discarding are transitions of that
entity. Sending does not "consume" a separate draft: the draft *is* the
message being sent, in a later state.

## 1. Identity

The backend mints a `LocalId` when a compose session starts and returns it
to the caller. The frontend never mints message identity. The `LocalId` never
changes, and every reference to the message — from the UI, from intents
queued against it, from scripts — uses it.

The `LocalId` travels to the provider in two places, so it can be recovered
from base alone:

- every saved draft copy carries it in the `X-Posthaste-Draft-Id` header;
- the sent message's `Message-ID` is derived from it, deterministically, so
  every dispatch attempt of the same message carries the same `Message-ID`.

Sync projects both into indexed base columns: the draft header into
`authored_local_id`, the `Message-ID` verbatim. Matching a provider copy to
its entity is an exact lookup on those columns.

Provider ids are attributes of state. A saved draft records the provider id
of its current copy (`SaveState::Saved { copy }`); a filed message records
the id of its Sent copy (`Filed { sent }`). When IMAP assigns a new UID on
each save, the state is updated; the identity is not.

## 2. States

```rust
enum Authored {
    Draft     { content: Draft, save: SaveState },
    Held      { content: Draft, save: SaveState, due: Due },
    Sending   { content: Draft, draft_copy: Option<ProviderId>, attempt: u32, call: CallId },
    Retrying  { content: Draft, draft_copy: Option<ProviderId>, attempt: u32, at: Instant },
    Uncertain { content: Draft, draft_copy: Option<ProviderId>, cause: Uncertainty },
    Failed    { content: Draft, draft_copy: Option<ProviderId>, reason: FailReason },
    Delivered { content: Draft, filing: SendFiling },
    Filed     { sent: ProviderId },
    Discarded { pending_destroy: Option<(ProviderId, CallId)> },
}

enum SaveState {
    Unsaved,
    Saving { rev: u32, copy: Option<ProviderId>, call: CallId },
    Saved  { rev: u32, copy: ProviderId },
}

enum Due { Monotonic(Instant), Wall(Timestamp), Now }
```

`content` carries the full message and a revision counter `rev`. A save is
current when `SaveState::Saved.rev == content.rev`.

| State | Drafts | Sent | Needs attention | Editable | Cancelable |
|---|---|---|---|---|---|
| Draft | yes | — | — | yes | — |
| Held | yes, marked "sending in …" | — | — | — | yes |
| Sending, Retrying | — | yes, provisional | — | — | — |
| Uncertain | — | yes, provisional | yes: retry or discard | — | — |
| Failed | yes, marked failed | — | yes: retry or discard | yes | — |
| Delivered | — | yes, provisional | — | — | — |
| Filed | — | yes, from base | — | — | — |
| Discarded | — | — | — | — | — |

A provisional Sent row is rendered from `content`. When the entity reaches
`Filed`, base serves the row.

## 3. Transitions

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

Effects in the last column are emitted by the transition and persisted with
it ([L1-kernel §3](L1-kernel.md#3-commit-discipline)).

| From | Event | To | Effects |
|---|---|---|---|
| — | `User(Compose)` | `Draft { save: Unsaved }` | — |
| Draft | `User(Edit)` | Draft, `rev + 1` | `Execute(SaveDraft)` if not `Saving` |
| Draft (`Saving`) | `Provider(SaveOk { copy })` | Draft, `Saved { copy }` | `Execute(SaveDraft)` again if `rev` moved on meanwhile |
| Draft (`Saving`) | `Provider(SaveFailed)` | Draft, previous save state | `Execute(SaveDraft)` after backoff on transient; `Notify` on permanent |
| Draft | `User(Send { due })` | `Held { due }` | — (`Due::Now` goes straight to `Sending`) |
| Held | `Tick` with `due` passed | `Sending { attempt: 1 }` | `Execute(Send)` |
| Held | `User(CancelSend)` | Draft | — |
| Sending | `Provider(Accepted { filing })` | `Delivered { filing }` | — |
| Sending | `Provider(NotDispatched)` (transient, provably not sent) | `Retrying { at }` | — |
| Retrying | `Tick` with `at` passed | `Sending { attempt + 1 }` | `Execute(Send)` |
| Sending | `Provider(Uncertain)` | `Uncertain` | `Notify` |
| Sending | `Restarted` | `Uncertain` | `Notify` |
| Sending | `Provider(Rejected)` (permanent), or attempt cap reached | `Failed` | `Notify` |
| Uncertain | `User(Retry)` | `Sending { attempt + 1 }` | `Execute(Send)` (same `Message-ID`) |
| Failed | `User(Retry)` | `Sending { attempt + 1 }` | `Execute(Send)` |
| Failed | `User(Edit)` | Draft | `Execute(SaveDraft)` |
| Uncertain, Delivered | `Remote(SentCopySeen { sent })` | `Filed { sent }` | — |
| Draft, Failed, Uncertain | `User(Discard)` | `Discarded` | `Execute(DestroyDraft)` if a provider copy exists |
| Discarded | `Provider(DestroyOk)` | entity retired | — |
| Filed | `Remote` base contains `sent` | entity retired | — |

`Execute(Send)` carries the content, the deterministic `Message-ID`, and
`draft_copy`, the saved draft's provider id if there is one. The adapter
disposes of the draft copy inside the same provider command. On JMAP the
draft email itself becomes the Sent copy (`onSuccessUpdateEmail` moves it to
Sent and clears `$draft`). On IMAP the adapter appends the Sent copy and
removes the draft copy. Either way, disposal is part of the send, owned by
the transition into `Delivered`; nothing else removes a draft that was sent.

`SentCopySeen` takes an `Uncertain` send straight to `Filed`. A Sent copy
carrying our `Message-ID` is proof of delivery, so the uncertainty resolves
without asking the user.

## 4. Base copies

Base may hold provider copies that belong to an entity: the draft copy in
Drafts (matched by `authored_local_id`) and, after sending, the Sent copy
(matched by `Message-ID`). The view shows the **entity**, never its copies.
A base row whose `authored_local_id` names a live entity is hidden, and the
entity's row is shown in its place. This rule replaces tombstones for
authored mail. A draft copy left on the provider after a send or discard is
invisible because its entity says so, and sync removes it when the provider
does.

A base draft copy whose `authored_local_id` names no entity — one written by
another device, or left behind by an older build — is shown as ordinary base
mail. Opening it for editing adopts it: the shell sends `AdoptDraft`
carrying the base row, and the kernel creates an entity with that `LocalId`
in state `Draft { save: Saved { copy } }`.

## 5. Open questions

- **Concurrent edits from two devices.** When the provider copy of a saved
  draft changes remotely while the entity is `Draft`, the next local save
  replaces it (last writer wins). Merging is out of scope until there is a
  second client that edits drafts.
- **Attempt cap and backoff numbers** for `Retrying` and for draft saves are
  shell configuration; the kernel only requires that the cap is finite.

## 6. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| local-id-stable | MUST | An authored message keeps one `LocalId` from compose until retirement; no code rewrites it. |
| local-id-backend-minted | MUST | Only the backend mints `LocalId`s. |
| local-id-recoverable | MUST | The `LocalId` of any provider copy is recoverable from base alone (draft header or `Message-ID` column), with no side table. |
| message-id-stable | MUST | Every dispatch attempt of one authored message carries the same `Message-ID`. |
| held-is-state | MUST | A held send is the `Held` state; leaving it is a `Tick` or `CancelSend` transition. |
| cancel-only-held | MUST | `CancelSend` is accepted only in `Held`. |
| restart-in-flight-uncertain | MUST | `Restarted` moves `Sending` to `Uncertain`; a send in flight at a crash is never re-dispatched without a user `Retry`. |
| not-dispatched-only-retries | MUST | Automatic retry (`Retrying`) follows only a `NotDispatched` outcome, which the adapter may report only when the provider provably did not receive the message. |
| disposal-in-send | MUST | A sent message's draft copy is disposed of by the send command itself; no other path removes it. |
| entity-over-copies | MUST | A base row whose `authored_local_id` names a live entity is never visible; the entity's row is. |
| copy-proves-delivery | MUST | `SentCopySeen` resolves `Uncertain` to `Filed`. |
| words-never-dropped | MUST | `content` is retained in every state before `Delivered`; only `Discard` removes it. |
