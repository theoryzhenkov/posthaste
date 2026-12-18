//! Model-checked `view-matches-apply` (docs/kernel/L1-kernel §9):
//!
//! 1. Explores a multi-feature state space of the real Stateright `KernelModel`
//!    (changes, undo, destroy, foreign writes, stale reads, send, delivery,
//!    retirement, rekey) in both ordering tiers and checks on EVERY reached
//!    state that `posthaste-kernel-store`'s SQL views agree identically with
//!    Rust `apply(base, patch)` and with the in-memory store's `sent_copy`.
//! 2. Replays full multi-step traces in lockstep through both the in-memory
//!    model store and the real SQLite `KernelStore::run_*` transactions,
//!    asserting identical outputs and views after every single step.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use posthaste_algebra::{apply, Entry, MessageState, Patch};
use posthaste_kernel::{JournalWrite, UserEvent, Writes};
use posthaste_kernel_check::ids::{content, local, Msg};
use posthaste_kernel_check::model::{Action, Bounds, Counts, KernelModel, Kind, State};
use posthaste_kernel_check::provider::{ListingKind, Reach, Refusal};
use posthaste_kernel_store::KernelStore;
use posthaste_planner::{PatchWrite, UserChange};
use posthaste_port::{MessageMeta, Tier, Unsent};
use posthaste_send::{Event, When, Write as SendWrite};
use posthaste_vocab::{AccountId, BlobId, MessageRef, ProviderId, ThreadId, Timestamp};
use stateright::Model;

fn acc() -> AccountId {
    AccountId::new("check").unwrap()
}

fn dummy_meta(message_id: Option<String>) -> MessageMeta {
    MessageMeta {
        subject: String::new(),
        from: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        date: Timestamp::from_unix_timestamp(0).unwrap(),
        preview: String::new(),
        size: 0,
        has_attachment: false,
        thread_id: ThreadId::new("t").unwrap(),
        blob_id: BlobId::new("b").unwrap(),
        message_id,
        in_reply_to: None,
        authored_local_id: None,
    }
}

/// Computes the expected visible remote messages directly from the in-memory
/// state using Rust's `apply(base, patch)` and the `no-double-row` rule.
fn expected_view(s: &State) -> BTreeMap<ProviderId, MessageState> {
    let active_mids: BTreeSet<String> = s
        .store
        .authored
        .keys()
        .map(|l| {
            posthaste_vocab::MessageIdHeader::from_local(l)
                .normalized()
                .to_owned()
        })
        .collect();

    let mut out = BTreeMap::new();
    for (id, entry) in &s.store.base {
        let Entry::Present { value, .. } = entry else {
            continue;
        };
        if let Some(Some(mid)) = s.store.metas.get(id) {
            if active_mids.contains(mid) {
                continue;
            }
        }
        match s.store.patches.get(&MessageRef::Remote(id.clone())) {
            Some(row) => match &row.patch {
                Patch::Destroy => {}
                Patch::Change(delta) => {
                    out.insert(id.clone(), apply(value, delta));
                }
            },
            None => {
                out.insert(id.clone(), value.clone());
            }
        }
    }
    out
}

/// Loads one reached Stateright `State` into `db` under `account` and asserts
/// that SQL views (`view_all_messages`, `view_mailbox_counts`, `view_sent_copies`)
/// match Rust `apply` and the model's `Store`.
fn assert_sql_view_matches(db: &KernelStore, account: &AccountId, s: &State) {
    let writes = Writes {
        messages: s.store.base.clone(),
        mailboxes: (*s.store.boxes).clone(),
        metas: s
            .store
            .metas
            .iter()
            .map(|(id, mid)| (id.clone(), dummy_meta(mid.clone())))
            .collect(),
        patches: s
            .store
            .patches
            .values()
            .cloned()
            .map(PatchWrite::Upsert)
            .collect(),
        authored: s
            .store
            .authored
            .values()
            .cloned()
            .map(SendWrite::Upsert)
            .collect(),
        journal: s
            .store
            .journal
            .first()
            .cloned()
            .map_or(JournalWrite::Keep, JournalWrite::Claim),
        checkpoint: s.store.checkpoint.clone(),
        ..Writes::default()
    };
    db.apply_writes(account, &writes).unwrap();

    let expected = expected_view(s);
    let actual = db.view_all_messages(account).unwrap();
    assert_eq!(
        actual, expected,
        "SQL view_all_messages diverged from apply"
    );

    let mut expected_counts: BTreeMap<_, u64> = BTreeMap::new();
    for state in expected.values() {
        for mb in &state.mailboxes {
            *expected_counts.entry(mb.clone()).or_default() += 1;
        }
    }
    assert_eq!(db.view_mailbox_counts(account).unwrap(), expected_counts);

    for l in s.store.authored.keys() {
        assert_eq!(
            db.sent_copy(account, l).unwrap(),
            s.store.sent_copy(l),
            "SQL view_sent_copies diverged for {l:?}"
        );
    }
}

