---
title: "Mail kernel (L1)"
scope: L1
summary: "The mail kernel: one pure crate that decides every mail lifecycle as typed state machines — step(state, event) -> (state, effects, base diff) — while the backend shell persists, executes, and feeds results back. Covers the boundary, the step contract, commit discipline, time and identity as inputs, base as store-owned input and output, the single derived view, and the invariants every mail workflow must satisfy."
modified: 2026-12-15
reviewed: 2026-12-14
state: draft
depends:
  - path: docs/architecture/L1-architecture
  - path: docs/state/mail/L1
dependents:
  - path: docs/kernel/L2-authored-mail
  - path: docs/kernel/L2-intents
  - path: docs/kernel/L2-sync
  - path: docs/backend/L2-optimism
  - path: docs/backend/L1-backend
  - path: docs/eph/DEVIATION-L2-kernel
---

# Mail kernel

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K1]

The kernel decides what happens to mail. Given the current state and one
event — a user command, a provider's answer, a sync observation, the passage
of time — it returns the next state and the effects the world must carry out.
It never performs those effects itself. Everything that touches the world is
the **shell**: the SQLite store, the provider gateways, timers, the API. The
shell feeds events in, persists what comes out, executes the effects, and
feeds their results back in as new events.

The point of the split is that every mail workflow becomes a pure function
that can be tested exhaustively. "A send is delivered at most once" stops
being a property of call order across async code and becomes a property of
one transition table, checked by a model.

## 1. Boundary

The kernel is one crate, `posthaste-kernel`. It has no async runtime, no I/O,
no SQL, no clock, and no randomness; its dependencies are the domain
vocabulary and `serde`. It owns:

- the lifecycle of **authored mail** — drafts and sends ([L2-authored-mail](L2-authored-mail.md));
- the lifecycle of **intents** on existing mail — keywords, mailbox membership,
  destroy ([L2-intents](L2-intents.md));
- the meaning of **sync observations** — what a remote change does to base and
  to pending work ([L2-sync](L2-sync.md));
- the **view**: what the user sees, as one function of the above.

It does not own transport, connection management, scheduling, the storage
format, query evaluation (SQL over the effective views stays in the store),
account configuration, or secrets. Account runtimes, push, and backoff
timers live in the shell; they decide *when* to produce events, never *what*
an event means.

## 2. The step contract

```rust
impl Kernel {
    fn step(&self, at: Clocks, config: &Config, event: Event) -> Result<Step, Rejected>;
    fn view(&self) -> View;
    fn next_deadline(&self) -> Deadlines;      // when the shell should next send a Tick
}

struct Step {
    kernel: Kernel,                           // the next state
    effects: Vec<Effect>,
    base: BaseDiff,                           // changes to base; usually empty
    retired: Vec<Retired>,                    // entities and intents that left, with their Retirement
}

struct Deadlines { mono: Option<Instant>, wall: Option<Timestamp> } // the two clocks do not compare

enum Event {
    User(Command),                            // a typed user/script command
    Provider(CallId, ProviderOutcome),        // the result of an Effect::Execute
    Remote(RemoteDelta),                      // what sync observed, and cycle markers
    Tick,                                     // lets deadlines pass
    Restarted,                                // the shell came back up
}

enum Effect {
    Execute(CallId, ProviderCommand),         // save/destroy draft, send, apply a delta
    Fetch(Checkpoint),                        // request a sync from a position
    Notify(Notice),                           // user-facing notice
}
```

Every lifecycle is a Rust enum whose variants carry exactly the data valid in
that state, and every transition is one arm of one `match`. There are no
lifecycle flags beside the enum, no fields that are meaningful only in some
states, and no state derived from combinations of other fields.

