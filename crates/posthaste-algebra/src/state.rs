use alloc::collections::BTreeSet;
use core::fmt;

use posthaste_vocab::{Keyword, MailboxId};
use serde::{Deserialize, Serialize};

/// The mailboxes and keywords of one message.
///
/// Gmail labels, JMAP mailboxes, and IMAP folders are all elements of
/// `mailboxes`; flags, `$seen`, and custom keywords are all elements of
/// `keywords`.
///
/// @spec docs/kernel/L2-algebra#1-state-and-change
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageState {
    pub mailboxes: BTreeSet<MailboxId>,
    pub keywords: BTreeSet<Keyword>,
}

impl MessageState {
    fn minus(&self, other: &Self) -> Self {
        Self {
            mailboxes: &self.mailboxes - &other.mailboxes,
            keywords: &self.keywords - &other.keywords,
        }
    }

    fn union(&self, other: &Self) -> Self {
        Self {
            mailboxes: &self.mailboxes | &other.mailboxes,
            keywords: &self.keywords | &other.keywords,
        }
    }

    fn intersection(&self, other: &Self) -> Self {
        Self {
            mailboxes: &self.mailboxes & &other.mailboxes,
            keywords: &self.keywords & &other.keywords,
        }
    }

    fn is_disjoint(&self, other: &Self) -> bool {
        self.mailboxes.is_disjoint(&other.mailboxes) && self.keywords.is_disjoint(&other.keywords)
    }
}

/// A `Delta` was asked to add and remove the same element.
///
/// @spec docs/kernel/L2-algebra#1-state-and-change
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlappingDelta;

impl fmt::Display for OverlappingDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a delta cannot add and remove the same element")
    }
}

impl core::error::Error for OverlappingDelta {}

/// A relative change: the elements to add and the elements to remove, leaving
/// every other element as it is. `add` and `remove` are disjoint; the fields
/// are private and every constructor, including deserialization, enforces it.
///
/// @spec docs/kernel/L2-algebra#1-state-and-change
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "DeltaParts")]
pub struct Delta {
    add: MessageState,
    remove: MessageState,
}

/// The unchecked wire form of a [`Delta`].
#[derive(Deserialize)]
struct DeltaParts {
    add: MessageState,
    remove: MessageState,
}

impl TryFrom<DeltaParts> for Delta {
    type Error = OverlappingDelta;

    fn try_from(parts: DeltaParts) -> Result<Self, Self::Error> {
        Self::new(parts.add, parts.remove)
    }
}

impl Delta {
    /// The empty delta, `∅`.
    pub fn empty() -> Self {
        Self {
            add: MessageState::default(),
            remove: MessageState::default(),
        }
    }

    /// A delta that only adds.
    pub fn adding(add: MessageState) -> Self {
        Self {
            add,
            remove: MessageState::default(),
        }
    }

    /// A delta that only removes.
    pub fn removing(remove: MessageState) -> Self {
        Self {
            add: MessageState::default(),
            remove,
        }
    }

    /// A delta that adds `add` and removes `remove`; fails if they overlap.
    pub fn new(add: MessageState, remove: MessageState) -> Result<Self, OverlappingDelta> {
        if add.is_disjoint(&remove) {
            Ok(Self { add, remove })
        } else {
            Err(OverlappingDelta)
        }
    }

    pub fn add(&self) -> &MessageState {
        &self.add
    }

    pub fn remove(&self) -> &MessageState {
        &self.remove
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::empty()
    }
}

/// The local change recorded for one message: a delta, or its permanent
/// deletion.
///
/// @spec docs/kernel/L2-algebra#1-state-and-change
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Patch {
    Change(Delta),
    Destroy,
}

/// The state after `d`: `(s − d.remove) ∪ d.add`.
///
/// @spec docs/kernel/L2-algebra#2-operations
pub fn apply(s: &MessageState, d: &Delta) -> MessageState {
    s.minus(&d.remove).union(&d.add)
}

/// `a`, then `b`, as one delta.
///
/// @spec docs/kernel/L2-algebra#2-operations
pub fn compose(a: &Delta, b: &Delta) -> Delta {
    // Disjoint because each half of the result is built from disjoint parts
    // (law `disjoint-kept`).
    Delta {
        add: a.add.minus(&b.remove).union(&b.add),
        remove: a.remove.minus(&b.add).union(&b.remove),
    }
}

/// `a`, then `b`, as one patch. `Destroy` absorbs: `compose(Change(_), Destroy)
/// = Destroy`, and a destroyed message takes no further change.
///
/// @spec docs/kernel/L2-algebra#2-operations
pub fn compose_patch(a: &Patch, b: &Patch) -> Patch {
    match (a, b) {
        (Patch::Change(a), Patch::Change(b)) => Patch::Change(compose(a, b)),
        (Patch::Destroy, _) | (_, Patch::Destroy) => Patch::Destroy,
    }
}

/// The part of `d` that `s` does not already show.
///
/// @spec docs/kernel/L2-algebra#2-operations
pub fn residual(s: &MessageState, d: &Delta) -> Delta {
    Delta {
        add: d.add.minus(s),
        remove: d.remove.intersection(s),
    }
}

/// The delta that turns `s` into `t`.
///
/// @spec docs/kernel/L2-algebra#2-operations
pub fn diff(s: &MessageState, t: &MessageState) -> Delta {
    Delta {
        add: t.minus(s),
        remove: s.minus(t),
    }
}
