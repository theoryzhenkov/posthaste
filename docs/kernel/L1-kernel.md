---
title: "Mail kernel (L1)"
scope: L1
summary: "The mail kernel: one pure crate that decides every mail lifecycle as typed state machines — step(state, event) -> (state, effects) — while the backend shell persists, executes, and feeds results back. Covers the boundary, the step contract, commit discipline, time and identity as inputs, the single derived view, and the invariants every mail workflow must satisfy."
modified: 2026-12-14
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
    fn step(&self, event: Event) -> Result<(Kernel, Vec<Effect>), Rejected>;
    fn view(&self) -> View;
}

enum Event {
    User(Command),                            // a typed user/script command
    Provider(CallId, ProviderOutcome),        // the result of an Effect::Execute
    Remote(RemoteDelta),                      // what sync observed
    Tick(Clocks),                             // the only source of time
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
a late answer to a superseded attempt; it is ignored, and the shell records
that it was.

`Restarted` is an ordinary event. The kernel decides, per machine, what a
crash means: an intent that was in flight is safe to re-send (intents are
idempotent deltas), while a send that was in flight becomes uncertain.

## 3. Commit discipline

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K3]

The shell runs one loop per account:

1. read the persisted kernel state;
2. `step` it with the next event;
3. in **one SQLite transaction**, persist the new state, the effects, and the
   view diff;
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

Time enters only as `Tick(Clocks)`, carrying a monotonic reading (undo-send
holds) and a wall reading (send-later). The kernel never reads a clock.
"The undo window has passed" is the transition `Held → Sending` on a `Tick`,
recorded in state like any other transition, not a comparison made at read
time. Tests drive time by sending ticks.

## 5. Identity

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K12]

A message reference is `Remote(ProviderId)` or `Authored(LocalId)`. A
`LocalId` is minted by the backend when the user starts writing and never
changes; the provider ids an authored message acquires are attributes of its
state, not replacements for its identity ([L2-authored-mail §1](L2-authored-mail.md#1-identity)).
Id newtypes have private fields and no `Default`; an empty or mixed-kind id is
not constructible.

## 6. The view

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K7]

What the user sees is `view()`: base with authored mail and pending intents
folded over it. It is the only place visibility is decided.

The shell may materialize the view into SQL tables (the overlay planes read
through the `*_effective` views) so queries and search run in SQLite. The
materialization is a cache with one writer: it is written only by applying a
`view()` diff, inside the commit transaction of §3, through a write
capability (`OverlayWrite`) that only the commit path holds — the same
witness pattern as `BaseWrite` for base. A full rebuild from persisted
kernel state is always legal and is the recovery path.

## 7. Assertions

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K14]

| ID | Sev. | Assertion |
|---|---|---|
| kernel-pure | MUST | `posthaste-kernel` depends on no async runtime, I/O, database, clock, or RNG crate; CI rejects such a dependency. |
| step-total | MUST | Every `(state, event)` pair either has a declared transition or returns `Rejected` with the state unchanged. |
| no-side-flags | MUST | Lifecycle state is carried only by the machine enums; no lifecycle is derived from combinations of other fields. |
| single-commit | MUST | A step's new state, its effects, and its view diff are persisted in one transaction. |
| effects-reissuable | MUST | Re-issuing any persisted effect after `Restarted` leaves provider state unchanged, or the effect's machine is in an explicit uncertain state and is not re-issued. |
| time-as-input | MUST | The kernel reads no clock; every time-dependent transition is caused by a `Tick`. |
| view-single-writer | MUST | Only the commit path can write the materialized view; no other code holds `OverlayWrite`. |
| view-equals-fold | MUST | After every step, the materialized view equals `view()` of the persisted state (I4). |
| send-at-most-once | MUST | A send is dispatched to the provider at most once per user decision to send or retry (I1). |
| send-never-lost | MUST | An accepted send ends `Filed` or rests in a user-visible state; it never disappears silently (I2). |
| drafts-xor-sent | MUST | An authored message is visible in Drafts or in Sent, never both, and never neither unless discarded (I3). |
| no-loss-by-absence | MUST | No base message is removed except by an authoritative removal or a complete id set (I5, [L2-sync](L2-sync.md)). |
| progress | MUST | With a healthy provider and advancing ticks, every machine reaches a terminal or user-visible resting state within a bounded number of steps (I6). |
| undo-inverse | SHOULD | Undoing a user action restores the previous `view()` (I7). |
| model-checked | MUST | The kernel's tests include state-machine property tests that run random interleavings of commands, provider outcomes with injected faults, remote deltas, ticks, and restarts against a reference model, checking every MUST above after each step. |