An event with no transition from the current state is **rejected**: `step`
returns `Rejected` and the state is unchanged. A rejected user command becomes
an error reply. A provider outcome whose `CallId` matches no in-flight call is
a late answer to a superseded attempt: `step` returns `Rejected::Superseded`,
and the shell records it. A provider outcome for a call that *is* in flight is
never rejected, because the call is spent and no second answer will come: an
answer that does not fit its call is an unknown outcome
([§4](#4-time-and-causality)). `Tick` and `Restarted` are addressed to every
machine; a machine with no transition for them is unchanged, and they are
never rejected.

The kernel mints `CallId`s from a counter in its state, so minting is
deterministic and an id is never reused. Each in-flight call is recorded with
the kind of command it carries, and `ProviderOutcome` has one variant per kind
([L2-sync §1](L2-sync.md#1-the-provider-port)), so an outcome is only ever
matched against a call of its own kind. `Config` holds the shell's numbers
(undo window, attempt caps, backoff schedules); it is an input to `step`, not
part of the persisted state.

`Restarted` is an ordinary event. The kernel decides, per machine, what a
crash means. Every command that was in flight has an unknown outcome
([§4](#4-time-and-causality)); an intent is re-sent once its target settles
(intents are idempotent deltas), while a send becomes uncertain.

### Base is input and output, never state

Base, every message the provider holds as last observed, is not kernel
state. It lives only in the store, and the kernel keeps no copy of it. Kernel
state holds only what the kernel alone owns: authored entities, intents,
snoozes, checkpoints, cycle markers, and the counter that mints `CallId`s.
That is in-flight work, small enough for `step` to return a new value on
every event. An authored entity also records which provider copies of it
sync has observed ([L2-authored-mail §4](L2-authored-mail.md#4-copies)); that
record is updated by the same step that emits the base diff, from the same
rows, so it cannot drift from base.

The kernel touches base in two directions:

- **In, carried by the event.** A command that targets existing mail carries
  the base facts it is decided against: for each target, its mailboxes and
  keywords as base holds them (`BaseFacts`), and for adoption, the base draft
  row. The shell reads them from the base tables, never from the folded
  views, inside the commit transaction of [§3](#3-commit-discipline). There is
  one writer per account, so the facts cannot be stale. The kernel folds its
  own pending intents over them. A command whose facts do not cover every
  target is rejected. Remote deltas and provider readbacks already carry
  their rows, and no other event needs base.
- **Out, as a `BaseDiff`.** Every change to base is part of a step's output:
  upserts, authoritative removals, and removal by absence, which can only be
  constructed from a `CompleteIdSet` ([L2-sync §3](L2-sync.md#3-remote-deltas)).
  The commit path applies the diff through `BaseWrite`.

Base can hold hundreds of thousands of messages. Holding it in kernel state
would mean copying it on every step, or keeping a second persisted copy that
can drift from the store's (owner decision, 2026-12-15).

## 3. Commit discipline

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K3]

The shell runs one loop per account:

1. read the persisted kernel state;
2. `step` it with the next event;
3. in **one SQLite transaction**, persist the new state, the effects, the
   base diff, and the view diff;
4. execute the committed effects;
5. turn each result into an event and go to 2.

Effects are persisted before they run, so a crash between commit and
execution loses nothing: on `Restarted` the kernel sees the pending effects
and decides whether to re-issue them. A pending effect's outcome is unknown,
so its scope settles first ([§4](#4-time-and-causality)); after that, every
effect is safe to re-issue — provider writes are deltas or carry
deterministic ids — or its machine has moved to an explicit uncertain state
instead of re-issuing.

No mail state changes outside this loop. Service code does not write
lifecycle state, identity tables, or view rows directly.

## 4. Time and causality

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K4]

### Time

The shell stamps every event with `Clocks`, a monotonic reading (undo-send
holds, backoff, settling) and a wall reading (send-later), taken when it
steps the event. The kernel never reads a clock. A transition that sets a
monotonic deadline computes it from the stamp of the event that caused it;
no command carries a monotonic `Instant`.

Deadlines pass only on `Tick`. "The undo window has passed" is the
transition `Held → Dispatching` on a `Tick` whose stamp is past the due time,
recorded in state like any other transition, not a comparison made at read
time. The shell asks `next_deadline()` after each commit and ticks then, so
it never polls. A deadline that has passed but is still blocked (a wall
hold waiting for its scope to settle) is reported again until it can fire,
so the shell ticks at the earliest reported reading of each clock. Tests
drive time by choosing stamps and sending ticks.

A monotonic clock restarts with the process, so a monotonic deadline from
before a crash means nothing after it. `Restarted` re-arms every monotonic
deadline from its own stamp; wall deadlines are kept.

### Observations and causality

The kernel decides from observations: rows a sync cycle fetched, and what a
provider command reported. Its own commands change what it observes, so an
observation taken before a command may describe objects that have since
changed. One rule governs every decision made from observations, in every
machine. The provider behaviour it relies on is stated as axioms in
[L2-sync §1](L2-sync.md#axioms); the kernel's guarantees hold under those
axioms and nothing stronger.

**One logical clock.** The counter that mints `CallId`s also stamps every
sync cycle when it starts. Every command and every cycle therefore has a
`Seq`, and `Seq` order is the order in which the kernel issued them.

**Scopes.** Every provider command declares the scope it may affect:
`Copies(LocalId)` for the commands of an authored message (saves, destroys,
filing, and the send itself), and `Message(ProviderId)` for an intent's
delta. Axiom P1 bounds a command's effect to its scope.

**Every outcome is an observation, a refusal, or unknown.** The outcome types
classify themselves ([L2-sync §1](L2-sync.md#1-the-provider-port)):

- an outcome with a **readback** states what the command did to its scope. It
  is an observation as current as anything a fetch could return, and it is
  recorded as one;
- a **refusal** (not dispatched, not applied, rejected) proves the command
  changed nothing, apart from any objects its readback lists;
- everything else is **unknown**: a lost response, a crash with the command in
  flight (`Restarted`), or an answer that does not fit the call it answers.

**Observations of one object are ordered.** Every observation carries the
`Seq` it was taken at: rows from a sync cycle carry the cycle's start `Seq`,
and a readback carries a `Seq` minted when its outcome is processed. For each
object the kernel keeps only its latest observation, including an
observation that it is gone:

```rust
struct Observed<T> { value: T, seen: Seq }
```

An older observation never replaces a newer one, whether it reports the
object's presence, its properties, or its absence. A fetch issued before a
command was answered can be delivered after the answer, and it may describe
the object as it was before the command; it is ignored for that object. A
fetch issued after the answer was processed reflects the command (axiom P5),
so it replaces the readback. A record that an object is gone is dropped once
a cycle that started after it completes, because no fetch older than it can
still arrive.

**Unknown unsettles the scope.** A command with an unknown outcome may still
land at any stamp strictly before `settle_at`, the outcome's stamp plus the
settle bound `T` (axiom P4). Its scope becomes unsettled:

```rust
enum Observations { Current, Unsettled { since: Seq, settle_at: Instant } } // settle_at = now + T
```

While a scope is `Unsettled`:

1. no new command is issued to it before `settle_at`;
2. no decision that depends on **absence** or on a **mutable property** of an
   object in it is made until a sync cycle that started at or after
   `settle_at` has completed. The scope is then `Current` again (axiom P5).

Absence decisions are "nothing is there, so create it" and "nothing is left,
so retire". Mutable-property decisions are "this copy is still a draft, so
destroy it". **Monotonic facts need no settling**: evidence of an irreversible
fact, such as a Sent copy carrying our `Message-ID` proving delivery, is used
whenever it is observed, because no later write can make it false.

Decisions that must wait take a `Current` witness, which only a scope whose
observations are `Current` can produce. A decision that skips the rule does
not compile. A further unknown outcome on an unsettled scope moves `since`
and `settle_at` forward; it never shortens them. `Restarted` replaces a
pre-crash `settle_at` with one from its own stamp, because a monotonic
reading from before the crash cannot be compared with one after it.

## 5. Identity

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K5]

A message reference is `Remote(ProviderId)` or `Authored(LocalId)`. A
`LocalId` is minted by the backend when the user starts writing and never
changes; the provider ids an authored message acquires are attributes of its
state, not replacements for its identity ([L2-authored-mail §1](L2-authored-mail.md#1-identity)).
Id newtypes have private fields and no `Default`; an empty or mixed-kind id is
not constructible.

## 6. The view

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

What the user sees is base with authored mail and pending intents folded
over it. `view()` returns the **overlay**: authored rows, the base copies they
hide ([L2-authored-mail §4](L2-authored-mail.md#4-base-copies)), and the
pending intent deltas. Every visibility decision is made there.

The shell materializes the overlay into SQL tables, and the `*_effective`
views fold it over base so queries and search run in SQLite. The fold is a
mechanical join that decides nothing on its own. The overlay tables are a
cache with one writer: they are written only by applying a `view()` diff,
inside the commit transaction of §3, through a write capability
(`OverlayWrite`) that only the commit path holds, the same witness pattern as
`BaseWrite` for base. A full rebuild from persisted kernel state is always
legal and is the recovery path.

Because the fold runs in SQL, it is checked against a reference: the model
of [§7](#7-assertions) holds a small base in memory, folds `view()` over it in
Rust, and property tests compare that with the `*_effective` views after
every step.

## 7. Assertions

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K14]

| ID | Sev. | Assertion |
|---|---|---|
| kernel-pure | MUST | `posthaste-kernel` depends on no async runtime, I/O, database, clock, or RNG crate; CI rejects such a dependency. |
| step-total | MUST | Every `(state, event)` pair either has a declared transition or returns `Rejected` with the state unchanged. |
| no-side-flags | MUST | Lifecycle state is carried only by the machine enums; no lifecycle is derived from combinations of other fields. |
| single-commit | MUST | A step's new state, its effects, its base diff, and its view diff are persisted in one transaction. |
| base-not-state | MUST | Kernel state holds no base messages, only the observed copies of its own authored entities; base changes leave the kernel only as a `BaseDiff`, applied by the commit path through `BaseWrite`. |
| facts-from-base | MUST | `BaseFacts` are read from the base tables, never the folded views, inside the commit transaction of the step they feed; a command missing facts for a target is rejected. |
| effects-reissuable | MUST | Re-issuing any persisted effect after `Restarted`, once its scope has settled, leaves provider state unchanged, or the effect's machine is in an explicit uncertain state and is not re-issued. |
| time-as-input | MUST | The kernel reads no clock; it uses only event stamps, and every deadline passes on a `Tick`. |
| deterministic | MUST | `step` is a function of the state, the stamp, the config, and the event; `CallId`s and cycle `Seq`s are minted from state. |
| live-call-resolves | MUST | An outcome for an in-flight call is never rejected; one that does not fit its call is unknown. |
| outcome-classified | MUST | Every outcome type classifies each of its variants as observation, refusal, or unknown; the kernel handles outcomes only through that classification. |
| unknown-unsettles | MUST | An unknown outcome, including a command in flight at `Restarted`, makes its scope `Unsettled` until `now + T`. |
| no-write-while-settling | MUST | No command is issued to a scope before its `settle_at`. |
| settled-decisions | MUST | A decision on absence or on a mutable property requires a `Current` witness for its scope; a scope becomes `Current` only when a cycle that started at or after `settle_at` completes. |
| monotonic-evidence | MUST | Only evidence of irreversible facts is used without a `Current` witness. |
| observations-ordered | MUST | For each object only the observation with the greatest `Seq` is kept; an older presence, property, or absence never replaces a newer one. |
| view-single-writer | MUST | Only the commit path can write the materialized view; no other code holds `OverlayWrite`. |
| view-equals-fold | MUST | After every step, the materialized overlay equals `view()` of the persisted state, and the `*_effective` views equal the reference model's fold of `view()` over base (I4). |
| send-at-most-once | MUST | A send is dispatched to the provider at most once per user decision to send or retry (I1). |
| send-never-lost | MUST | An accepted send ends `Delivered` and retires, or rests in a user-visible state; it never disappears silently (I2). |
| drafts-xor-sent | MUST | An authored message is visible in Drafts or in Sent, never both, and never neither unless discarded (I3). |
| no-loss-by-absence | MUST | No base message is removed except by an authoritative removal or a complete id set (I5, [L2-sync](L2-sync.md)). |
| progress | MUST | With a healthy provider and advancing ticks, every machine reaches a terminal or user-visible resting state within a bounded number of steps (I6). |
| undo-inverse | SHOULD | Undoing a user action restores the previous `view()` (I7). |
| model-checked | MUST | A model checker explores every interleaving, within stated bounds, of user commands, provider outcomes, remote deltas, cycles, ticks, restarts, and foreign writes, against a simulated provider that obeys exactly the axioms of [L2-sync §1](L2-sync.md#axioms) (including lingering commands up to `T`); it runs the real `step` and checks every MUST above after each step, and the liveness MUSTs on every path. |
