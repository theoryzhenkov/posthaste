//! `desired` (every row of the §4 desired-copies table) and `reconcile` (every
//! step of its order), as pure functions.

use std::collections::BTreeMap;

use super::*;

fn seq(raw: u64) -> Seq {
    Seq::from_raw(raw)
}

fn copies(drafts: &[(&str, Option<u32>)], sent: Option<&str>) -> Copies {
    let drafts = drafts
        .iter()
        .map(|(id, held)| (pid(id), CopyState::Draft(held.map(rev))));
    let sent = sent.map(|id| (pid(id), CopyState::Sent));
    Copies {
        objects: drafts
            .chain(sent)
            .map(|(id, value)| {
                (
                    id,
                    Observed {
                        value,
                        seen: seq(1),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
        op: CopyOp::Idle,
        observations: Observations::Current,
    }
}

/// `reconcile` over copies that are `Current`.
fn reconciled(desired: Desired, copies: &Copies) -> Option<CopyCommand> {
    reconcile(desired, copies.current().expect("the copies are Current"))
}

fn destroy(id: &str) -> Option<CopyCommand> {
    Some(CopyCommand::DestroyCopy(pid(id)))
}

fn call() -> CallId {
    CallId::from_raw(1)
}

// --- desired: one test per row -------------------------------------------

#[test]
fn desired_composing_uncertain_failed_want_one_draft_at_the_rev() {
    let sends = [
        Send::Composing,
        Send::Uncertain {
            cause: Uncertainty::Restarted,
        },
        Send::Failed {
            reason: FailReason::AttemptsExhausted,
        },
    ];
    for send in sends {
        assert_eq!(
            desired(&send, rev(4)),
            Desired::OneDraft(rev(4)),
            "{send:?}"
        );
    }
}

#[test]
fn desired_held_dispatching_retrying_leave_copies_as_they_are() {
    let sends = [
        Send::Held {
            due: Hold::Monotonic(Instant::ZERO),
        },
        Send::Held {
            due: Hold::Wall(Timestamp::UNIX_EPOCH),
        },
        Send::Dispatching {
            attempt: 1,
            call: call(),
        },
        Send::Retrying {
            attempt: 1,
            at: Instant::ZERO,
        },
    ];
    for send in sends {
        assert_eq!(desired(&send, rev(1)), Desired::AsIs, "{send:?}");
    }
}

#[test]
fn desired_delivered_client_files_wants_no_drafts_and_a_sent_copy() {
    let send = Send::Delivered {
        filing: SendFiling::Client,
    };
    assert_eq!(desired(&send, rev(1)), Desired::NoDraftsFileSent);
}

#[test]
fn desired_delivered_provider_files_wants_no_drafts_and_never_creates_sent() {
    let send = Send::Delivered {
        filing: SendFiling::Provider,
    };
    assert_eq!(desired(&send, rev(1)), Desired::NoDrafts);
}

#[test]
fn desired_discarded_wants_nothing() {
    assert_eq!(desired(&Send::Discarded, rev(1)), Desired::NoDrafts);
}

// --- reconcile: the order -------------------------------------------------

#[test]
fn reconcile_as_is_never_commands() {
    let observed = copies(&[("a", Some(1)), ("b", None)], Some("s"));
    assert_eq!(reconciled(Desired::AsIs, &observed), None);
}

#[test]
fn step1_saves_when_no_draft_is_observed() {
    assert_eq!(
        reconciled(Desired::OneDraft(rev(1)), &copies(&[], None)),
        Some(CopyCommand::SaveDraft { rev: rev(1) })
    );
}

#[test]
fn step1_saves_when_only_other_revs_are_observed() {
    let observed = copies(&[("a", Some(1)), ("b", Some(3))], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        Some(CopyCommand::SaveDraft { rev: rev(2) })
    );
}

#[test]
fn step1_saves_when_only_a_rev_less_copy_is_observed() {
    // e.g. the draft a failed JMAP submission left behind: it is never the wanted copy
    let observed = copies(&[("a", None)], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(1)), &observed),
        Some(CopyCommand::SaveDraft { rev: rev(1) })
    );
}

#[test]
fn save_before_destroy_the_last_copy_is_kept_until_the_new_rev_is_observed() {
    let observed = copies(&[("a", Some(1))], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        Some(CopyCommand::SaveDraft { rev: rev(2) })
    );
}

#[test]
fn step2_destroys_the_lowest_unwanted_id_once_the_wanted_copy_exists() {
    let observed = copies(
        &[("a", Some(1)), ("b", None), ("c", Some(2)), ("d", Some(3))],
        None,
    );
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        destroy("a")
    );

    let observed = copies(&[("b", None), ("c", Some(2)), ("d", Some(3))], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        destroy("b")
    );
}

#[test]
fn step2_keeps_the_lowest_of_duplicate_copies_at_the_wanted_rev() {
    let observed = copies(&[("b", Some(2)), ("a", Some(2)), ("c", Some(2))], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        destroy("b")
    );

    let observed = copies(&[("a", Some(2)), ("c", Some(2))], None);
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &observed),
        destroy("c")
    );
}

