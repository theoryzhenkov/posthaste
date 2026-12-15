use alloc::collections::BTreeSet;

use posthaste_vocab::ProviderId;
use serde::{Deserialize, Serialize};

use crate::state::{apply, Delta, MessageState};

/// A point in an account's history; totally ordered.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Version(pub u64);

/// What the provider says a message or mailbox is, at a version.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Fact<Id, T> {
    Present { id: Id, value: T, version: Version },
    Gone { id: Id, version: Version },
}

/// Our own command's known effect on one message: only what it changed.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WriteThrough {
    pub id: ProviderId,
    pub delta: Delta,
    pub version: Version,
}

/// Every id in a complete listing of the account. The constructor is the
/// claim that the listing is complete; the port makes it only for one.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompleteIdSet<Id: Ord>(BTreeSet<Id>);

impl<Id: Ord> CompleteIdSet<Id> {
    pub fn new(ids: BTreeSet<Id>) -> Self {
        Self(ids)
    }

    pub fn contains(&self, id: &Id) -> bool {
        self.0.contains(id)
    }
}

/// A complete listing of the account as of a version.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RemoveAbsent<Id: Ord> {
    pub keep: CompleteIdSet<Id>,
    pub as_of: Version,
}

/// Where a present entry's value came from.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Origin {
    Fact,
    WriteThrough,
}

/// What base holds for one id. `Gone` is a tombstone: it keeps its version so
/// a stale fact cannot bring the id back.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Entry<T> {
    Present {
        value: T,
        version: Version,
        origin: Origin,
    },
    Gone {
        version: Version,
    },
}

impl<T> Entry<T> {
    pub fn version(&self) -> Version {
        match self {
            Self::Present { version, .. } | Self::Gone { version } => *version,
        }
    }
}

impl<T: Clone> Entry<T> {
    fn from_fact<Id>(fact: &Fact<Id, T>) -> Self {
        match fact {
            Fact::Present { value, version, .. } => Self::Present {
                value: value.clone(),
                version: *version,
                origin: Origin::Fact,
            },
            Fact::Gone { version, .. } => Self::Gone { version: *version },
        }
    }
}

/// Merges a fact into the entry for its id (`None` if base has none).
///
/// A higher version replaces the entry. On an equal version, `Gone` replaces
/// `Present`, and a fact replaces a write-through value. Otherwise the fact is
/// dropped.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
pub fn join<Id, T: Clone>(entry: Option<&Entry<T>>, fact: &Fact<Id, T>) -> Entry<T> {
    let incoming = Entry::from_fact(fact);
    let Some(current) = entry else {
        return incoming;
    };
    if replaces(&incoming, current) {
        incoming
    } else {
        current.clone()
    }
}

/// Whether `incoming` (built from a fact) displaces `current`.
fn replaces<T>(incoming: &Entry<T>, current: &Entry<T>) -> bool {
    if incoming.version() != current.version() {
        return incoming.version() > current.version();
    }
    matches!(
        (incoming, current),
        (Entry::Gone { .. }, Entry::Present { .. })
            | (
                Entry::Present { .. },
                Entry::Present {
                    origin: Origin::WriteThrough,
                    ..
                }
            )
    )
}

/// Applies a write-through to the entry for its id. Only a present entry with
/// a lower version changes; the result takes the write-through's version and
/// origin. Anything else is returned as it was.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
pub fn apply_write_through(
    entry: Option<&Entry<MessageState>>,
    write: &WriteThrough,
) -> Option<Entry<MessageState>> {
    match entry {
        Some(Entry::Present { value, version, .. }) if *version < write.version => {
            Some(Entry::Present {
                value: apply(value, &write.delta),
                version: write.version,
                origin: Origin::WriteThrough,
            })
        }
        other => other.cloned(),
    }
}

/// Applies a complete listing to the entry for `id`: a present entry that is
/// not listed and whose version is at most `as_of` becomes `Gone { as_of }`.
/// An entry written after the listing has a higher version and survives.
///
/// @spec docs/kernel/L2-algebra#3-facts-and-the-join
pub fn apply_remove_absent<Id: Ord, T: Clone>(
    id: &Id,
    entry: &Entry<T>,
    listing: &RemoveAbsent<Id>,
) -> Entry<T> {
    match entry {
        Entry::Present { version, .. }
            if *version <= listing.as_of && !listing.keep.contains(id) =>
        {
            Entry::Gone {
                version: listing.as_of,
            }
        }
        _ => entry.clone(),
    }
}
