---
title: "Algebra (L2)"
scope: L2
summary: "The instruction set of the mail core: MessageState (a message's mailboxes and keywords), Delta and Patch, the operations apply, compose, residual, and diff, versioned facts, and the join that merges them into base. Covers the types, the operations, the merge rules, and the laws, which are proven by exhaustive enumeration."
modified: 2026-12-15
reviewed: 2026-12-15
state: draft
depends:
  - path: docs/kernel/L1-kernel
dependents:
  - path: docs/kernel/L2-port
  - path: docs/kernel/L2-planner
  - path: docs/eph/DEVIATION-L2-kernel
---

# Algebra

[::state planned plan=docs/eph/DEVIATION-L2-kernel#K1]

The crate `posthaste-algebra` defines the data every other unit passes
around and the few operations on it. It has no I/O, no clock, and no
dependencies beyond the vocabulary crate. Everything in this document is a
total function, and every law in [§4](#4-laws) is proven.

## 1. State and change

```rust
struct MessageState {
    mailboxes: BTreeSet<MailboxId>,
    keywords:  BTreeSet<Keyword>,
}

struct Delta {                 // add and remove are disjoint in each set
    add:    MessageState,
    remove: MessageState,
}

enum Patch { Change(Delta), Destroy }
```

A `Delta` is relative: it names the elements to add and the elements to
remove, and leaves every other element as it is. That is what lets a local
change and a remote change to different elements of the same message both
survive. Gmail labels, JMAP mailboxes, and IMAP folders are all elements of
`mailboxes`; flags, `$seen`, and custom keywords are all elements of
`keywords`. A move is a delta that removes one mailbox and adds another.

`Destroy` deletes the message permanently. It is not a delta: once a message
has a `Destroy` patch, the planner refuses further changes to it, and
`compose` treats it as absorbing on either side.

The constructors keep `add` and `remove` disjoint, so an invalid delta
cannot be built.

## 2. Operations

Each operation works on each of the two sets separately; below, `s`, `t` are
sets and `d` is the matching half of a delta.

| Operation | Meaning | Definition |
|---|---|---|
| `apply(s, d)` | the state after `d` | `(s − d.remove) ∪ d.add` |
| `compose(a, b)` | `a`, then `b`, as one delta | `add: (a.add − b.remove) ∪ b.add`, `remove: (a.remove − b.add) ∪ b.remove` |
| `residual(s, d)` | the part of `d` that `s` does not already show | `add: d.add − s`, `remove: d.remove ∩ s` |
| `diff(s, t)` | the delta that turns `s` into `t` | `add: t − s`, `remove: s − t` |
| `∅` | the empty delta | `add: ∅`, `remove: ∅` |

These are the whole vocabulary of local change:

- a user action composes its delta into the message's patch;
- the view is `apply(base, patch)`;
- the planner sends `residual(base, patch)`, and the patch is retired when
  that is `∅`;
- undo composes `diff(view now, view before)`.

`compose(Destroy, _) = compose(_, Destroy) = Destroy`.

## 3. Facts and the join

The provider's side of the algebra is a **fact**: what the provider says a
message or mailbox is, at a version.

```rust
struct Version(u64);           // per account; totally ordered (L2-port §3)

enum Fact<Id, T> {
    Present { id: Id, value: T, version: Version },
    Gone    { id: Id, version: Version },
}

struct WriteThrough { id: ProviderId, delta: Delta, version: Version }   // our own known change
struct RemoveAbsent<Id> { keep: CompleteIdSet<Id>, as_of: Version }       // a complete listing of the account

enum Entry<T> {
    Present { value: T, version: Version, origin: Origin },   // Origin = Fact | WriteThrough
    Gone    { version: Version },
}
```

The join is generic over the value. Base uses it twice: messages hold
`Entry<MessageState>`, and mailboxes hold `Entry<MailboxMeta>` (name,
parent, role, defined by the port). A message's immutable data (headers,
addresses, size, thread, blob id, the projected `Message-ID`) travels beside
its first fact in the port's chunk and is stored once
([L2-port §4](L2-port.md#4-facts)); the algebra never sees it.

Base holds at most one `Entry` per id. `join(entry, fact)` merges a fact
into it; an id with no entry yet takes the fact as its entry, and a
write-through to an id with no entry is dropped:

1. A `Present` or `Gone` fact replaces the entry when its version is higher.
   On an equal version, `Gone` replaces `Present`, and a fact replaces a
   value whose origin is write-through. Otherwise the fact is dropped.
2. A `WriteThrough` applies its delta to a present entry with a lower
   version, and the result takes the write-through's version and origin. It
   is dropped if the entry is gone or already at that version or higher.
3. A `RemoveAbsent` turns every present entry whose id is not in `keep` and
   whose version is at most `as_of` into `Gone { as_of }`. An entry written
   after the listing has a higher version and survives.

**Coherence.** A version names one state of an object: two facts about the
same id at the same version carry the same value (promise A2,
[L2-port §2](L2-port.md#2-promises)). The join's laws hold under that
precondition; without it, "otherwise the fact is dropped" would make the
result depend on arrival order.

`Gone` entries are tombstones. They stay in base so that a stale fact about
a deleted message cannot bring it back.

A write-through carries only what our command changed. After it, the
elements it touched show the server's value at its version; the other
elements may be older until the next pull brings a full fact. A stale pull,
with a lower version, cannot undo either.

## 4. Laws

Proven by exhaustive enumeration in CI. The set operations are pointwise:
each element's result depends only on that element's membership in the
inputs. So enumerating every per-element case (in or out of the state;
added, removed, or untouched by each delta) proves a law for all sets, not
just small ones. The join laws are enumerated over versions 0–3, two
values, both origins, and gone.

| ID | Law |
|---|---|
| apply-compose | `apply(apply(s, a), b) = apply(s, compose(a, b))` |
| compose-monoid | `compose` is associative, and `∅` is its identity on both sides |
| apply-idempotent | `apply(apply(s, d), d) = apply(s, d)` |
| residual-enough | `apply(s, residual(s, d)) = apply(s, d)` |
| residual-done | `residual(apply(s, d), d) = ∅` |
| residual-within | `residual(s, d).add ⊆ d.add` and `residual(s, d).remove ⊆ d.remove` |
| diff-reaches | `apply(s, diff(s, t)) = t` |
| disjoint-kept | `compose`, `residual`, and `diff` return disjoint deltas |
| join-semilattice | over coherent full and gone facts, `join` is commutative, associative, and idempotent, so the order in which facts arrive does not change base |
| join-monotone | no `join`, write-through, or `RemoveAbsent` lowers an entry's version |
| stale-ignored | a fact whose version is below the entry's changes nothing |
| listing-safe | `RemoveAbsent` never removes an entry whose version is above `as_of` |

## 5. Assertions

| ID | Sev. | Assertion |
|---|---|---|
| algebra-total | MUST | Every operation is a total function over valid values; invalid deltas are not constructible. |
| laws-proven | MUST | Every law in [§4](#4-laws) has an exhaustive proof that runs in CI. |
| one-merge | MUST | Base changes only through `join` and `RemoveAbsent`. |
| tombstones-kept | MUST | A gone entry keeps its version so that no lower-versioned fact can resurrect it. |
