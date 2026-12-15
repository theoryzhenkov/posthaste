---
title: "Optimism: the replay model (L2)"
scope: L2
summary: "The replay model: visible mail state is a pure function of provider truth and local intent — optimism, offline, and recovery are one operation. Covers the three planes, the two kinds of local work (intents and authored mail), settlement and causal truncation, the single-writer derived view, durability classes, and prior art. The machines themselves are specified in docs/kernel/."
state: draft
modified: 2026-12-15
reviewed: 2026-12-14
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

`base` is provider truth, written only by sync. `local` is the durable
record of everything the user has done or written that the provider has not
yet absorbed: pending intents and authored messages, held as kernel state
([L1-kernel](../kernel/L1-kernel.md)). Optimism, offline, and recovery are
the same operation: recompute the function when an input changes.

## Three planes

**Base**: provider truth. Sync writes it, nothing else does, and it can be
re-synced at any time.

**Local**: the kernel's persisted state, made of intents on existing mail
([L2-intents](../kernel/L2-intents.md)) and authored messages
([L2-authored-mail](../kernel/L2-authored-mail.md)). The flusher reads it for
the provider commands to execute. The view reads it for what to fold over
base. There is no second structure.

**The derived view**: `view(base, local)`, materialized into the tables the
query layer serves. It owns nothing and can always be rebuilt from its
inputs.

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

The derived view has **one writer**. It is written only by applying a diff of
`view()`, inside the same transaction that changed its inputs, through a write
capability (`OverlayWrite`) that only the kernel's commit path holds. No
service code refreshes, tombstones, or removes view rows by hand, and no call
site has to remember to re-derive after a write.

## Two kinds of local work

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K6]

**Intents** change mail that exists: keywords, mailbox membership, destroy.
Each is a delta, meaning what the user changed relative to what they saw. Each
is speculative: a permanently rejected intent dies visibly and base wins.

**Authored messages** are drafts and sends. Each is one entity with one
`LocalId` for its whole life. Its words are local truth; one send machine
(Composing → Held → Dispatching → Delivered, plus Retrying, Uncertain, Failed,
Discarded) guards the only irreversible act; and its provider copies, draft
and Sent, are converged by a reconciler that compares desired copies with
observed ones. An authored message is never speculative: its content survives
every failure until the user discards it. Sending is a transition of the
entity, not a separate operation that consumes a draft.

Three rules govern local work:

**Order.** Per message, work reaches the provider in the order the user did
it. Different messages are independent.

**Determinism.** Every id, timestamp, and value a step needs is captured in
state or carried by the event. The view generates nothing and reads no clock,
so computing it twice gives the same rows.

**No wedging.** A permanent failure leaves the dispatch lane immediately:
parked for an authored message, rejected for an intent. Transient failures
retry with backoff up to a finite cap and then fail the same way. Nothing ever
blocks work on another message.

## Settlement and truncation

An intent settles when the provider answers. Settlement records the outcome
and, where the provider names one, the sync position that includes the
change. An authored message settles into `Delivered`, and retires once its
copies converge: sync has observed its Sent copy, matched exactly by
`Message-ID`, and no draft copy remains.

Truncation is causal, not semantic. On JMAP, settlement captures the
`newState` that includes the change, and the intent leaves once sync's state
chain passes it. On IMAP, which names no position, it leaves once a sync
cycle that started after settlement completes. Both are ordering checks; no
comparison of state decides anything. Every way work leaves `local` is one
value of the `Retirement` enum, applied by one function
([L2-intents §4](../kernel/L2-intents.md#4-retirement)).

If a provider consistency blip ever breaks the causal assumption, the failure
is a one-cycle flicker corrected by the next view, never durable wrong state.

## Identity

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

Identity never rotates. An authored message is addressed by its `LocalId`
from compose to retirement. The provider copies it acquires (draft
copies, the Sent copy) carry the `LocalId` in the draft header or a derived
`Message-ID`, so the mapping from copy to entity is recoverable from base
alone, by exact lookup. There are no alias tables and no placeholder ids.

## Durability classes

`local` is precious: it holds unacknowledged intent and authored content.
Base can be re-synced. The derived view is disposable. Quarantine-and-rebuild
follows these classes: it salvages `local`, re-syncs base, and regenerates
the view. A schema version change is the exception: there are no migrations,
so a database from an older schema is deleted whole, `local` included, and
base re-syncs (owner decision, 2026-12-15).

## What this deletes

Pins and their naming conventions. The coverage check. The post-sync sweep.
Discard unwind bookkeeping: discarding is a transition, and the next view
forgets its effect. The orphan class loses its representation, because the
derived view owns nothing and so nothing in it can outlive an owner.

The kernel additionally deletes the draft and send alias tables, provisional
`send-<id>` rows, compose-key rotation, `LIKE`-prefix adoption, the derived
"held" phase, full-set mailbox writes, and every hand-written view
refresh.

## Landed: schema v5

The first replay engine shipped through schema v5 (2026-07). One audited pass
at upgrade dropped overlay rows with a live owning op, turned pinned rows
carrying unique content into parked content ops, and deleted the rest as
derived debris. It added causal truncation, content ops, and quarantine
salvage, each slice green through the send-path gate and the live Stalwart
suite. The kernel migration replaces its op table and identity bridge;
[DEVIATION-L2-kernel](../eph/DEVIATION-L2-kernel.md) tracks the gap.

## Prior art

Three production systems converged on this shape independently. Superhuman's
modifier queues: pure pending mutations recombined with the server cache per
thread; removal re-derives the view. Replicache: speculative mutations rebased
over each pulled snapshot, acknowledged by `lastMutationID` — causal, never
semantic. Linear: a persisted transaction queue rebased over sync-action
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
| base-sync-only | MUST | Only sync writes base; writes require the `BaseWrite` capability. |
| view-derived | MUST | The derived view can be wiped and rebuilt from base and `local` with no loss. |
| view-one-writer | MUST | The derived view is written only from a `view()` diff in the commit transaction. |
| intents-speculative | MUST | A permanently rejected intent folds nothing; base wins. |
| authored-never-dropped | MUST | Authored content survives every failure until the user discards it. |
| no-wedging | MUST | No failure, transient or permanent, blocks work on another message. |
| identity-never-rotates | MUST | An authored message is addressed by one `LocalId` from compose to retirement. |
| truncation-causal | MUST | Work leaves `local` only by an ordering check or an explicit user action, never by comparing state. |
