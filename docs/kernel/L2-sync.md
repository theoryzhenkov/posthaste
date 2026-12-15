---
title: "Sync as observations (L2)"
scope: L2
summary: "What sync is to the kernel: a stateless provider port (fetch from a checkpoint, execute a command), typed remote deltas whose deletions are authoritative or backed by a complete id set, one applier that commits each chunk with its checkpoint, and exact-match adoption of authored copies."
modified: 2026-12-15
reviewed: 2026-12-14
state: draft
depends:
  - path: docs/kernel/L1-kernel
dependents:
  - path: docs/eph/DEVIATION-L2-kernel
---

# Sync as observations

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

Sync tells the kernel what the provider holds. Base is the only plane that
holds provider truth, and it changes only through the `BaseDiff` the kernel
returns for a remote delta or a provider readback
([L1-kernel §2](L1-kernel.md#base-is-input-and-output-never-state)). The kernel's job is
to guarantee that sync never loses or duplicates mail. It does that by making
deletion something the types have to justify.

## 1. The provider port

```rust
trait ProviderPort {
    fn fetch(&self, from: Checkpoint) -> impl Stream<Item = Result<RemoteDelta, ProviderError>>;
    async fn execute(&self, command: ProviderCommand) -> ProviderOutcome;
}

enum ProviderOutcome {                          // one variant per command kind
    Send(SendOutcome),
    Copy(CopyOutcome),
    Delta(DeltaOutcome),
}

enum SendOutcome {
    Accepted      { filing: SendFiling },
    NotDispatched { reason: Transient },          // provably not received; safe to retry
    Uncertain     { cause: Uncertainty },         // may have been sent
    Rejected      { reason: RejectReason },       // permanent
}

enum CopyOutcome {                                // SaveDraft, DestroyCopy, FileSent
    Done       { readback: CopyReadback },        // what the command did
    NotApplied { reason: Transient },             // provably not applied
    Unknown    { cause: Uncertainty },            // may have been applied
    Rejected   { reason: RejectReason },
}

enum DeltaOutcome {                               // intents
    Applied   { watermark: Option<Checkpoint>, readback: Option<Vec<RemoteMessage>> },
    Transient { reason: Transient },              // deltas are safe to retry
    Rejected  { reason: RejectReason },
}
```

Each outcome type has only the answers its command can produce, so every
variant has a transition in its machine
([L2-authored-mail](L2-authored-mail.md), [L2-intents](L2-intents.md)).

Adapters (JMAP, IMAP) hold connections and protocol state for the duration of
a call. They hold no mail state, never read the store, and their output is a
function of their inputs and the provider's answers. Everything an adapter
needs to resume — UIDVALIDITY, highest UID, modseq, JMAP state strings — is
in the `Checkpoint` it is given and returns.

## 2. Checkpoints

A checkpoint is opaque to the kernel and specific to the provider and scope.
On JMAP it holds the Mailbox and Email state strings for the account. On IMAP
it holds, per mailbox, UIDVALIDITY, the highest UID seen, HIGHESTMODSEQ when
available, and the resume point of an unfinished initial fetch. The kernel
stores checkpoints and passes them back. It never interprets them.

A full resync is `Fetch` with an empty checkpoint for the scope, the same for
every provider.

## 3. Remote deltas

```rust
enum RemoteDelta {
    Changes  { scope: Scope, upserts: Vec<RemoteMessage>, removed: Vec<ProviderId>, next: Checkpoint },
    Snapshot { scope: Scope, page: Vec<RemoteMessage>, ids: Option<CompleteIdSet>, next: Checkpoint },
    Reset    { scope: Scope, reason: ResetReason },
}
```

`Changes.removed` holds **authoritative** removals only: JMAP `destroyed` ids,
IMAP `VANISHED` and expunge responses. A message is never removed because it
was missing from a response.

Removal by absence is allowed only against a `CompleteIdSet`. That type can be
constructed only by the adapter function that pages a scope to exhaustion: a
JMAP `Email/query` read until the returned ids reach `total`, or an IMAP
`UID SEARCH ALL` over the whole mailbox. The final page of a snapshot carries
it, and only then may base messages absent from it be removed: the kernel
answers that page with `BaseDiff::RemoveAbsent { scope, keep }`, whose `keep`
is the `CompleteIdSet` itself. It is the only base removal not backed by an id
the provider named. A capped,
partial, or empty-but-OK response cannot produce one, so the class of bug
where a truncated query deletes local mail cannot compile. The store's prune
floor guard stays as defense in depth.

`Reset` means the checkpoint is no longer usable (JMAP
`cannotCalculateChanges`, IMAP UIDVALIDITY change). The kernel answers with
`Fetch` of an empty checkpoint for that scope.

## 4. Applying

One applier handles every delta, from every provider, streamed or not: the
kernel's `step` on `Remote`. It returns the base changes as a `BaseDiff` and
the new checkpoint as kernel state. Each delta is committed in one
transaction that writes the base diff, the new checkpoint, and the resulting
view diff together
([L1-kernel §3](L1-kernel.md#3-commit-discipline)). Cancelling a sync between
chunks is therefore always safe: every committed prefix is consistent, and
the next fetch resumes from the last committed checkpoint.

While applying, the kernel classifies each row against the live authored
entities by exact lookup on `authored_local_id` and `Message-ID`, and records
draft and Sent copies as observations of their entity
([L2-authored-mail §4](L2-authored-mail.md#4-copies)). There is no prefix
matching and no second adoption pass.

## 5. Cycles

A **sync cycle** fetches every scope of an account once, from its stored
checkpoints. The shell reports `Remote(CycleStarted)` before the first fetch
and `Remote(CycleCompleted)` after the last; the kernel numbers cycles and
records both. IMAP causal truncation
([L2-intents §4](L2-intents.md#4-retirement)) and copy ops awaiting a fresh
observation ([L2-authored-mail §4](L2-authored-mail.md#4-copies)) order
against those markers. Whether the shell flushes
pending intents before fetching is a latency choice, not a correctness
requirement: deltas commute with remote changes, and the fold reconciles
either order.

## 6. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| adapters-stateless | MUST | Adapters hold no mail state and have no access to the store; all resume state is in the checkpoint. |
| checkpoint-opaque | MUST | The kernel stores and returns checkpoints without interpreting them. |
| removals-authoritative | MUST | `Changes.removed` contains only ids the provider reported as removed. |
| absence-needs-complete-set | MUST | A base message is removed for absence only against a `CompleteIdSet`, constructible only after paging a scope to exhaustion. |
| one-applier | MUST | One applier handles every delta from every provider. |
| chunk-atomic | MUST | Each applied delta commits its base diff, checkpoint, and view diff in one transaction. |
| absence-is-remove-absent | MUST | Removal by absence is expressed only as `BaseDiff::RemoveAbsent`, whose `keep` set is a `CompleteIdSet`. |
| reset-refetches | MUST | `Reset` leads to a fetch from an empty checkpoint for the scope, on every provider. |
| exact-adoption | MUST | Provider copies are matched to authored entities only by exact `Message-ID` or `authored_local_id` lookup. |
| cycle-markers | MUST | Cycle start and completion are recorded so IMAP truncation can order against them. |
