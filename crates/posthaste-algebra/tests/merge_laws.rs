//! Proofs of the join laws of docs/kernel/L2-algebra §4, one test per law ID,
//! plus the tie rules of §3.
//!
//! The join compares only versions, origins, and whether two values are equal,
//! so a version range of 0..=3 (below, equal to, and above any other version,
//! with room on both sides), two distinct values, both origins, and `Gone`
//! cover every distinct case. The tests enumerate all of them; nothing is
//! sampled.
//!
//! Coherence: a version names one provider state, so two facts about the same
//! id at the same version carry the same value. The semilattice enumeration
//! skips the incoherent combinations (two fact-sourced values at one version
//! that differ), for which the spec's "otherwise the fact is dropped" keeps
//! whichever arrived first and so cannot commute.

use std::collections::BTreeSet;

use posthaste_algebra::{
    apply_remove_absent, apply_write_through, join, CompleteIdSet, Delta, Entry, Fact,
    MessageState, Origin, RemoveAbsent, Version, WriteThrough,
};
use posthaste_vocab::{Keyword, MailboxId, ProviderId};

type TestEntry = Entry<u8>;
type TestFact = Fact<u8, u8>;

const ID: u8 = 7;
const VALUES: [u8; 2] = [10, 20];
const ORIGINS: [Origin; 2] = [Origin::Fact, Origin::WriteThrough];

fn versions() -> impl Iterator<Item = Version> {
    (0..=3).map(Version)
}

fn entries() -> Vec<TestEntry> {
    let mut out = Vec::new();
    for version in versions() {
        out.push(Entry::Gone { version });
        for value in VALUES {
            for origin in ORIGINS {
                out.push(Entry::Present {
                    value,
                    version,
                    origin,
                });
            }
        }
    }
    out
}

fn facts() -> Vec<TestFact> {
    let mut out = Vec::new();
    for version in versions() {
        out.push(Fact::Gone { id: ID, version });
        for value in VALUES {
            out.push(Fact::Present {
                id: ID,
                value,
                version,
            });
        }
    }
    out
}

fn fact_version(fact: &TestFact) -> Version {
    match fact {
        Fact::Present { version, .. } | Fact::Gone { version, .. } => *version,
    }
}

/// The fact-sourced values at each version among `entry` and `facts`; a
/// version with two different values is incoherent.
fn coherent(entry: Option<&TestEntry>, facts: &[&TestFact]) -> bool {
    let mut seen: Vec<(Version, u8)> = Vec::new();
    if let Some(Entry::Present {
        value,
        version,
        origin: Origin::Fact,
    }) = entry
    {
        seen.push((*version, *value));
    }
    for fact in facts {
        if let Fact::Present { value, version, .. } = fact {
            seen.push((*version, *value));
        }
    }
    seen.iter()
        .all(|a| seen.iter().all(|b| a.0 != b.0 || a.1 == b.1))
}

fn fold(entry: Option<TestEntry>, facts: &[&TestFact]) -> Option<TestEntry> {
    facts
        .iter()
        .fold(entry, |acc, fact| Some(join(acc.as_ref(), fact)))
}

#[test]
fn join_semilattice() {
    // Idempotent, from every entry and from an absent one.
    for fact in facts() {
        let once = fold(None, &[&fact]);
        assert_eq!(fold(None, &[&fact, &fact]), once);
        for entry in entries() {
            let once = fold(Some(entry.clone()), &[&fact]);
            assert_eq!(fold(Some(entry), &[&fact, &fact]), once);
        }
    }
    // Commutative and associative: every order of every three coherent facts
    // gives the same entry, from an absent base and from every entry.
    let all = facts();
    for a in &all {
        for b in &all {
            for c in &all {
                let orders = [
                    [a, b, c],
                    [a, c, b],
                    [b, a, c],
                    [b, c, a],
                    [c, a, b],
                    [c, b, a],
                ];
                let bases = std::iter::once(None).chain(entries().into_iter().map(Some));
                for base in bases {
                    if !coherent(base.as_ref(), &[a, b, c]) {
                        continue;
                    }
                    let expected = fold(base.clone(), &orders[0]);
                    for order in &orders {
                        assert_eq!(
                            fold(base.clone(), order),
                            expected,
                            "base {base:?}, order {order:?}"
                        );
                    }
                }
            }
        }
    }
}

