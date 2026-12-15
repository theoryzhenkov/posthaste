---
title: "Authored mail (L2)"
scope: L2
summary: "The send unit: mail the user writes, held locally under one LocalId from the first keystroke until its Sent copy arrives in base. Covers identity, the authored state, the send machine (the only edge-triggered machine in the core), delivery evidence, retirement, the view, and the seam for a later draft-sync unit."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-port
dependents:
  - path: docs/kernel/L2-planner
  - path: docs/kernel/L2-driver
  - path: docs/backend/L2-optimism
  - path: docs/eph/DEVIATION-L2-kernel
---

# Authored mail

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

A message the user writes is not a set change on an existing message, so it
does not go through the planner. It is one **authored entity** in its own
fixed-function unit, `posthaste-send`, from the first keystroke until base
shows its Sent copy. Its words live only on this device: drafts are local in
the core. Syncing drafts to the provider is a later unit
([§7](#7-the-draft-sync-seam)).

Sending is the one thing in the core that cannot be repeated safely, so it
is the one explicit state machine.

## 1. Identity

The backend mints a `LocalId` at random when a compose session starts and
returns it to the caller. The frontend never mints message identity. The
`LocalId` never changes, and every reference to the message uses it.

The send's `Message-ID` is derived from the `LocalId` by one function in the
vocabulary crate. Every send attempt of the message carries the same one,
and nothing else the core writes carries it (promise A6,
[L2-port §2](L2-port.md#2-promises)). That is what makes a Sent copy with it
evidence of delivery, and what lets the adapter's ensure check find an
earlier delivery.

## 2. State

```rust
struct Authored {
    local: LocalId,
    content: Content,          // the full message; attachments by local blob reference
    rev: Rev,                  // bumped by every edit
    send: SendState,
}

enum SendState {
    Composing,
    Held      { due: Hold, attempt: u32 },
    Sending   { attempt: u32 },
    Uncertain,
    Failed    { reason: FailReason },
    Delivered,
}

enum Hold { Monotonic(Instant), Wall(Timestamp) }
enum When { UndoWindow, At(Timestamp), Now }      // what a Send command asks for
```

`Held` is the outbox. A message waits there for its undo window, its
scheduled time, a retry backoff, or the account coming back online, and it
can be cancelled and edited until the driver claims it.

## 3. The send machine

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

`now` is the `Clocks` stamp of the transaction. "Claim" and "settle" are the
driver's transactions ([L2-driver §2](L2-driver.md#2-the-loop)); "evidence"
means base shows a Sent copy ([§4](#4-delivery-evidence)).

| From | Event | To |
|---|---|---|
| — | `Compose { content }` | `Composing`, rev 1 |
| Composing, Failed | `Edit { content, rev }` with the current `rev` | `Composing`, `rev + 1` |
| Composing, Failed | `Send { when }` | `Held { due, attempt: 0 }`: `UndoWindow` → `Monotonic(now + undo)`, `At(t)` → `Wall(t)`, `Now` → `Monotonic(now)` |
| Held | `CancelSend` | `Composing` |
| Held | claim, `due` passed | `Sending { attempt + 1 }`, command `Send` |
| Sending | settle `Accepted` | `Delivered` |
| Sending | settle `NotDispatched`, `attempt < cap` | `Held { Monotonic(now + backoff(attempt)), attempt }` (`backoff(n)`: the delay after the `n`-th failure) |
| Sending | settle `NotDispatched` at `cap`, or `Rejected` | `Failed`, notice |
| Sending | settle `Unknown`, or a journal row found at restart | `Uncertain`, notice |
| Uncertain, Failed | `RetrySend` | `Held { Monotonic(now), attempt: 0 }` |
| Composing, Uncertain, Failed | `Discard` | removed (`Destroyed`) |
| Held, Uncertain, Failed | claim, evidence | `Delivered` |
| Delivered | claim, evidence | removed (`Adopted`, [§5](#5-retirement)) |
| Held | restart | a `Monotonic` due becomes `now + undo window` |

When several messages are ready at one claim, the earliest due goes first,
then the lowest `LocalId`.

Any other event is rejected and changes nothing. An `Edit` with a stale
`rev` is rejected, so two windows editing one draft cannot overwrite each
other silently.

**Retrying is safe on the server's word, not ours.** `RetrySend` after
`Uncertain` moves the message back to the outbox. When it is claimed, the
`Send` command's ensure check asks the server whether a message with this
`Message-ID` is already in Sent; if so, the outcome is `Accepted` and
nothing is sent again ([L2-port §6](L2-port.md#6-commands-and-outcomes)). On
JMAP the check is exact, because the provider is read-your-writes. On Gmail
a Sent copy that the server has not yet made visible would be missed, and
the retry could send twice. The user chose to retry, the window is small,
and SMTP offers nothing better.

The undo window, the attempt cap, and the backoff schedule are shell
configuration; the caps are finite. A send is never repeated automatically
after `Uncertain`.

## 4. Delivery evidence

A base message is a **Sent copy** of an authored message when it is in the
mailbox whose role is Sent, has no `$draft`, and carries the authored
message's `Message-ID`. By promise A6 that can only happen after the
provider accepted the send, and a Sent copy cannot later become untrue, so
evidence needs no ordering check: whenever base shows it, the message was
delivered.

Evidence is read in the claim transaction, after any pull. It moves `Held`,
`Uncertain`, and `Failed` to `Delivered`. It does not apply to `Sending`:
the command in flight is resolved by its own outcome first.

## 5. Retirement

A `Delivered` entity retires when base shows its Sent copy. In one
transaction the entity is deleted, its view row is replaced by the Sent
copy, and any patch rows targeting `Authored(LocalId)` are rekeyed to the
copy's `ProviderId` (if base shows more than one copy, the lowest id). This
lets the user flag or move a message in the seconds between sending it and
its copy arriving.

A discarded entity is deleted at once. Nothing of it exists on the provider,
except possibly an email the JMAP adapter created for an attempt whose
outcome was unknown; that email shows as an ordinary draft and the user can
delete it.

If a provider never files the Sent copy, breaking promise A7, the entity
stays `Delivered` and shows in Sent from local content.

## 6. The view

| `send` | Shown in | Marked | Editable | Cancelable |
|---|---|---|---|---|
| Composing | Drafts | — | yes | — |
| Held | Outbox | "sending at …", "retrying", or "waiting for connection" | — | yes |
| Sending | Outbox | "sending" | — | — |
| Uncertain | Outbox | needs attention: retry or discard | — | — |
| Failed | Drafts | failed, with the reason | yes | — |
| Delivered | Sent | — | — | — |

While an entity exists, base rows carrying its `Message-ID` are hidden, so
the user never sees the message twice. The entity's row is rendered from
`content`.

## 7. The draft-sync seam

Synced drafts are a later unit, not part of the core. The core reserves
what that unit needs, so adding it changes neither this unit nor the
applier:

- base projects `authored_local_id` from `X-Posthaste-Draft-Id` ([L2-port §4](L2-port.md#4-facts));
- this unit exposes a read-only view of each entity's `content`, `rev`, and
  `send`;
- retirement asks whether any other unit still holds the entity, and the
  view composes one more hide rule for draft copies.

That unit would plan its own commands (save a draft copy, destroy an old
one) from the authored plane and base, under the same laws.

## 8. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| local-id-stable | MUST | An authored message keeps one `LocalId` from compose until retirement; no code rewrites it. |
| local-id-backend-minted | MUST | Only the backend mints `LocalId`s, at random. |
| message-id-stable | MUST | Every send attempt of one message carries the same `Message-ID`, built by the one vocabulary function, and the core writes it on nothing else. |
| held-is-outbox | MUST | A message waiting to send is in `Held`, cancelable until claimed; it leaves `Held` only by claim, cancel, or evidence. |
| hold-from-stamp | MUST | A monotonic hold is computed from the transaction's stamp; no command carries an `Instant`. |
| stale-edit-rejected | MUST | An `Edit` whose `rev` is not the current one is rejected. |
| unknown-is-uncertain | MUST | An unknown send outcome, or a claimed send found at restart, moves to `Uncertain`, never back to `Held` on its own. |
| retry-ensured | MUST | Every `Send` command carries the ensure check, so a retry after an earlier delivery the server shows is `Accepted` without sending. |
| evidence-delivers | MUST | A Sent copy in base moves `Held`, `Uncertain`, or `Failed` to `Delivered`; `Sending` waits for its outcome. |
| retire-on-copy | MUST | A delivered entity retires only when base shows its Sent copy, rekeying its patch rows in the same transaction. |
| words-never-dropped | MUST | `content` is kept until retirement; only `Discard` removes it earlier. |
| no-double-row | MUST | While an entity exists, no base row carrying its `Message-ID` is visible. |
