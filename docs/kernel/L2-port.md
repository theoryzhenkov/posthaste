---
title: "Provider port (L2)"
scope: L2
summary: "The one general seam of the mail core: what every provider adapter promises and implements. Covers pull and execute, the promises (stable identity, ordering, honest outcomes, complete listings, sent evidence, ensure semantics), the ordering tiers, facts and header projection, the applier, commands and outcomes, and the JMAP and Gmail adapter strategies."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/kernel/L1-kernel
  - path: docs/kernel/L2-algebra
dependents:
  - path: docs/kernel/L2-planner
  - path: docs/kernel/L2-authored-mail
  - path: docs/kernel/L2-driver
  - path: docs/backend/L1-backend
  - path: docs/eph/DEVIATION-L2-kernel
---

# Provider port

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

The port is where provider differences stop. Each adapter translates one
protocol into versioned facts on the way in and runs the core's commands on
the way out. Everything above the port sees stable ids, `MessageState`
facts, and three outcome classes, whatever the server. This is the one
place in the core that is meant to have several implementations.

## 1. The port

```rust
trait Port {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError>;
    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent>;   // L2-driver §4
    fn promises(&self) -> Promises;            // fixed per account at connect time
}

struct Chunk {
    messages: Vec<Fact<ProviderId, MessageState>>,   // L2-algebra §3
    mailboxes: Vec<Fact<MailboxId, MailboxMeta>>,
    metas: Vec<(ProviderId, MessageMeta)>,     // immutable data, sent with a message's first fact
    listing: Option<Listing>,                  // only on the last chunk of a complete listing
    checkpoint: Checkpoint,
    more: bool,
}

struct Listing { messages: RemoveAbsent<ProviderId>, mailboxes: RemoveAbsent<MailboxId> }
struct Checkpoint { provider: Opaque, seq: u64 }
enum PullError { Unreachable, Reset }
```

Adapters keep no state between calls apart from the connection. Everything
they need to continue comes back in the `Checkpoint`, which the applier
stores with the facts it came with.

`Unreachable` changes nothing. `Reset` means the checkpoint can no longer be
continued (JMAP `cannotCalculateChanges`, an IMAP `UIDVALIDITY` change). The
driver then pulls from `None`: a full listing whose last chunk carries a
`Listing` for the account. Merging by version makes this safe at any
time; a reset never loses local work, because local work lives in other
planes.

## 2. Promises

Every guarantee of the core holds under these promises and nothing
stronger. An adapter that cannot keep one is not a core adapter.