fn state_entries() -> Vec<Entry<MessageState>> {
    let with_mailbox = {
        let mut s = MessageState::default();
        s.mailboxes.insert(MailboxId::new("m").unwrap());
        s
    };
    let mut out = Vec::new();
    for version in versions() {
        out.push(Entry::Gone { version });
        for value in [MessageState::default(), with_mailbox.clone()] {
            for origin in ORIGINS {
                out.push(Entry::Present {
                    value: value.clone(),
                    version,
                    origin,
                });
            }
        }
    }
    out
}

fn write_throughs() -> Vec<WriteThrough> {
    let mut remove = MessageState::default();
    remove.mailboxes.insert(MailboxId::new("m").unwrap());
    let mut add = MessageState::default();
    add.keywords.insert(Keyword::new("k").unwrap());
    let deltas = [Delta::empty(), Delta::adding(add), Delta::removing(remove)];
    let mut out = Vec::new();
    for version in versions() {
        for delta in &deltas {
            out.push(WriteThrough {
                id: ProviderId::new("p").unwrap(),
                delta: delta.clone(),
                version,
            });
        }
    }
    out
}

fn listings() -> Vec<RemoveAbsent<u8>> {
    let mut out = Vec::new();
    for as_of in versions() {
        for keep in [BTreeSet::new(), BTreeSet::from([ID])] {
            out.push(RemoveAbsent {
                keep: CompleteIdSet::new(keep),
                as_of,
            });
        }
    }
    out
}

#[test]
fn join_monotone() {
    for entry in entries() {
        for fact in facts() {
            assert!(join(Some(&entry), &fact).version() >= entry.version());
        }
        for listing in listings() {
            assert!(apply_remove_absent(&ID, &entry, &listing).version() >= entry.version());
        }
    }
    for entry in state_entries() {
        for write in write_throughs() {
            let after = apply_write_through(Some(&entry), &write).unwrap();
            assert!(after.version() >= entry.version());
        }
    }
}

#[test]
fn stale_ignored() {
    for entry in entries() {
        for fact in facts() {
            if fact_version(&fact) < entry.version() {
                assert_eq!(join(Some(&entry), &fact), entry);
            }
        }
    }
    for entry in state_entries() {
        for write in write_throughs() {
            if write.version <= entry.version() {
                assert_eq!(
                    apply_write_through(Some(&entry), &write),
                    Some(entry.clone())
                );
            }
        }
    }
}

#[test]
fn listing_safe() {
    for entry in entries() {
        for listing in listings() {
            if entry.version() > listing.as_of {
                assert_eq!(apply_remove_absent(&ID, &entry, &listing), entry);
            }
        }
    }
}

fn present(value: u8, version: u64, origin: Origin) -> TestEntry {
    Entry::Present {
        value,
        version: Version(version),
        origin,
    }
}

fn fact_present(value: u8, version: u64) -> TestFact {
    Fact::Present {
        id: ID,
        value,
        version: Version(version),
    }
}

fn fact_gone(version: u64) -> TestFact {
    Fact::Gone {
        id: ID,
        version: Version(version),
    }
}

#[test]
fn join_creates_an_entry_from_a_fact() {
    assert_eq!(
        join(None, &fact_present(10, 2)),
        present(10, 2, Origin::Fact)
    );
    assert_eq!(
        join(None, &fact_gone(2)),
        Entry::Gone {
            version: Version(2)
        }
    );
}

