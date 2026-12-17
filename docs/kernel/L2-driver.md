---
title: "Driver (L2)"
scope: L2
summary: "The one sequential loop per account that moves the mail core: waking, pulling, claiming one command, executing it, and settling its outcome, each step a single transaction. Covers the loop, user transactions, offline periods and restarts, the journal, push and the body cache (the only concurrent paths, both read-only), and what a crash at each point leaves behind."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-port
  - path: docs/kernel/L2-planner
  - path: docs/kernel/L2-authored-mail
dependents:
  - path: docs/backend/L1-backend
  - path: docs/eph/DEVIATION-L2-kernel
---

# Driver

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K3]

The driver is the only part of the core that runs over time. It is a short,
fixed, sequential program per account in the crate `posthaste-driver`: it
decides nothing about mail itself. Every transaction below (user, ingest,
claim, settle, restart) is a pure function in `posthaste-kernel` that
composes the units: the driver loads the rows it needs, calls it, and writes
what it returns. The model checker runs the same functions against an
in-memory store and a provider model, so the logic it checks is the logic
that ships. The driver's own table is the journal.

## 1. What runs concurrently

Per account, exactly one loop changes provider state. Two read-only helpers
run beside it, because waiting for them would slow the UI and they cannot
affect what the loop decides:

- the **push listener** holds its own connection (JMAP EventSource, IMAP
  `IDLE`) and only wakes the loop;
- the **body cache** fetches message bodies and attachments on demand, on
  its own connection, keyed by blob id. Bodies never change, so the cache
  never writes base and needs no ordering.

User transactions ([§3](#3-user-transactions)) also run at any time, from the
API. SQLite serializes every write.

## 2. The loop

```text
restart(now)                                   // §4, once at startup
loop {
    wait for: a wake, or the earliest unit deadline
    if pull wanted and reachable:
        pull chunks until done                 // applier: one txn per chunk
    if reachable:
        claim                                  // one txn
        if claimed: execute, then settle       // settle: one txn
}
```

**Wake.** A user transaction, the push listener, the sync timer, or a unit
deadline wakes the loop. A wake is a flag, not a queue: several wakes while
the loop is busy cause one more iteration.

**Pull wanted** is set at startup, by the push listener, by the sync timer,
after an unknown outcome, and after a `Reset`. Planning does not need a
fresh pull to be correct (deltas are idempotent and base merges by version);
pulls keep the view current and resolve unknown outcomes.

**Claim.** One write transaction:

1. poll the units in a fixed order (send, mailboxes, patches);
2. apply what each returns without a command: send-state moves from
   evidence and retirements ([L2-authored-mail §4](L2-authored-mail.md#4-delivery-evidence)),
   patch retirements ([L2-planner §4](L2-planner.md#4-planning));
3. take the first command, if any, write it to the journal, and apply the
   claiming unit's transition (a send moves to `Sending`).

**Execute.** `adapter.execute(command)` on the loop's connection.

**Settle.** One write transaction: hand the outcome to the claiming unit,
merge its write-through facts with `join`, record any notices, and delete
the journal row. An unknown outcome sets pull wanted.

The order of the units is fixed: a send the user is waiting on is never
queued behind a bulk triage. A unit that keeps returning commands cannot
starve the others for long, because each command moves its rows forward or
toward their retry cap.

## 3. User transactions

Compose, edit, send, cancel, discard, retry, changes to messages, and
mailbox requests each commit in one transaction through their unit's pure
function, then wake the loop. They never call an adapter. They are checked
against the current state, so a user transaction that arrives after a claim
sees the claimed state: `CancelSend` on a message that is already `Sending`
is rejected with "already sending".

## 4. Offline and restarts

**Offline.** The loop claims only when the adapter has an open,
authenticated connection. When it cannot connect, the loop waits for the
next wake or reconnect attempt; nothing is claimed, so nothing has an
outcome. User transactions keep committing and the view shows them.

If the connection fails after the claim but before the command is written
to it, `execute` returns `Unsent`. Settle then reverts the claim (a send goes
back to `Held` with the same attempt count) and deletes the journal row.
Only a connection that fails after the command was written gives an unknown
outcome.

```rust
fn execute(&mut self, command: Command) -> Result<Outcome, Unsent>;
```

**Restart.** At startup, before the first claim, one transaction:

1. if the journal has a row, settle it as `Unknown` for every item: the
   command may or may not have reached the provider;
2. call each unit's `restart(now)`: monotonic deadlines are re-armed from
   the new clock (held sends to `now + undo window`, retry backoffs cleared),
   because a monotonic reading from before the restart means nothing after
   it.

A crash between the claim and writing the command is therefore treated as
unknown. For a send, that means `Uncertain` and a user retry, which the
ensure check makes safe. This errs on the side of never sending twice.

## 5. Crash points

| Crash during | What the next start finds | Result |
|---|---|---|
| a pull chunk | the last committed checkpoint | the pull continues from it |
| a user transaction | the state before it | the user's action did not happen; the UI showed no success |
| claim | the state before it | the next claim plans again |
| execute, or between claim and execute | a journal row | settled as unknown: changes and destroys are planned again, a send becomes `Uncertain` |
| settle | the journal row still there | settled as unknown; the pull shows what happened |

No crash leaves a command decided but neither journaled nor settled.

## 6. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| one-loop | MUST | Exactly one loop per account calls `execute`; the push listener and body cache never call it and never write base. |
| claim-atomic | MUST | Polling, unit transitions, and the journal row of a claim commit in one transaction. |
| settle-atomic | MUST | An outcome's unit transition, write-through facts, notices, and journal deletion commit in one transaction. |
| fixed-unit-order | MUST | The claim polls send, then mailboxes, then patches. |
| claim-when-reachable | MUST | No claim happens without an open connection. |
| unsent-reverts | MUST | A command not written to the connection is settled by reverting its claim, with no attempt counted. |
| restart-unknown | MUST | A journal row found at startup is settled as unknown before anything else is claimed. |
| restart-rearms | MUST | At startup every monotonic deadline is re-armed from the new clock. |
| wake-is-level | MUST | Wakes coalesce into one flag; a missed wake is covered by the next one or the sync timer. |
