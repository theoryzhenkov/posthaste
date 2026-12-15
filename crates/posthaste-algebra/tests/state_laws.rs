//! Proofs of the set-operation laws of docs/kernel/L2-algebra §4, one test per
//! law ID.
//!
//! Why enumeration is a complete proof: `apply`, `compose`, `residual`, and
//! `diff` are built from set difference, union, and intersection. Each is
//! pointwise: whether an element `x` is in the result depends only on whether
//! `x` is in each input set, never on any other element. So a law holds for
//! all sets exactly when it holds for a single element in every per-element
//! case: in or out of the state, and added, removed, or untouched by each
//! delta. The universe here is one mailbox and one keyword (the two sets of a
//! `MessageState`), and the tests take the full product of per-element cases
//! over both, so every case is run, together with every pairing of cases
//! across the two sets.

use posthaste_algebra::{
    apply, compose, compose_patch, diff, residual, Delta, MessageState, Patch,
};
use posthaste_vocab::{Keyword, MailboxId};

#[derive(Clone, Copy)]
enum Role {
    Untouched,
    Add,
    Remove,
}

const ROLES: [Role; 3] = [Role::Untouched, Role::Add, Role::Remove];

fn mailbox() -> MailboxId {
    MailboxId::new("m").unwrap()
}

fn keyword() -> Keyword {
    Keyword::new("k").unwrap()
}

/// The state with the mailbox and/or keyword, per the two flags.
fn state(has_mailbox: bool, has_keyword: bool) -> MessageState {
    let mut s = MessageState::default();
    if has_mailbox {
        s.mailboxes.insert(mailbox());
    }
    if has_keyword {
        s.keywords.insert(keyword());
    }
    s
}

fn delta(mailbox_role: Role, keyword_role: Role) -> Delta {
    let mut add = MessageState::default();
    let mut remove = MessageState::default();
    match mailbox_role {
        Role::Untouched => {}
        Role::Add => {
            add.mailboxes.insert(mailbox());
        }
        Role::Remove => {
            remove.mailboxes.insert(mailbox());
        }
    }
    match keyword_role {
        Role::Untouched => {}
        Role::Add => {
            add.keywords.insert(keyword());
        }
        Role::Remove => {
            remove.keywords.insert(keyword());
        }
    }
    Delta::new(add, remove).unwrap()
}

fn states() -> Vec<MessageState> {
    let mut out = Vec::new();
    for has_mailbox in [false, true] {
        for has_keyword in [false, true] {
            out.push(state(has_mailbox, has_keyword));
        }
    }
    out
}

fn deltas() -> Vec<Delta> {
    let mut out = Vec::new();
    for mailbox_role in ROLES {
        for keyword_role in ROLES {
            out.push(delta(mailbox_role, keyword_role));
        }
    }
    out
}

fn disjoint(d: &Delta) -> bool {
    d.add().mailboxes.is_disjoint(&d.remove().mailboxes)
        && d.add().keywords.is_disjoint(&d.remove().keywords)
}

#[test]
fn apply_compose() {
    for s in states() {
        for a in deltas() {
            for b in deltas() {
                assert_eq!(apply(&apply(&s, &a), &b), apply(&s, &compose(&a, &b)));
            }
        }
    }
}

#[test]
fn compose_monoid() {
    let empty = Delta::empty();
    for a in deltas() {
        assert_eq!(compose(&empty, &a), a);
        assert_eq!(compose(&a, &empty), a);
        for b in deltas() {
            for c in deltas() {
                assert_eq!(compose(&compose(&a, &b), &c), compose(&a, &compose(&b, &c)));
            }
        }
    }
}

#[test]
fn apply_idempotent() {
    for s in states() {
        for d in deltas() {
            assert_eq!(apply(&apply(&s, &d), &d), apply(&s, &d));
        }
    }
}

#[test]
fn residual_enough() {
    for s in states() {
        for d in deltas() {
            assert_eq!(apply(&s, &residual(&s, &d)), apply(&s, &d));
        }
    }
}

#[test]
fn residual_done() {
    for s in states() {
        for d in deltas() {
            assert_eq!(residual(&apply(&s, &d), &d), Delta::empty());
        }
    }
}

#[test]
fn residual_within() {
    for s in states() {
        for d in deltas() {
            let r = residual(&s, &d);
            assert!(r.add().mailboxes.is_subset(&d.add().mailboxes));
            assert!(r.add().keywords.is_subset(&d.add().keywords));
            assert!(r.remove().mailboxes.is_subset(&d.remove().mailboxes));
            assert!(r.remove().keywords.is_subset(&d.remove().keywords));
        }
    }
}

#[test]
fn diff_reaches() {
    for s in states() {
        for t in states() {
            assert_eq!(apply(&s, &diff(&s, &t)), t);
        }
    }
}

#[test]
fn disjoint_kept() {
    for a in deltas() {
        for b in deltas() {
            assert!(disjoint(&compose(&a, &b)));
        }
    }
    for s in states() {
        for d in deltas() {
            assert!(disjoint(&residual(&s, &d)));
        }
        for t in states() {
            assert!(disjoint(&diff(&s, &t)));
        }
    }
}

#[test]
fn delta_new_rejects_overlap() {
    let both = state(true, false);
    assert!(Delta::new(both.clone(), both).is_err());
    let keyword_both = state(false, true);
    assert!(Delta::new(keyword_both.clone(), keyword_both).is_err());
}

#[test]
fn delta_deserialize_rejects_overlap() {
    let overlapping =
        r#"{"add":{"mailboxes":["m"],"keywords":[]},"remove":{"mailboxes":["m"],"keywords":[]}}"#;
    assert!(serde_json::from_str::<Delta>(overlapping).is_err());
    let valid =
        r#"{"add":{"mailboxes":["m"],"keywords":[]},"remove":{"mailboxes":[],"keywords":["k"]}}"#;
    assert_eq!(
        serde_json::from_str::<Delta>(valid).unwrap(),
        delta(Role::Add, Role::Remove)
    );
}

#[test]
fn compose_patch_destroy_absorbs() {
    let change = Patch::Change(delta(Role::Add, Role::Remove));
    assert_eq!(compose_patch(&change, &Patch::Destroy), Patch::Destroy);
    assert_eq!(compose_patch(&Patch::Destroy, &change), Patch::Destroy);
    assert_eq!(
        compose_patch(&Patch::Destroy, &Patch::Destroy),
        Patch::Destroy
    );
    assert_eq!(
        compose_patch(&change, &change),
        Patch::Change(compose(
            &delta(Role::Add, Role::Remove),
            &delta(Role::Add, Role::Remove)
        ))
    );
}