#[test]
fn step2_with_no_drafts_wanted_destroys_every_copy_lowest_first() {
    let observed = copies(&[("z", Some(1)), ("b", None)], None);
    assert_eq!(reconciled(Desired::NoDrafts, &observed), destroy("b"));
    assert_eq!(
        reconciled(Desired::NoDraftsFileSent, &observed),
        destroy("b")
    );
}

#[test]
fn step3_files_the_sent_copy_after_the_drafts_are_gone() {
    assert_eq!(
        reconciled(Desired::NoDraftsFileSent, &copies(&[("a", Some(1))], None)),
        destroy("a")
    );
    assert_eq!(
        reconciled(Desired::NoDraftsFileSent, &copies(&[], None)),
        Some(CopyCommand::FileSent)
    );
}

#[test]
fn step4_converged_returns_nothing() {
    assert_eq!(
        reconciled(Desired::OneDraft(rev(2)), &copies(&[("a", Some(2))], None)),
        None
    );
    assert_eq!(reconciled(Desired::NoDrafts, &copies(&[], None)), None);
    assert_eq!(
        reconciled(Desired::NoDraftsFileSent, &copies(&[], Some("s"))),
        None
    );
    // a provider-filed Sent copy is awaited, never created
    assert_eq!(reconciled(Desired::NoDrafts, &copies(&[], None)), None);
}

#[test]
fn a_sent_copy_is_never_destroyed() {
    let wants = [
        Desired::AsIs,
        Desired::OneDraft(rev(1)),
        Desired::NoDrafts,
        Desired::NoDraftsFileSent,
    ];
    for want in wants {
        let mut observed = copies(&[("a", Some(1)), ("b", Some(2)), ("c", None)], Some("s"));
        // converge by applying every command, as a healthy provider would
        for _ in 0..10 {
            match reconciled(want, &observed) {
                Some(CopyCommand::DestroyCopy(id)) => {
                    assert_ne!(observed.sent_copy(), Some(&id), "{want:?}");
                    observed.objects.remove(&id);
                }
                Some(CopyCommand::SaveDraft { rev: wanted }) => {
                    assert_eq!(want, Desired::OneDraft(wanted), "{want:?} saved");
                    observed.objects.insert(
                        pid("new"),
                        Observed {
                            value: CopyState::Draft(Some(wanted)),
                            seen: seq(2),
                        },
                    );
                }
                Some(CopyCommand::FileSent) => {
                    panic!("{want:?}: sent copy exists, nothing to file")
                }
                None => break,
            }
        }
        assert_eq!(observed.sent_copy(), Some(&pid("s")), "{want:?}");
        assert_eq!(reconciled(want, &observed), None, "{want:?} converges");
    }
}

#[test]
fn gone_copies_are_not_copies() {
    let mut observed = copies(&[("a", Some(1))], None);
    observed.objects.insert(
        pid("b"),
        Observed {
            value: CopyState::Gone,
            seen: seq(2),
        },
    );

    // b is gone: a is the wanted copy and nothing else is left
    assert_eq!(reconciled(Desired::OneDraft(rev(1)), &observed), None);
    // and a Gone sent id is not a Sent copy
    assert_eq!(
        reconciled(Desired::NoDraftsFileSent, &copies(&[], None)),
        Some(CopyCommand::FileSent)
    );
}

#[test]
fn only_a_current_scope_yields_a_witness() {
    let mut observed = copies(&[("a", Some(1))], None);
    assert!(observed.current().is_some());

    observed.observations = Observations::Unsettled {
        since: seq(3),
        settle_at: Instant::from_millis(10),
    };

    assert!(observed.current().is_none());
    // monotonic evidence needs no witness
    let sent = copies(&[], Some("s"));
    assert_eq!(sent.sent_copy(), Some(&pid("s")));
}
