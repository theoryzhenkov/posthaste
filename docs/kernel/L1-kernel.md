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
    fn next_deadline(&self) -> Option<Deadline>;  // when the shell should next send a Tick
}

struct Step {
    kernel: Kernel,                           // the next state
    effects: Vec<Effect>,
    base: BaseDiff,                           // changes to base; usually empty
}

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
and the shell records it. `Tick` and `Restarted` are addressed to every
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
crash means: an intent that was in flight is safe to re-send (intents are
idempotent deltas), while a send that was in flight becomes uncertain.

### Base is input and output, never state

Base, every message the provider holds as last observed, is not kernel
state. It lives only in the store, and the kernel keeps no copy of it. Kernel
state holds only what the kernel alone owns: authored entities, intents,
snoozes, checkpoints, cycle markers, and the counter that mints `CallId`s.
An authored entity records which provider copies of it sync has observed
([L2-authored-mail §4](L2-authored-mail.md#4-copies)); that record is updated
by the same step that emits the base diff, from the same rows, so it cannot
drift from base.
That is in-flight work, small enough for `step` to return a new value on
every event.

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
and decides whether to re-issue them. Every effect the kernel emits is safe to
re-issue — provider writes are deltas or carry deterministic ids — or its
machine moves to an explicit uncertain state instead of re-issuing.

No mail state changes outside this loop. Service code does not write
lifecycle state, identity tables, or view rows directly.

## 4. Time

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K4]

The shell stamps every event with `Clocks`, a monotonic reading (undo-send
holds, backoff) and a wall reading (send-later), taken when it steps the
event. The kernel never reads a clock. A transition that sets a deadline
computes it from the stamp of the event that caused it.

Deadlines pass only on `Tick`. "The undo window has passed" is the
transition `Held → Dispatching` on a `Tick` whose stamp is past the due time,
recorded in state like any other transition, not a comparison made at read
time. The shell asks `next_deadline()` after each commit and ticks then, so
it never polls. Tests drive time by choosing stamps and sending ticks.

A monotonic clock restarts with the process, so a monotonic deadline from
before a crash means nothing after it. `Restarted` re-arms every monotonic
deadline from its own stamp; wall deadlines are kept.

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
| effects-reissuable | MUST | Re-issuing any persisted effect after `Restarted` leaves provider state unchanged, or the effect's machine is in an explicit uncertain state and is not re-issued. |
| time-as-input | MUST | The kernel reads no clock; it uses only event stamps, and every deadline passes on a `Tick`. |
| deterministic | MUST | `step` is a function of the state, the stamp, the config, and the event; `CallId`s are minted from state. |
| view-single-writer | MUST | Only the commit path can write the materialized view; no other code holds `OverlayWrite`. |
| view-equals-fold | MUST | After every step, the materialized overlay equals `view()` of the persisted state, and the `*_effective` views equal the reference model's fold of `view()` over base (I4). |
| send-at-most-once | MUST | A send is dispatched to the provider at most once per user decision to send or retry (I1). |
| send-never-lost | MUST | An accepted send ends `Delivered` and retires, or rests in a user-visible state; it never disappears silently (I2). |
| drafts-xor-sent | MUST | An authored message is visible in Drafts or in Sent, never both, and never neither unless discarded (I3). |
| no-loss-by-absence | MUST | No base message is removed except by an authoritative removal or a complete id set (I5, [L2-sync](L2-sync.md)). |
| progress | MUST | With a healthy provider and advancing ticks, every machine reaches a terminal or user-visible resting state within a bounded number of steps (I6). |
| undo-inverse | SHOULD | Undoing a user action restores the previous `view()` (I7). |
| model-checked | MUST | The kernel's tests include state-machine property tests that run random interleavings of commands, provider outcomes with injected faults, remote deltas, ticks, and restarts against a reference model, checking every MUST above after each step. |