#[test]
fn join_higher_version_replaces_and_resurrects() {
    let current = present(10, 1, Origin::Fact);
    assert_eq!(
        join(Some(&current), &fact_present(20, 2)),
        present(20, 2, Origin::Fact)
    );
    assert_eq!(
        join(Some(&current), &fact_gone(2)),
        Entry::Gone {
            version: Version(2)
        }
    );
    let tombstone = Entry::Gone {
        version: Version(1),
    };
    assert_eq!(
        join(Some(&tombstone), &fact_present(20, 2)),
        present(20, 2, Origin::Fact)
    );
}

#[test]
fn join_tie_gone_beats_present() {
    let current = present(10, 2, Origin::Fact);
    assert_eq!(
        join(Some(&current), &fact_gone(2)),
        Entry::Gone {
            version: Version(2)
        }
    );
    let tombstone = Entry::Gone {
        version: Version(2),
    };
    assert_eq!(join(Some(&tombstone), &fact_present(10, 2)), tombstone);
}

#[test]
fn join_tie_fact_beats_write_through() {
    let current = present(10, 2, Origin::WriteThrough);
    assert_eq!(
        join(Some(&current), &fact_present(20, 2)),
        present(20, 2, Origin::Fact)
    );
    let from_fact = present(10, 2, Origin::Fact);
    assert_eq!(join(Some(&from_fact), &fact_present(10, 2)), from_fact);
}

fn mailbox_state(name: &str) -> MessageState {
    let mut s = MessageState::default();
    s.mailboxes.insert(MailboxId::new(name).unwrap());
    s
}

fn write(delta: Delta, version: u64) -> WriteThrough {
    WriteThrough {
        id: ProviderId::new("p").unwrap(),
        delta,
        version: Version(version),
    }
}

#[test]
fn write_through_applies_to_a_lower_version_present_entry() {
    let entry = Entry::Present {
        value: mailbox_state("inbox"),
        version: Version(1),
        origin: Origin::Fact,
    };
    let delta = Delta::new(mailbox_state("archive"), mailbox_state("inbox")).unwrap();
    assert_eq!(
        apply_write_through(Some(&entry), &write(delta, 2)),
        Some(Entry::Present {
            value: mailbox_state("archive"),
            version: Version(2),
            origin: Origin::WriteThrough,
        })
    );
}

#[test]
fn write_through_is_dropped_when_absent_gone_or_not_newer() {
    let delta = Delta::adding(mailbox_state("archive"));
    assert_eq!(apply_write_through(None, &write(delta.clone(), 2)), None);
    let gone = Entry::Gone {
        version: Version(1),
    };
    assert_eq!(
        apply_write_through(Some(&gone), &write(delta.clone(), 2)),
        Some(gone)
    );
    let entry = Entry::Present {
        value: mailbox_state("inbox"),
        version: Version(2),
        origin: Origin::Fact,
    };
    assert_eq!(
        apply_write_through(Some(&entry), &write(delta, 2)),
        Some(entry)
    );
}

fn listing(keep: &[u8], as_of: u64) -> RemoveAbsent<u8> {
    RemoveAbsent {
        keep: CompleteIdSet::new(keep.iter().copied().collect()),
        as_of: Version(as_of),
    }
}

#[test]
fn remove_absent_tombstones_unlisted_entries_at_or_below_as_of() {
    let entry = present(10, 2, Origin::Fact);
    assert_eq!(
        apply_remove_absent(&ID, &entry, &listing(&[], 2)),
        Entry::Gone {
            version: Version(2)
        }
    );
    assert_eq!(
        apply_remove_absent(&ID, &entry, &listing(&[], 3)),
        Entry::Gone {
            version: Version(3)
        }
    );
    assert_eq!(apply_remove_absent(&ID, &entry, &listing(&[ID], 3)), entry);
    let tombstone: TestEntry = Entry::Gone {
        version: Version(1),
    };
    assert_eq!(
        apply_remove_absent(&ID, &tombstone, &listing(&[], 3)),
        tombstone
    );
}
