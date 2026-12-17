use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{
    apply_remove_absent, join, Entry, Fact, MessageState, RemoveAbsent, Version,
};
use posthaste_port::{Checkpoint, Chunk, MailboxMeta, Promises, Tier};
use posthaste_vocab::{MailboxId, ProviderId};

use crate::Writes;

/// The rows the applier needs for one chunk.
///
/// @spec docs/kernel/L2-port#5-the-applier
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IngestInput {
    /// Base's entry (present or gone) for every message id the chunk names. When
    /// the chunk carries a `Listing`, every message entry base holds.
    pub messages: BTreeMap<ProviderId, Entry<MessageState>>,
    /// Likewise for mailboxes: the chunk's ids, or every entry when it
    /// carries a `Listing`.
    pub mailboxes: BTreeMap<MailboxId, Entry<MailboxMeta>>,
    /// The ids of the chunk's `metas` that already have a stored meta.
    pub stored_metas: BTreeSet<ProviderId>,
    /// The stored checkpoint, if any.
    pub checkpoint: Option<Checkpoint>,
}

/// Merges one chunk into base: assigns versions in the linearizable tier,
/// stores new metas, joins every fact, applies the listing, and records the
/// checkpoint.
///
/// @spec docs/kernel/L2-port#5-the-applier
pub fn ingest(input: &IngestInput, chunk: &Chunk, promises: &Promises) -> Writes {
    let arrival = input
        .checkpoint
        .as_ref()
        .map_or(Version(1), |c| Version(c.seq.saturating_add(1)));
    let linear = promises.tier == Tier::Linearizable;
    let version = |given: Version| if linear { arrival } else { given };

    let mut messages = input.messages.clone();
    for fact in &chunk.messages {
        let (id, fact) = restamp(fact, version);
        let merged = join(messages.get(&id), &fact);
        messages.insert(id, merged);
    }
    let mut mailboxes = input.mailboxes.clone();
    for fact in &chunk.mailboxes {
        let (id, fact) = restamp(fact, version);
        let merged = join(mailboxes.get(&id), &fact);
        mailboxes.insert(id, merged);
    }
    if let Some(listing) = &chunk.listing {
        list(&mut messages, &listing.messages, version);
        list(&mut mailboxes, &listing.mailboxes, version);
    }

    Writes {
        messages: changed(messages, &input.messages),
        mailboxes: changed(mailboxes, &input.mailboxes),
        metas: chunk
            .metas
            .iter()
            .filter(|(id, _)| !input.stored_metas.contains(id))
            .cloned()
            .collect(),
        checkpoint: Some(if linear {
            Checkpoint {
                provider: chunk.checkpoint.provider.clone(),
                seq: arrival.0,
            }
        } else {
            chunk.checkpoint.clone()
        }),
        ..Writes::default()
    }
}

/// A fact with its version replaced by `version(given)`.
fn restamp<Id: Clone, T: Clone>(
    fact: &Fact<Id, T>,
    version: impl Fn(Version) -> Version,
) -> (Id, Fact<Id, T>) {
    match fact {
        Fact::Present {
            id,
            value,
            version: v,
        } => (
            id.clone(),
            Fact::Present {
                id: id.clone(),
                value: value.clone(),
                version: version(*v),
            },
        ),
        Fact::Gone { id, version: v } => (
            id.clone(),
            Fact::Gone {
                id: id.clone(),
                version: version(*v),
            },
        ),
    }
}

/// Applies a complete listing to every entry.
fn list<Id: Ord + Clone, T: Clone>(
    entries: &mut BTreeMap<Id, Entry<T>>,
    listing: &RemoveAbsent<Id>,
    version: impl Fn(Version) -> Version,
) {
    let listing = RemoveAbsent {
        keep: listing.keep.clone(),
        as_of: version(listing.as_of),
    };
    for (id, entry) in entries.iter_mut() {
        *entry = apply_remove_absent(id, entry, &listing);
    }
}

/// The entries of `after` that differ from `before`.
fn changed<Id: Ord, T: PartialEq>(
    after: BTreeMap<Id, Entry<T>>,
    before: &BTreeMap<Id, Entry<T>>,
) -> BTreeMap<Id, Entry<T>> {
    after
        .into_iter()
        .filter(|(id, entry)| before.get(id) != Some(entry))
        .collect()
}