/// Explores `bounds` via BFS and verifies SQL views on every unique reached
/// state (up to `limit` unique states), reusing one SQLite connection with a
/// distinct `AccountId` per state (also exercising multi-account isolation).
fn sweep_sql_views(bounds: Bounds, limit: usize) -> usize {
    let model = KernelModel::new(bounds);
    let db = KernelStore::open_in_memory().unwrap();
    let mut visited = std::collections::HashSet::new();
    let mut queue = VecDeque::new();
    for init in model.init_states() {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&init, &mut h);
        visited.insert(std::hash::Hasher::finish(&h));
        queue.push_back(init);
    }

    let mut actions = Vec::new();
    let mut checked = 0usize;
    while let Some(state) = queue.pop_front() {
        let account = AccountId::new(format!("s{checked}")).unwrap();
        assert_sql_view_matches(&db, &account, &state);
        checked += 1;
        if checked >= limit {
            break;
        }
        actions.clear();
        model.actions(&state, &mut actions);
        for action in actions.drain(..) {
            if let Some(next) = model.next_state(&state, action) {
                if !model.within_boundary(&next) {
                    continue;
                }
                let mut h = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&next, &mut h);
                if visited.insert(std::hash::Hasher::finish(&h)) {
                    queue.push_back(next);
                }
            }
        }
    }
    checked
}

#[test]
fn view_sql_matches_apply_across_model_checker_states() {
    for tier in [Tier::Versioned, Tier::Linearizable] {
        // Exhaustively check a compact changes+undo+destroy+foreign world.
        let mut b1 = Bounds::base(tier);
        b1.msgs = &[Msg::M1];
        b1.counts = Counts {
            deltas: 1,
            undos: 1,
            destroys: 1,
            foreign: 1,
            pulls: 1,
            ..b1.counts
        };
        let n1 = sweep_sql_views(b1, 2_000);
        assert!(n1 > 100, "expected substantial state coverage, got {n1}");

        // Check a send + delivery + retirement + changes world.
        let mut b2 = Bounds::base(tier);
        b2.msgs = &[Msg::M1];
        b2.counts = Counts {
            composes: 1,
            sends: 1,
            deltas: 1,
            pulls: 2,
            ..b2.counts
        };
        let n2 = sweep_sql_views(b2, 2_000);
        assert!(
            n2 > 100,
            "expected substantial send state coverage, got {n2}"
        );
    }
}

