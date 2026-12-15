---
title: "Intents on existing mail (L2)"
scope: L2
summary: "How the kernel changes mail that already exists: intents are deltas (add/remove keyword, add/remove mailbox, destroy) validated against the folded view and written to providers as patches; a four-state lifecycle with a finite retry budget; per-message ordering so nothing wedges; and one retirement enum for every way work leaves the log."
modified: 2026-12-15
reviewed: 2026-12-14
state: draft
depends:
  - path: docs/kernel/L1-kernel
dependents:
  - path: docs/eph/DEVIATION-L2-kernel
---

# Intents on existing mail

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K8]

An intent records what the user meant to change about a message, relative to
what they saw: "mark read", "move from Inbox to Archive", "delete". Intents
are speculation. They fold over base so the change is visible at once, and if
the provider refuses one, it dies visibly and base wins.

## 1. Shapes

Every intent is a **delta**:

```rust
struct Intent { target: MessageRef, change: Change }

enum Change {
    Keywords  { add: BTreeSet<Keyword>,   remove: BTreeSet<Keyword> },
    Mailboxes { add: BTreeSet<MailboxId>, remove: BTreeSet<MailboxId> },
    Destroy,
}
```

There is no "replace the whole set" intent. User verbs compile to deltas at
the command boundary, using the account's mailbox model:

| Verb | Folder account | Label account (e.g. Gmail) |
|---|---|---|
| archive | `{-Inbox, +Archive}` | `{-Inbox}` |
| move A → B | `{-A, +B}` | `{-A, +B}` |
| trash | `{-all current, +Trash}` | `{-all current, +Trash}` |
| snooze until t | `{-Inbox, +Snoozed}` plus a snooze record | same |
| return from snooze | `{-Snoozed, +Inbox}` | same |
| mark read | `Keywords {+$seen}` | same |

"All current" in trash is resolved against the folded view of the target
when the command is accepted, and becomes explicit ids in the delta. The delta never says
"whatever is there at flush time".