| ID | Promise |
|---|---|
| A1 stable-identity | A message's `ProviderId` does not change while it exists, including across moves and label changes. A mailbox's id does not change across renames. |
| A2 ordered | Facts carry versions that follow the server's order of changes, as set by the account's tier ([§3](#3-ordering-tiers)), and a version names one state of an object: two facts about one id at one version are equal. |
| A3 honest-refusal | `NotApplied`, `NotDispatched`, and `Rejected` are reported only when the command changed nothing on the server. |
| A4 known-is-applied | `Applied` means the server applied exactly the command's change. In the versioned tier it carries the version the server gave that change. |
| A5 complete-listing | The `keep` set of a `RemoveAbsent` holds every id of its kind in the account as of `as_of`. |
| A6 sent-evidence | A message carrying a send's `Message-ID` appears in the Sent mailbox only after the provider accepted that send. Adapters put that `Message-ID` on nothing else, except the JMAP submission email, which carries `$draft` until it is sent. |
| A7 provider-files-sent | When a send is accepted, the provider files the message in Sent itself. |
| A8 ensure | The check inside an ensure command ([§6](#6-commands-and-outcomes)) reads the server's current state, in the same session as the change that follows it. |
| A9 one-order | Changes made by other clients reach us as facts in the same version order as our own. |

## 3. Ordering tiers

An adapter declares one tier per account in `Promises`.

**Versioned.** The server gives each change a number that increases with
every change to an object (IMAP `MODSEQ` from CONDSTORE). Every fact carries
the server's number as its version, and so does every `Applied` outcome. A
stale read has a lower version and is dropped by the join. Gmail uses this
tier.

**Linearizable.** The server has no per-object number but guarantees
read-your-writes: every read started after a write's answer reflects it,
and reads reflect server states in order. JMAP promises this through its
state strings (RFC 8621: the `newState` of a `/set` is the state `/get`
will return). Here the applier assigns versions in arrival order: each
chunk and each write-through gets `checkpoint.seq + 1`. Because pulls and
commands are sequential on one driver, arrival order is server order. JMAP
uses this tier.

**Unordered** (neither) is not a core tier. A later adapter for a server
without either guarantee would have to declare it, and its users would see a
brief flicker when a stale read arrives. It can never lose data, because the
only decision made from absence runs on the server ([L1-kernel §5](L1-kernel.md#5-laws)).

## 4. Facts

Adapters produce the facts of [L2-algebra §3](L2-algebra.md#3-facts-and-the-join):
`Fact<ProviderId, MessageState>` for messages and `Fact<MailboxId, MailboxMeta>`
for mailboxes, where `MailboxMeta` is a mailbox's name, parent, and role.
`MessageMeta` is the message's immutable data, stored once by the applier:

- the envelope and display headers the list needs (subject, from, to, cc,
  date, preview, size, attachment flag, thread id, blob id);
- the `Message-ID`, normalized by the vocabulary crate's one function, used
  for exact lookups;
- `authored_local_id`, projected from the `X-Posthaste-Draft-Id` header. The
  core writes no such header; the column is reserved for a later draft-sync
  unit, so adding it does not change the applier.

A move is a message fact with a different `mailboxes` set, never a removal
and a new message.

## 5. The applier

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

The applier is the only writer of base. For each chunk, in one write
transaction, it:

1. assigns versions if the tier is linearizable;
2. stores any new `MessageMeta`, merges every fact with `join`, and applies
   the `Listing` if there is one;
3. stores the chunk's checkpoint.

A crash between chunks loses nothing: the next pull continues from the last
stored checkpoint. Write-through facts from the planner and the send unit
enter base through the same `join`, in the settle transaction
([L2-driver §2](L2-driver.md#2-the-loop)).

Applying a fact never touches the patch, authored, or journal planes. Those
units read base when they next poll.

## 6. Commands and outcomes

```rust
enum Command {
    Change  { messages: Vec<ProviderId>, delta: Delta },   // same delta for every message
    Destroy { messages: Vec<ProviderId> },
    Send    { local: LocalId, message_id: MessageIdHeader, content: Content },
    CreateMailbox { request: MailboxRequestId, parent: Option<MailboxId>, name: String },
    RenameMailbox { request: MailboxRequestId, id: MailboxId, name: String },
    DeleteMailbox { request: MailboxRequestId, id: MailboxId },
}

enum Outcome {
    Items(Vec<(ProviderId, ItemOutcome)>),     // for Change and Destroy, one per message
    Send(SendOutcome),
    Mailbox(MailboxOutcome),
}

enum ItemOutcome   { Applied { version: Option<Version> }, NotApplied(Reason), Rejected(Reason), Unknown }
enum SendOutcome   { Accepted, NotDispatched(Reason), Rejected(Reason), Unknown }
enum MailboxOutcome { Applied(Fact), NotApplied(Reason), Rejected(Reason), Unknown }
```

`Applied` and `Accepted` are known; `NotApplied`, `NotDispatched`, and
`Rejected` are refused; `Unknown` is unknown. A protocol that answers a batch
as a whole (an IMAP `UID STORE` over a set) reports the same class for every
item. JMAP reports each id separately.

`Change` and `Destroy` are idempotent, so they need no check. The other
commands carry **ensure semantics**: the adapter checks the server first, in
the same session.

| Command | Check | If the check finds it |
|---|---|---|
| `Send` | a message carrying `message_id` in the Sent mailbox | `Accepted` without sending again |
| `Send` (JMAP) | an email carrying `message_id` in Drafts, left by an earlier attempt | submit that email instead of creating another |
| `CreateMailbox` | a mailbox with `name` under `parent` | `Applied` with that mailbox |
| `DeleteMailbox` | the mailbox is gone | `Applied` |

This is how "it is not there" is decided by the server, not by base.

A connection that cannot be opened before the command is sent is not an
outcome: `execute` is not called while the account is unreachable
([L2-driver §4](L2-driver.md#4-offline-and-restarts)).

## 7. Adapter strategies

### JMAP (Stalwart, Fastmail)

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

- **Tier:** linearizable.
- **Identity:** Email and Mailbox ids, stable across mailbox changes
  (RFC 8621). A thread merge re-creates ids; that arrives as gone plus new.
- **Pull:** `Email/changes` and `Mailbox/changes` from the checkpoint state,
  then `/get` for the changed ids. `cannotCalculateChanges` is `Reset`.
- **Change:** `Email/set` with patch paths (`mailboxIds/<id>`,
  `keywords/<k>`), never whole-set writes.
- **Send:** in one request, `Email/set` creates the email in Drafts with
  `$draft`, and `EmailSubmission/set` submits it with `onSuccessUpdateEmail`
  moving it to Sent and removing `$draft`. On a refused submission the
  adapter destroys the email it created before answering.

### Gmail (IMAP and SMTP)

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K11]

- **Tier:** versioned, by `MODSEQ` (CONDSTORE).
- **Identity:** `X-GM-MSGID`; threads by `X-GM-THRID`.
- **Pull:** All Mail, Trash, and Spam. A message's `mailboxes` are its
  `X-GM-LABELS` plus its folder (Trash or Spam). Changes come from
  `CHANGEDSINCE` on each; a periodic `UID SEARCH ALL` listing provides the
  `Listing`, with `as_of` the `HIGHESTMODSEQ` read in the same session.
- **Change:** labels by `STORE ±X-GM-LABELS`, keywords by `STORE ±FLAGS`,
  both on All Mail; Trash and Spam by `MOVE`.
- **Send:** SMTP submission. Gmail files the message in Sent itself (A7).
  The ensure check searches All Mail for `rfc822msgid:` with `X-GM-RAW`.

Two Gmail facts must be confirmed against a live account before this
adapter is accepted: that CONDSTORE is offered, and that `MODSEQ` is one
sequence across All Mail, Trash, and Spam, so that versions compare across
them. If the second fails, the adapter keeps a message's version in the
space of the folder it was last seen in, and that design comes back for
review.

## 8. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| port-stateless | MUST | Adapters hold no state between calls beyond the connection; continuation state is the checkpoint. |
| promises-declared | MUST | Each account's tier and promises are fixed at connect time and read by the applier. |
| chunk-atomic | MUST | A chunk's facts, listing, and checkpoint commit in one transaction. |
| reset-safe | MUST | `Reset` leads to a full listing merged by version; it never deletes patch, authored, or journal rows. |
| move-is-state | MUST | A move reaches base as a message fact with new `mailboxes`, never as a removal plus a new message. |
| patch-paths | MUST | No adapter writes a whole mailbox or keyword set; changes are element additions and removals. |
| ensure-on-server | MUST | `Send`, `CreateMailbox`, and `DeleteMailbox` run their check against the server inside the command. |
| batch-classified | MUST | Every item of a batch command receives an outcome of one class. |
| exact-lookup | MUST | Authored messages are matched to base rows only by the normalized `Message-ID`. |
