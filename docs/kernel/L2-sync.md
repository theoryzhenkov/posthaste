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

enum SendOutcome {                                // class
    Accepted      { filing: SendFiling, readback: Readback }, // observation
    NotDispatched { reason: Transient, readback: Readback },  // refusal: provably not sent
    Rejected      { reason: RejectReason, readback: Readback },// refusal: permanent
    Unknown       { cause: Uncertainty },                     // unknown: may have been sent
}

enum CopyOutcome {                                // SaveDraft, DestroyCopy, FileSent
    Done       { readback: Readback },            // observation
    NotApplied { reason: Transient },             // refusal: provably not applied
    Rejected   { reason: RejectReason },          // refusal: permanent
    Unknown    { cause: Uncertainty },            // unknown: may have been applied
}

enum DeltaOutcome {                               // intents
    Applied    { readback: Option<Readback> },    // observation (or applied without readback)
    NotApplied { reason: Transient },             // refusal: provably not applied
    Rejected   { reason: RejectReason },          // refusal: permanent
    Unknown    { cause: Uncertainty },            // unknown: may have been applied
}

struct Readback {                                 // the scope objects the command touched:
    present: Vec<RemoteMessage>,                  //   created or changed, as they are after it
    removed: Vec<ProviderId>,                     //   removed by it
}
```

Each outcome type has only the answers its command can produce, so every
variant has a transition in its machine
([L2-authored-mail](L2-authored-mail.md), [L2-intents](L2-intents.md)). Each
variant is classified as an observation, a refusal, or unknown, and the kernel
treats it by that class ([L1-kernel §4](L1-kernel.md#observations-and-causality)).
A refusal's readback lists objects the attempt left behind: a JMAP send that
created its email but failed to submit it reports that email, still in
Drafts. A timeout, a dropped connection, or a response the adapter cannot
parse is `Unknown`, never a refusal.

### Axioms

The kernel's guarantees are proved against these properties of a provider
and its adapter, and nothing stronger. They cannot be proved from inside the
kernel. Adapter tests against real servers check them, and the model
checker's simulated provider obeys exactly these.

| ID | Axiom |
|---|---|
| P1 scope | A command affects only objects in its declared scope ([L1-kernel §4](L1-kernel.md#observations-and-causality)). |
| P2 readback | A readback states exactly the objects in the scope that the command created, changed, or removed, as they are after it. |
| P3 honest-refusal | `NotDispatched` and `NotApplied` are reported only when the command provably was not applied. `Rejected` is reported only when it was not applied and will not be if repeated unchanged. |
| P4 bounded-settling | A command is applied, if ever, before its outcome is reported, or strictly before the settle bound `T` has passed since the adapter gave up on it. `T` is shell configuration and is at least the provider's request timeout. |
| P5 read-after-settle | A fetch issued after a command has settled (its outcome reported, or `T` passed since the adapter gave up) reflects it. |
| P6 complete-set | A `CompleteIdSet` is produced only by paging a scope to exhaustion ([§3](#3-remote-deltas)). |
| P7 foreign-writers | Other clients may change any object at any time. A foreign change to one of our own copies, between our observation and our command on it, is last-writer-wins ([L2-authored-mail §7](L2-authored-mail.md#7-open-questions)); every other guarantee holds, and observations converge once foreign writes stop. |

P4 is the one that client logic cannot replace. A timed-out HTTP request can
still be processed by the server, and without provider support for
conditional or idempotent writes no client can know whether it will be. The
settle bound turns "unknown forever" into "unknown for at most `T`".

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
draft and Sent copies as observations of their entity. Base stores
`Message-ID` in one normalized form, without angle brackets, so JMAP's
`messageId` and an IMAP header compare equal; the vocabulary crate owns the
normalization
([L2-authored-mail §4](L2-authored-mail.md#4-copies)). There is no prefix
matching and no second adoption pass.

## 5. Cycles

A **sync cycle** fetches every scope of an account once, from its stored
checkpoints. The shell reports `Remote(CycleStarted)` before the first fetch
and `Remote(CycleCompleted)` after the last. The kernel stamps each cycle with
a `Seq` from its logical clock and the start event's monotonic reading, and
records its completion. A `CycleStarted` while a cycle is running abandons the
running one (the shell cancelled it), and so does `Restarted`; an abandoned
cycle never completes and settles nothing. Rows it delivered before being
abandoned are still observations at its `Seq`. A `Changes` or `Snapshot`
delta arriving with no cycle running has no `Seq` and is rejected.

Completed cycles are how scopes settle: a cycle that started at or after a
scope's `settle_at` makes it `Current`
([L1-kernel §4](L1-kernel.md#observations-and-causality)), and intent
truncation orders against cycles the same way
([L2-intents §4](L2-intents.md#4-retirement)). Whether the shell flushes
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
| cycle-markers | MUST | Cycle start (with its `Seq` and monotonic reading) and completion are recorded; scopes settle and intents truncate only against completed cycles. |
| outcomes-honest | MUST | Adapters report `Unknown` for every outcome they cannot prove; a timeout or unparsable response is never a refusal (axioms P2–P4). |
| message-id-normalized | MUST | `Message-ID` is stored and compared in one normalized form produced by the vocabulary crate. |
