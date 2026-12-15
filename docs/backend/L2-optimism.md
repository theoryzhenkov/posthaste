---
title: "Optimism: the replay model (L2)"
scope: L2
summary: "The replay model: visible mail state is a pure function of provider truth and local change — optimism, offline, and recovery are one operation. Covers the planes, the two kinds of local work (patches and authored mail), retirement against a versioned base, the derived view, durability classes, and prior art. The units themselves are specified in docs/kernel/."
state: draft
modified: 2026-12-15
reviewed: 2026-12-15
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/backend/L1-backend
dependents:
  - path: docs/backend/L2-optimism-followups
  - path: docs/eph/DEVIATION-L2-kernel
---

# L2 — Optimism: the replay model

> Foundation: server reconciliation — Bayou's lineage; in production: Replicache, Linear, Superhuman.

## The model

Visible mail state is a function, not a place:

```
visible = view(base, local)
```

`base` is provider truth, written only by the applier. `local` is the durable
record of everything the user has done or written that the provider does not
yet show: one net patch per changed message, and authored messages
([L1-kernel](../kernel/L1-kernel.md)). Optimism, offline, and recovery are
the same operation: recompute the function when an input changes.

## Planes

**Base**: provider truth, merged from versioned facts by a join, so an older
fact never overwrites a newer one ([L2-algebra](../kernel/L2-algebra.md)). It
can be re-synced at any time.

**Local**: the patch plane ([L2-planner](../kernel/L2-planner.md)) and the
authored plane ([L2-authored-mail](../kernel/L2-authored-mail.md)). The driver
asks the units for the next provider command when it is ready to run one;
the view reads the same rows. There is no second structure and no queue of
decided commands.

**The derived view**: SQL views over base and local. It owns nothing and
stores nothing, so there is no view writer to forget and nothing to rebuild.

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

## Two kinds of local work

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

**Patches** change mail that exists: mailbox membership, keywords, destroy.
Each message has at most one patch, the composition of every change the user
made to it, relative to what they saw. A patch is speculative: a permanently
rejected one leaves visibly and base wins.

**Authored messages** are local drafts and sends. Each is one entity with one
`LocalId` for its whole life. Its words are local truth, and one send machine
(Composing → Held → Sending → Delivered, plus Uncertain and Failed) guards
the only irreversible act. An authored message is never speculative: its
content survives every failure until the user discards it.

Three rules govern local work:

**Order.** Per message, the patch is the net of the user's changes in order.
Different messages are independent.

**Determinism.** Every id, timestamp, and value a step needs is captured in
state or carried by the call. The view generates nothing and reads no clock,
so computing it twice gives the same rows.

**No wedging.** A permanent failure leaves at once: a patch is dropped with a
notice, a send moves to `Failed`. Transient failures retry with backoff up to
a finite cap and then fail the same way. One command runs at a time per
account, but each command moves its rows forward or toward the cap, so
nothing blocks work on another message for long.

## Retirement

A patch retires when base shows it: its residual against base is empty.
That is a comparison with base, which used to be unsafe, because a lagging
read could make base look as if the change had landed or been undone. It is
safe now because base merges by the server's version: a stale read cannot
move base backwards, and a known outcome is written through into base at its
version in the same transaction that settles it. So the view moves from the
patch to base without a flicker.

An authored message retires when base shows its Sent copy, matched exactly by
`Message-ID`. Every way work leaves `local` is one value of a `Retirement`
enum, applied by one function per unit.

## Identity

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

Identity never rotates. An authored message is addressed by its `LocalId`
from compose to retirement. Its Sent copy carries a `Message-ID` derived from
the `LocalId`, so the copy is found in base by exact lookup. There are no
alias tables and no placeholder ids. Provider ids are stable across moves by
promise of the port ([L2-port](../kernel/L2-port.md)).

## Durability classes

`local` is precious: it holds unacknowledged changes and authored content.
Base can be re-synced. The view is not stored. Quarantine-and-rebuild
follows these classes: it salvages `local` and re-syncs base. A schema
version change is the exception: there are no migrations, so a database from
an older schema is deleted whole, `local` included, and base re-syncs (owner
decision, 2026-12-15).

## What this deletes

Pins and their naming conventions. The coverage check. The post-sync sweep.
The outbox and its operation log. Overlay tables and every hand-written view
refresh. The draft and send alias tables, provisional `send-<id>` rows,
compose-key rotation, `LIKE`-prefix adoption, the derived "held" phase, and
full-set mailbox writes.

## Landed: schema v5

The first replay engine shipped through schema v5 (2026-07). One audited pass
at upgrade dropped overlay rows with a live owning op, turned pinned rows
carrying unique content into parked content ops, and deleted the rest as
derived debris. It added causal truncation, content ops, and quarantine
salvage, each slice green through the send-path gate and the live Stalwart
suite. The kernel replaces its op table and identity bridge;
[DEVIATION-L2-kernel](../eph/DEVIATION-L2-kernel.md) tracks the gap.

## Prior art

Three production systems converged on this shape independently. Superhuman's
modifier queues: pure pending mutations recombined with the server cache per
thread; removal re-derives the view. Replicache: speculative mutations rebased
over each pulled snapshot, acknowledged by `lastMutationID`. Mail providers
offer no such acknowledgement, so Posthaste orders by the server's own
versions instead. Linear: a persisted transaction queue rebased over sync-action
deltas, completed by a `lastSyncId` watermark; clients mint permanent ids so
nothing needs renumbering. The JMAP client guide teaches the same
speculate-then-reconcile pattern with creation ids.

The alternative — optimistic writes into the synced store itself, guarded by
dirty-markers and reconciliation (Mailspring, Thunderbird) — publicly exhibits
this system's retired bug class: archived mail resurrecting after sync, silent
divergence, one wedged op blocking the queue.

## Assertions

| ID | Sev. | Assertion |
|---|---|---|
| base-applier-only | MUST | Only the applier writes base, through `join`. |
| view-stateless | MUST | The view is SQL over base and `local`; it stores nothing. |
| patches-speculative | MUST | A permanently rejected patch leaves with a notice; base wins. |
| authored-never-dropped | MUST | Authored content survives every failure until the user discards it. |
| no-wedging | MUST | No failure, transient or permanent, blocks work on another message beyond one command. |
| identity-never-rotates | MUST | An authored message is addressed by one `LocalId` from compose to retirement. |
| retire-against-versioned-base | MUST | Local work leaves only when base, merged by version, shows it, or by an explicit user action or a rejection. |