#[test]
fn sqlite_transactions_match_in_memory_model_in_lockstep() {
    for tier in [Tier::Versioned, Tier::Linearizable] {
        let mut bounds = Bounds::base(tier);
        bounds.counts = Counts {
            deltas: 3,
            undos: 1,
            composes: 1,
            sends: 1,
            crashes: 1,
            unsents: 1,
            pulls: 3,
            ..bounds.counts
        };
        bounds.rejections = true;
        let model = KernelModel::new(bounds);
        let mut state = model.initial();

        // Mirror initial state into KernelStore.
        let db = KernelStore::open_in_memory().unwrap();
        let account = acc();
        db.apply_writes(
            &account,
            &Writes {
                messages: state.store.base.clone(),
                mailboxes: (*state.store.boxes).clone(),
                metas: state
                    .store
                    .metas
                    .iter()
                    .map(|(id, mid)| (id.clone(), dummy_meta(mid.clone())))
                    .collect(),
                checkpoint: state.store.checkpoint.clone(),
                ..Writes::default()
            },
        )
        .unwrap();

        let trace = [
            // Archive -> Claim -> Unknown -> Undo -> Claim (unconfirmed!) -> Applied
            Action::Delta(Msg::M1, Kind::Archive),
            Action::Claim,
            Action::Reach(Reach::Applied),
            Action::Answer { known: false },
            Action::Settle,
            Action::Undo,
            Action::Claim,
            Action::Reach(Reach::Applied),
            Action::Answer { known: true },
            Action::Settle,
            // Compose -> Send(Now) -> Claim -> Unsent -> Settle -> Online -> Claim -> Accepted -> Settle -> Pull -> Claim (retire)
            Action::Compose,
            Action::Send(When::Now),
            Action::Claim,
            Action::Unsent,
            Action::Settle,
            Action::Online,
            Action::Claim,
            Action::Reach(Reach::Applied),
            Action::Answer { known: true },
            Action::Settle,
            // Mark M2 seen, claim, crash, restart.
            Action::Delta(Msg::M2, Kind::MarkSeen),
            Action::Claim,
            Action::Crash,
            Action::Restart,
            // Transient refusal -> backoff -> advance -> applied.
            Action::Claim,
            Action::Reach(Reach::Refused(Refusal::Transient)),
            Action::Answer { known: true },
            Action::Settle,
            Action::Advance,
            Action::Claim,
            Action::Reach(Reach::Applied),
            Action::Answer { known: true },
            Action::Settle,
        ];

        for action in trace {
            let prev = state.clone();
            let next = model
                .next_state(&state, action.clone())
                .unwrap_or_else(|| panic!("tier={tier:?}: {action:?} was not a transition"));
            let now = KernelModel::clocks(prev.now);
            let promises = model.promises();

            match &action {
                Action::Delta(m, kind) => {
                    let delta = match kind {
                        Kind::Archive => posthaste_algebra::Delta::new(
                            posthaste_kernel_check::ids::bits(posthaste_kernel_check::ids::ARCH, 0),
                            posthaste_kernel_check::ids::bits(
                                posthaste_kernel_check::ids::INBOX,
                                0,
                            ),
                        )
                        .unwrap(),
                        Kind::Unarchive => posthaste_algebra::Delta::new(
                            posthaste_kernel_check::ids::bits(
                                posthaste_kernel_check::ids::INBOX,
                                0,
                            ),
                            posthaste_kernel_check::ids::bits(posthaste_kernel_check::ids::ARCH, 0),
                        )
                        .unwrap(),
                        Kind::MarkSeen => posthaste_algebra::Delta::adding(
                            posthaste_kernel_check::ids::bits(0, posthaste_kernel_check::ids::SEEN),
                        ),
                    };
                    db.run_user(
                        &account,
                        UserEvent::Change(UserChange::Change {
                            targets: vec![MessageRef::Remote(m.id())],
                            delta,
                        }),
                        &model.config,
                        &now,
                    )
                    .unwrap();
                }
                Action::Undo => {
                    let (m, before) = prev.ghost.last.clone().unwrap();
                    let delta = posthaste_algebra::diff(&prev.store.view(m).unwrap(), &before);
                    db.run_user(
                        &account,
                        UserEvent::Change(UserChange::Change {
                            targets: vec![MessageRef::Remote(m.id())],
                            delta,
                        }),
                        &model.config,
                        &now,
                    )
                    .unwrap();
                }
                Action::Compose => {
                    db.run_user(
                        &account,
                        UserEvent::Compose {
                            local: local(),
                            content: content(1),
                        },
                        &model.config,
                        &now,
                    )
                    .unwrap();
                }
                Action::Send(when) => {
                    db.run_user(
                        &account,
                        UserEvent::Send {
                            local: local(),
                            event: Event::Send { when: *when },
                        },
                        &model.config,
                        &now,
                    )
                    .unwrap();
                }
                Action::Claim => {
                    let out = db.run_claim(&account, &model.config, &now).unwrap();
                    assert_eq!(out.command, next.store.journal.first().cloned());
                }
                Action::Settle => {
                    let cmd = prev.store.journal.first().unwrap();
                    let res = match &prev.driver {
                        posthaste_kernel_check::model::Driver::Answered(Ok(o)) => Ok(o.clone()),
                        posthaste_kernel_check::model::Driver::Answered(Err(Unsent)) => Err(Unsent),
                        other => panic!("unexpected driver {other:?}"),
                    };
                    db.run_settle(&account, cmd, res, &model.config, &now)
                        .unwrap();
                }
                Action::Restart => {
                    db.run_restart(&account, &model.config, &KernelModel::clocks(0))
                        .unwrap();
                }
                Action::Pull { picks, listing } => {
                    let mut prov = prev.prov.clone();
                    let chunk = prov.pull(picks, *listing);
                    db.run_ingest(&account, &chunk, &promises).unwrap();
                }
                Action::Reach(_)
                | Action::Answer { .. }
                | Action::Unsent
                | Action::Online
                | Action::Offline
                | Action::Crash
                | Action::Advance => {}
                other => panic!("unhandled trace action {other:?}"),
            }

            // Pull fresh listing at the end of lockstep if needed; verify every step!
            assert_eq!(
                db.view_all_messages(&account).unwrap(),
                expected_view(&next),
                "lockstep SQL view diverged after {action:?} (tier={tier:?})"
            );
            assert_eq!(
                db.journal(&account).unwrap(),
                next.store.journal.first().cloned(),
                "lockstep journal diverged after {action:?} (tier={tier:?})"
            );
            assert_eq!(
                db.authored_messages(&account).unwrap(),
                next.store.authored.values().cloned().collect::<Vec<_>>(),
                "lockstep authored diverged after {action:?} (tier={tier:?})"
            );
            state = next;
        }

        // Finally pull the Sent copy in both and verify retirement in lockstep.
        let picks: Vec<_> = state
            .prov
            .pick_choices(Tier::Linearizable)
            .into_iter()
            .map(|(m, idx)| (m, idx[0]))
            .collect();
        let mut prov = state.prov.clone();
        let chunk = prov.pull(&picks, ListingKind::Latest);
        db.run_ingest(&account, &chunk, &model.promises()).unwrap();
        let next = model
            .next_state(
                &state,
                Action::Pull {
                    picks,
                    listing: ListingKind::Latest,
                },
            )
            .unwrap();
        assert_eq!(
            db.view_all_messages(&account).unwrap(),
            expected_view(&next)
        );
        assert_eq!(
            db.sent_copy(&account, &local()).unwrap(),
            next.store.sent_copy(&local())
        );

        let now = KernelModel::clocks(next.now);
        db.run_claim(&account, &model.config, &now).unwrap();
        let retired = model.next_state(&next, Action::Claim).unwrap();
        assert!(db.authored_messages(&account).unwrap().is_empty());
        assert_eq!(
            db.view_all_messages(&account).unwrap(),
            expected_view(&retired)
        );
    }
}