The folded view of a target is the command's `BaseFacts` for it with the
kernel's pending intents folded over them; the kernel holds no base of its own
([L1-kernel §2](L1-kernel.md#base-is-input-and-output-never-state)).

**Validation at acceptance**, against the folded view: the target exists; a
`Mailboxes` delta leaves the message in at least one mailbox (JMAP requires
it); a delta that changes nothing is dropped rather than logged.

**Why deltas.** Deltas on different entries commute, so a label added on
another device survives an archive here. They are idempotent, so
re-sending after a crash is harmless. And they replay cleanly over a newer
base. A full-set write over-asserts a stale snapshot and erases concurrent
changes. Guarding it with JMAP `ifInState` does not help, because that
state string is account-wide for all Email and fails on any change anywhere.
Reads stay full-state: sync fetches complete objects into base
([L2-sync](L2-sync.md)).

**Wire mapping.** JMAP: `Email/set` patch paths, `mailboxIds/<id>: true|null`
and `keywords/<kw>: true|null`. IMAP: `STORE ±FLAGS`; `UID MOVE` when the
delta is exactly `{-src, +dst}` for a single location, otherwise
`COPY` then `STORE +\Deleted` then `UID EXPUNGE`; Gmail `STORE ±X-GM-LABELS`.
Adapters never send a full-set replacement.

**Snooze.** A snooze record is kernel state `{ target, until: Timestamp }`.
The return is the transition on a `Tick` whose wall time passes `until`,
which enqueues the return delta. No scheduler reads a clock.

## 2. Lifecycle

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K9]

```rust
enum IntentState {
    Queued   { attempt: u32, not_before: Option<Instant> },
    InFlight { attempt: u32, call: CallId },
    Applied  { at: Seq },                    // applied without readback; awaits truncation
    Rejected { reason: RejectReason },
}
```

| From | Event | To |
|---|---|---|
| — | `User(command)` | `Queued { attempt: 0 }` |
| Queued | dispatch slot free and `not_before` passed | `InFlight` + `Execute(ApplyDelta)` |
| InFlight | `Delta(Applied { readback: Some })` | retired `Absorbed`; the readback goes to base |
| InFlight | `Delta(Applied { readback: None })` | `Applied { at: call }` |
| InFlight | `Delta(NotApplied)` and `attempt < cap` | `Queued { attempt + 1, not_before: now + backoff }` |
| InFlight | `Delta(NotApplied)` and `attempt = cap`, or `Delta(Rejected)` | `Rejected` + `Notify` |
| InFlight | `Delta(Unknown)`, an answer that does not fit, or `Restarted`, and `attempt < cap` | `Queued { attempt + 1, not_before: settle_at }`; the target is `Unsettled` |
| InFlight | the same at `attempt = cap` | `Rejected` + `Notify` |
| Applied | a cycle with `Seq > at` completes ([§4](#4-retirement)) | retired `Truncated` |
| Rejected | `User(Dismiss)` | retired `Dismissed` |

`Queued`, `InFlight`, and `Applied` fold over base. `Rejected` folds nothing.
The backoff schedule and cap are shell configuration; the cap is finite.

An unknown outcome follows the causal rule of
[L1-kernel §4](L1-kernel.md#observations-and-causality): the delta may still
land until `settle_at`, so nothing is sent to that message before then. That
keeps per-target order (§3) intact even when an abandoned request is applied
late: re-sending the same delta after it settles is idempotent, and no later
intent on the message can overtake it.

## 3. Ordering

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K9]

Order is **per target message**. An intent dispatches only when no earlier
intent on the same target is `Queued` or `InFlight`, so the provider sees a
message's changes in the order the user made them. Intents on different
messages are independent. A message whose intent is retrying or stuck never
delays any other message.

An intent whose target is `Authored(LocalId)` — for example "flag" on a
message still being sent — stays `Queued` until its entity has an observed
Sent copy. It then dispatches against that copy's provider id, and when the
entity retires it is retargeted to `Remote(sent)`
([L2-authored-mail §6](L2-authored-mail.md#6-retirement)). No alias table is
involved.

## 4. Retirement

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K10]

Every way work leaves the log is one value of one enum, applied by one
function:

```rust
enum Retirement {
    Truncated,        // Applied intent: a cycle issued after it has completed
    Absorbed,         // Applied intent: its readback was committed to base with the outcome
    Adopted,          // Delivered authored message, converged: its Sent copy is observed, no draft copy remains
    Destroyed,        // Discarded authored message, converged: no draft copy remains
    Dismissed,        // Rejected intent: the user acknowledged it
}
```

**Truncation is causal**, and it is the causal rule of
[L1-kernel §4](L1-kernel.md#observations-and-causality) applied to one
message. An intent applied with a readback is absorbed at once: the readback
is an observation of the message after the delta, and it goes to base in the
same commit. An intent applied without one retires when a cycle whose `Seq`
is greater than the call's completes. That cycle was issued after the
provider applied the delta, so by axiom P5 it reflects it. Both are ordering
checks on one logical clock, the same on every provider; no comparison of
message state decides retirement. A provider consistency blip can cause a
one-cycle flicker, never durable wrong state.

## 5. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| intents-are-deltas | MUST | No intent carries a full replacement set; every mailbox and keyword change is an add/remove delta. |
| no-full-set-writes | MUST | No adapter sends a full-set mailbox or keyword replacement to a provider. |
| resolved-at-accept | MUST | Any set a verb depends on (e.g. "all current mailboxes" for trash) is resolved to explicit ids when the command is accepted. |
| keep-one-mailbox | MUST | A `Mailboxes` delta that would leave the message in no mailbox is rejected at acceptance. |
| finite-retry | MUST | A transient failure is retried at most `cap` times with backoff, then the intent is `Rejected`. |
| restart-requeues | MUST | `Restarted` and unknown outcomes return `InFlight` intents to `Queued` with `not_before` at the target's `settle_at`; re-sending them after that leaves provider state unchanged. |
| per-target-order | MUST | Intents on one target dispatch in log order; intents on different targets never wait on each other. |
| authored-target-waits | MUST | An intent on an authored message dispatches only after the entity has an observed Sent copy, against that copy's id. |
| one-retire | MUST | Every removal from the log goes through one retire function with a `Retirement` reason. |
| causal-truncation | MUST | An applied intent retires only by its own readback or by the completion of a cycle with a greater `Seq`, never by comparing state. |
| snooze-by-tick | MUST | A snooze return is caused by a `Tick`; no snooze code reads a clock. |
