---
title: "Planner and patch plane (L2)"
scope: L2
summary: "How changes to existing mail reach the provider: one net patch per message composed from user actions, the view as base plus patch, the planner that turns residuals into batched commands at claim time, write-through of known outcomes, retirement, and the mailbox unit for online-only mailbox management."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-algebra
  - path: docs/kernel/L2-port
dependents:
  - path: docs/kernel/L2-driver
  - path: docs/backend/L2-optimism
  - path: docs/eph/DEVIATION-L2-kernel
---

# Planner and patch plane

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K8]

Every change the user makes to existing mail is a `Delta` on one or more
messages. The planner keeps one net patch per message, shows it through the
view at once, and sends the provider only what base does not already show,
grouped so that many messages with the same change go out as one command.
It is a pure crate, `posthaste-planner`.

## 1. The patch plane

```rust
struct PatchRow {
    target: MessageRef,        // Remote(ProviderId), or Authored(LocalId) of a delivered message
    patch: Patch,              // L2-algebra §1
    attempts: u32,
    not_before: Option<Instant>,
    order: u64,                // when the user last changed it; oldest is planned first
    unconfirmed: bool,         // an earlier command had an unknown outcome; base may lag it
}
```

There is at most one row per message. It is not a log of actions: it is the
net change the user wants and the provider does not yet show. Archiving and
then unarchiving a message offline leaves no row, and nothing is sent.

## 2. User changes

```rust
enum UserChange {
    Change  { targets: Vec<MessageRef>, delta: Delta },
    Destroy { targets: Vec<MessageRef> },
}
```

A user change commits in its own transaction:

1. **Validate.** Each target must be visible. A `Remote` target must be
   present in base; an `Authored` target must be a delivered message whose
   Sent copy has not yet arrived ([L2-authored-mail §5](L2-authored-mail.md#5-retirement)).
   Every mailbox the delta adds must be present in base and not pending
   deletion. A target with a `Destroy` patch refuses further changes. An
   invalid change is rejected as a whole.
2. **Compose.** For each target, `patch := compose(patch, change)`, the
   attempt count resets to 0, `not_before` clears, and `unconfirmed` is
   preserved: a new user decision starts fresh, while remembering if an
   earlier unknown outcome may still be ahead of base.

A user change never retires a row, even when base already shows it.
Retirement happens only in the claim and settle transactions, the two places
where base and the command in flight are known together. Retiring earlier
loses an undo: with `add a` in flight against a base without `a`, a user
`remove a` composes to a row whose residual against the current base is
empty, but the command is about to add `a`. Kept, the row is planned again
after the write-through, and `a` is removed. A row whose residual is empty
does no harm until the next claim, because the view shows base either
way.

Thread and selection actions expand to message targets when they commit.
Undo is an ordinary user change; the caller passes the delta that restores
the earlier view, usually `diff(after, before)`.

## 3. The view

A message's visible state is `apply(base.state, patch)`. A message with a
`Destroy` patch is hidden. The view is SQL over base and the patch plane
([L1-kernel §2](L1-kernel.md#2-the-planes)); the model checker compares it with
`apply` on every reached state.

Because base never moves to an older version and the patch row is retired
only when base shows the change, the view does not flicker back while a
change is on its way.

## 4. Planning

The driver calls `poll(planes, now)` inside the claim transaction
([L2-driver §2](L2-driver.md#2-the-loop)). It returns:

```rust
struct Plan {
    retire: Vec<(MessageRef, Retirement)>,
    command: Option<Command>,
    deadline: Option<Instant>,     // the earliest not_before still in the future
}
```

1. **Retire.** Rows whose target is gone from base retire as `Obsolete`; the
   message no longer exists, so there is nothing to tell the user. Otherwise,
   a row's effective residual is `residual(base, patch)` when `!unconfirmed`,
   or the whole `patch` when `unconfirmed` (because an earlier unknown command
   may have changed the server ahead of base, and a stale pull in the versioned
   tier cannot rule that out). Rows whose effective residual is `∅` retire as
   `Satisfied`.
2. **Choose.** Among `Remote` rows whose `not_before` has passed, take the
   oldest by `order`. Its residual `r` (or `Destroy`) selects the group:
   every ready row with the same residual, up to the batch limit (the
   smaller of the configured limit and the adapter's `max_batch`),
   oldest first.
3. **Emit** `Change { messages, delta: r }` or `Destroy { messages }`.

Grouping by the residual is what turns a bulk action into one command: a
select-all archive of 500 messages becomes a few `Email/set` or
`STORE ±X-GM-LABELS` calls, not 500.

`Authored` rows are not planned. They wait for the authored message to
retire, and are then rekeyed to its Sent copy in the same transaction
([L2-authored-mail §5](L2-authored-mail.md#5-retirement)).

## 5. Settling

The outcome arrives in the settle transaction, one item per message.

| Item outcome | Effect on the row | Write-through |
|---|---|---|
| `Applied { version }` | retire as `Applied` if `residual(base', patch)` is now `∅`; otherwise keep it and clear `unconfirmed` (the user changed it again while the command ran) | `WriteThrough { id, delta: sent delta, version }`, or a `Gone` fact for a destroy |
| `NotApplied` or `Rejected`, when `!unconfirmed` and base already shows the row | retire as `Satisfied`; no attempt counted, no notice | — |
| `NotApplied`, `attempts < cap` | `attempts + 1`, `not_before = now + backoff(attempts + 1)` | — |
| `NotApplied` at `cap`, or `Rejected` | delete the row, record a notice | — |
| `Unknown`, `attempts < cap` | `attempts + 1`, `unconfirmed = true`; the driver wants a pull before the next claim | — |
| `Unknown` at `cap` | delete the row, record a notice | — |

The write-through version is the outcome's `version` in the versioned tier,
and the next arrival number in the linearizable tier
([L2-port §3](L2-port.md#3-ordering-tiers)). An `Applied` without a version in
the versioned tier breaks promise A4; the item is settled as `Unknown`.
`backoff(n)` is the delay after the `n`-th failure; the first failure waits
the base delay.

An unknown change marks the row `unconfirmed`, so the next claim sends the
whole `patch` rather than trusting `residual(base, patch)`: whether the earlier
command landed or not, and even if a user undo made the residual against base
empty or a pull in the versioned tier served a stale read, sending the
idempotent `patch` brings the server to the user's state and its `Applied`
outcome clears `unconfirmed`. If the earlier command was still in transit and
lands late, after the user changed the message again, the server ends in the
older command's state, exactly as if another client had changed it. That is the
one ordering the core cannot rule out without server preconditions, and it
needs two failures in a row on the same message.

```rust
enum Retirement { Applied, Satisfied, Obsolete, Rejected, Exhausted, Rekeyed }
```

Every way a row leaves the patch plane is one of these, applied by one
function.

## 6. The mailbox unit

Mailbox management is online-only: a mailbox the server has not created
cannot be the target of a change, so there are no local mailbox ids.

```rust
struct MailboxRequest {
    request: MailboxRequestId,
    op: MailboxOp,             // Create { parent, name } | Rename { id, name } | Delete { id }
                               // the id is minted in increasing order and orders requests
    attempts: u32,
    not_before: Option<Instant>,
}
```

- **View.** A pending create shows as pending and cannot be chosen as a
  target; a pending rename shows the new name as pending; a pending delete
  hides the mailbox from targets.
- **Poll.** The oldest ready request becomes `CreateMailbox`,
  `RenameMailbox`, or `DeleteMailbox`, carrying the request id so settle
  finds its request. The commands carry ensure semantics
  ([L2-port §6](L2-port.md#6-commands-and-outcomes)), so repeating one after an
  unknown outcome does not create a second mailbox.
- **Settle.** `Applied(fact)` merges the fact into base and deletes the
  request. Refused and unknown outcomes follow the patch table above.

Patch rows that still add a deleted mailbox are rejected by the provider and
leave with a notice.

## 7. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| one-row-per-message | MUST | The patch plane holds at most one row per message, the composition of every pending user change. |
| validate-on-commit | MUST | A user change naming an invisible target, an absent or pending-deletion mailbox, or a destroyed message is rejected whole. |
| retire-on-residual | MUST | A row retires only when its residual against base is `∅`, its target is gone, or it is rejected or exhausted, through the one `Retirement` function. |
| retire-at-claim | MUST | Rows retire only in the claim and settle transactions; a user change never retires a row. |
| batch-by-residual | MUST | A command carries one residual and only rows whose residual equals it. |
| oldest-first | MUST | The planner chooses the oldest ready row's group first. |
| write-through | MUST | A known `Applied` item is merged into base, at its version, in the same transaction that settles it. |
| finite-retry | MUST | Refused and unknown items are retried at most `cap` times; then the row leaves with a notice. |
| no-flicker | MUST | Between a user change and the provider showing it, the view shows the change, and after it base does. |
| mailbox-online | MUST | No change targets a mailbox that base does not show; mailbox commands carry ensure semantics. |
