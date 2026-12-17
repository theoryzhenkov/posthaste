//! One case per rule of L2-planner §2 (user changes) and §4 (planning), named
//! after the spec's assertion IDs where one exists.

mod common;

use common::*;
use posthaste_algebra::Patch;
use posthaste_planner::{
    apply_user, poll, rekey, restart, Input, PatchRow, PatchWrite, Rejection, Retirement,
    UserChange,
};
use posthaste_port::Command;
use posthaste_vocab::{LocalId, MessageRef};

fn change(targets: &[MessageRef], delta: posthaste_algebra::Delta) -> UserChange {
    UserChange::Change {
        targets: targets.to_vec(),
        delta,
    }
}

fn upsert(row: PatchRow) -> PatchWrite {
    PatchWrite::Upsert(row)
}

// ---- §2 user changes ------------------------------------------------------

#[test]
fn validate_on_commit_rejects_an_invisible_target() {
    let input = input(&[("m1", state(&["a"], &[]))], vec![]);

    let result = apply_user(&input, &change(&[rem("gone")], add(&["b"], &[])), 1);

    assert_eq!(result, Err(Rejection::InvisibleTarget(rem("gone"))));
}

#[test]
fn validate_on_commit_authored_target_must_be_delivered_awaiting_its_copy() {
    let mut input = input(&[], vec![]);
    let local = LocalId::new("l1").unwrap();
    let target = MessageRef::Authored(local.clone());
    let flag = change(std::slice::from_ref(&target), add(&[], &["k"]));
    assert_eq!(
        apply_user(&input, &flag, 1),
        Err(Rejection::InvisibleTarget(target.clone()))
    );

    input.delivered.insert(local);

    assert_eq!(
        apply_user(&input, &flag, 1),
        Ok(vec![upsert(row(
            target,
            Patch::Change(add(&[], &["k"])),
            1
        ))])
    );
}

#[test]
fn validate_on_commit_rejects_an_absent_mailbox() {
    let input = input(&[("m1", state(&["a"], &[]))], vec![]);

    let result = apply_user(&input, &change(&[rem("m1")], add(&["zzz"], &[])), 1);

    assert_eq!(result, Err(Rejection::MailboxAbsent(mb("zzz"))));
}

#[test]
fn validate_on_commit_rejects_a_mailbox_pending_deletion() {
    let mut input = input(&[("m1", state(&["a"], &[]))], vec![]);
    input.deleting.insert(mb("b"));

    let result = apply_user(&input, &change(&[rem("m1")], add(&["b"], &[])), 1);

    assert_eq!(result, Err(Rejection::MailboxDeleting(mb("b"))));
}

#[test]
fn validate_on_commit_removing_a_mailbox_needs_no_visible_mailbox() {
    let mut input = input(&[("m1", state(&["a"], &[]))], vec![]);
    input.deleting.insert(mb("a"));

    assert!(apply_user(&input, &change(&[rem("m1")], remove(&["a"], &[])), 1).is_ok());
}

#[test]
fn validate_on_commit_a_destroyed_target_refuses_further_changes() {
    let input = input(
        &[("m1", state(&["a"], &[]))],
        vec![row(rem("m1"), Patch::Destroy, 1)],
    );

    assert_eq!(
        apply_user(&input, &change(&[rem("m1")], add(&["b"], &[])), 2),
        Err(Rejection::TargetDestroyed(rem("m1")))
    );
    assert_eq!(
        apply_user(
            &input,
            &UserChange::Destroy {
                targets: vec![rem("m1")]
            },
            2
        ),
        Err(Rejection::TargetDestroyed(rem("m1")))
    );
}

#[test]
fn validate_on_commit_rejects_the_whole_change() {
    let input = input(&[("m1", state(&["a"], &[]))], vec![]);

    let result = apply_user(
        &input,
        &change(&[rem("m1"), rem("nope")], add(&["b"], &[])),
        1,
    );

    assert!(result.is_err());
}

#[test]
fn a_change_with_no_targets_is_rejected() {
    let input = input(&[], vec![]);

    assert_eq!(
        apply_user(&input, &change(&[], add(&["a"], &[])), 1),
        Err(Rejection::NoTargets)
    );
}

#[test]
fn one_row_per_message_composes_and_starts_fresh() {
    let mut old = change_row("m1", add(&["b"], &[]), 1);
    old.attempts = 2;
    old.not_before = Some(secs(50));
    let input = input(&[("m1", state(&["a"], &[]))], vec![old]);

    let writes = apply_user(
        &input,
        &change(&[rem("m1"), rem("m1")], remove(&["a"], &[])),
        7,
    );

    let composed = posthaste_algebra::Delta::new(state(&["b"], &[]), state(&["a"], &[])).unwrap();
    assert_eq!(
        writes,
        Ok(vec![upsert(row(rem("m1"), Patch::Change(composed), 7))])
    );
}

#[test]
fn destroy_absorbs_the_row() {
    let input = input(
        &[("m1", state(&["a"], &[]))],
        vec![change_row("m1", add(&["b"], &[]), 1)],
    );

    let writes = apply_user(
        &input,
        &UserChange::Destroy {
            targets: vec![rem("m1")],
        },
        5,
    );

    assert_eq!(writes, Ok(vec![upsert(row(rem("m1"), Patch::Destroy, 5))]));
}

#[test]
fn a_user_change_never_retires_a_row_poll_does() {
    // Undoing the change composes to a row base already satisfies; it stays
    // until a poll retires it.
    let mut old = change_row("m1", remove(&["a"], &[]), 1);
    old.attempts = 1;
    let input = input(&[("m1", state(&["a"], &[]))], vec![old]);

    let writes = apply_user(&input, &change(&[rem("m1")], add(&["a"], &[])), 2).unwrap();

    let [PatchWrite::Upsert(row)] = &writes[..] else {
        panic!("{writes:?}")
    };
    assert_eq!(row.attempts, 0);
    let after = Input {
        rows: [(rem("m1"), row.clone())].into(),
        ..input
    };
    assert_eq!(
        poll(&after, &config(), secs(0)).retire,
        vec![(rem("m1"), Retirement::Satisfied)]
    );
}

#[test]
fn a_change_base_already_shows_still_makes_a_row_for_poll_to_retire() {
    let input = input(&[("m1", state(&["a"], &["k"]))], vec![]);

    let writes = apply_user(&input, &change(&[rem("m1")], add(&["a"], &["k"])), 1).unwrap();

    assert!(matches!(&writes[..], [PatchWrite::Upsert(_)]));
}

/// Found by the exhaustive test: `m1` lacks `a`; `add a` is in flight; the
/// user undoes it. The `remove a` row must survive the user change so that,
/// once the in-flight command lands, `remove a` is sent.
#[test]
fn undo_during_flight_is_not_lost() {
    let flying = input(
        &[("m1", state(&[], &[]))],
        vec![change_row("m1", add(&["a"], &[]), 1)],
    );
    let undo = apply_user(&flying, &change(&[rem("m1")], remove(&["a"], &[])), 2).unwrap();
    let [PatchWrite::Upsert(undo_row)] = &undo[..] else {
        panic!("{undo:?}")
    };
    assert_eq!(undo_row.patch, Patch::Change(remove(&["a"], &[])));

    // The command lands: write-through adds `a`.
    let in_flight = Input {
        rows: [(rem("m1"), undo_row.clone())].into(),
        ..flying
    };
    let settled = posthaste_planner::settle(
        &in_flight,
        &config(),
        &Command::Change {
            messages: vec![pid("m1")],
            delta: add(&["a"], &[]),
        },
        &posthaste_port::Outcome::Items(vec![(
            pid("m1"),
            posthaste_port::ItemOutcome::Applied {
                version: Some(posthaste_algebra::Version(3)),
            },
        )]),
        posthaste_port::Tier::Versioned,
        posthaste_algebra::Version(9),
        secs(0),
    );
    assert!(settled.writes.is_empty(), "the row survives the settle");

    let landed = Input {
        messages: [(pid("m1"), state(&["a"], &[]))].into(),
        ..in_flight
    };
    assert_eq!(
        poll(&landed, &config(), secs(1)).command,
        Some(Command::Change {
            messages: vec![pid("m1")],
            delta: remove(&["a"], &[]),
        })
    );
}

// ---- §4 planning ----------------------------------------------------------

#[test]
fn retire_on_residual_poll_retires_satisfied_and_obsolete_rows() {
    let input = input(
        &[("m1", state(&["a"], &[])), ("m2", state(&["a"], &[]))],
        vec![
            change_row("m1", add(&["a"], &[]), 1),
            change_row("m2", add(&["b"], &[]), 2),
            change_row("gone", add(&["b"], &[]), 3),
        ],
    );

    let plan = poll(&input, &config(), secs(0));

    assert_eq!(
        plan.retire,
        vec![
            (rem("gone"), Retirement::Obsolete),
            (rem("m1"), Retirement::Satisfied),
        ]
    );
    assert_eq!(
        plan.command,
        Some(Command::Change {
            messages: vec![pid("m2")],
            delta: add(&["b"], &[]),
        })
    );
}

#[test]
fn batch_by_residual_groups_identical_residuals_only() {
    // m1 and m2 lack both mailboxes; m3 already has `a`, so its residual differs.
    let patch = add(&["a", "b"], &[]);
    let input = input(
        &[
            ("m1", state(&[], &[])),
            ("m2", state(&[], &[])),
            ("m3", state(&["a"], &[])),
        ],
        vec![
            change_row("m1", patch.clone(), 1),
            change_row("m3", patch.clone(), 2),
            change_row("m2", patch, 3),
        ],
    );

    let plan = poll(&input, &config(), secs(0));

    assert_eq!(
        plan.command,
        Some(Command::Change {
            messages: vec![pid("m1"), pid("m2")],
            delta: add(&["a", "b"], &[]),
        })
    );
}

#[test]
fn batch_by_residual_stops_at_the_batch_limit() {
    let names = ["m1", "m2", "m3"];
    let messages: Vec<_> = names.iter().map(|n| (*n, state(&[], &[]))).collect();
    let rows = names
        .iter()
        .zip(1..)
        .map(|(n, order)| change_row(n, add(&["a"], &[]), order))
        .collect();

    let plan = poll(&input(&messages, rows), &config(), secs(0));

    assert_eq!(
        plan.command,
        Some(Command::Change {
            messages: vec![pid("m1"), pid("m2")],
            delta: add(&["a"], &[]),
        })
    );
}

#[test]
fn oldest_first_chooses_the_oldest_ready_rows_group() {
    let input = input(
        &[("m1", state(&[], &[])), ("m2", state(&[], &[]))],
        vec![
            change_row("m1", add(&["a"], &[]), 9),
            change_row("m2", add(&["b"], &[]), 4),
        ],
    );

    let plan = poll(&input, &config(), secs(0));

    assert_eq!(
        plan.command,
        Some(Command::Change {
            messages: vec![pid("m2")],
            delta: add(&["b"], &[]),
        })
    );
}

#[test]
fn a_destroy_row_is_planned_as_a_destroy_group() {
    let input = input(
        &[("m1", state(&["a"], &[])), ("m2", state(&["a"], &[]))],
        vec![
            row(rem("m2"), Patch::Destroy, 2),
            row(rem("m1"), Patch::Destroy, 1),
        ],
    );

    let plan = poll(&input, &config(), secs(0));

    assert_eq!(
        plan.command,
        Some(Command::Destroy {
            messages: vec![pid("m1"), pid("m2")],
        })
    );
}

#[test]
fn rows_not_yet_ready_wait_and_set_the_deadline() {
    let mut waiting = change_row("m1", add(&["a"], &[]), 1);
    waiting.not_before = Some(secs(30));
    let mut later = change_row("m2", add(&["a"], &[]), 2);
    later.not_before = Some(secs(20));
    let input = input(
        &[("m1", state(&[], &[])), ("m2", state(&[], &[]))],
        vec![waiting, later],
    );

    let early = poll(&input, &config(), secs(10));
    assert_eq!(early.command, None);
    assert_eq!(early.deadline, Some(secs(20)));

    let on_time = poll(&input, &config(), secs(20));
    assert_eq!(
        on_time.command,
        Some(Command::Change {
            messages: vec![pid("m2")],
            delta: add(&["a"], &[]),
        })
    );
    assert_eq!(on_time.deadline, Some(secs(30)));
}

#[test]
fn authored_rows_are_not_planned_or_retired_by_poll() {
    let target = MessageRef::Authored(LocalId::new("l1").unwrap());
    let input = input(&[], vec![row(target, Patch::Change(add(&["a"], &[])), 1)]);

    let plan = poll(&input, &config(), secs(0));

    assert!(plan.retire.is_empty());
    assert_eq!(plan.command, None);
}

#[test]
fn an_empty_plane_polls_to_nothing() {
    let plan = poll(&input(&[], vec![]), &config(), secs(0));

    assert!(plan.retire.is_empty() && plan.command.is_none() && plan.deadline.is_none());
}

// ---- rekey and restart ----------------------------------------------------

fn authored_row(delta: posthaste_algebra::Delta, order: u64) -> PatchRow {
    row(
        MessageRef::Authored(LocalId::new("l1").unwrap()),
        Patch::Change(delta),
        order,
    )
}

#[test]
fn rekey_moves_the_row_to_the_copy() {
    let authored = authored_row(add(&[], &["k"]), 3);

    let writes = rekey(Some(&authored), &pid("p1"), None);

    assert_eq!(
        writes,
        vec![
            PatchWrite::Delete(authored.target.clone(), Retirement::Rekeyed),
            upsert(PatchRow {
                target: rem("p1"),
                ..authored
            }),
        ]
    );
}

#[test]
fn rekey_without_a_row_writes_nothing() {
    assert_eq!(rekey(None, &pid("p1"), None), vec![]);
}

#[test]
fn rekey_composes_with_the_copys_own_row_in_order() {
    let mut authored = authored_row(add(&["b"], &[]), 5);
    let mut copy = change_row("p1", remove(&["b"], &[]), 2);
    authored.attempts = 1;
    copy.attempts = 1;

    let writes = rekey(Some(&authored), &pid("p1"), Some(&copy));

    // copy's change (older) then authored's (newer): the add wins.
    assert_eq!(
        writes[1],
        upsert(row(rem("p1"), Patch::Change(add(&["b"], &[])), 5))
    );
    let newer_copy = PatchRow { order: 9, ..copy };
    let writes = rekey(Some(&authored), &pid("p1"), Some(&newer_copy));
    assert_eq!(
        writes[1],
        upsert(row(rem("p1"), Patch::Change(remove(&["b"], &[])), 9))
    );
}

#[test]
fn restart_clears_not_before() {
    let mut waiting = change_row("m1", add(&["a"], &[]), 1);
    waiting.not_before = Some(secs(99));
    waiting.attempts = 1;
    let ready = change_row("m2", add(&["a"], &[]), 2);
    let input = input(&[], vec![waiting.clone(), ready]);

    assert_eq!(
        restart(&input),
        vec![upsert(PatchRow {
            not_before: None,
            ..waiting
        })]
    );
}

#[test]
fn unconfirmed_row_is_preserved_across_user_change_and_plans_full_patch() {
    // Base has `a` (not `b`); user archived (`+b, -a`), got Unknown (unconfirmed),
    // then unarchived (`+a, -b`). Residual against base is empty, yet the row must
    // stay unconfirmed and emit the full patch `+a, -b` instead of retiring.
    let mut after_unknown = change_row(
        "m1",
        posthaste_algebra::Delta::new(state(&["b"], &[]), state(&["a"], &[])).unwrap(),
        1,
    );
    after_unknown.attempts = 1;
    after_unknown.unconfirmed = true;

    let undo = posthaste_algebra::Delta::new(state(&["a"], &[]), state(&["b"], &[])).unwrap();
    let in_user = input(&[("m1", state(&["a"], &[]))], vec![after_unknown]);
    let writes = apply_user(
        &in_user,
        &UserChange::Change {
            targets: vec![rem("m1")],
            delta: undo.clone(),
        },
        2,
    )
    .unwrap();
    let [PatchWrite::Upsert(composed)] = &writes[..] else {
        panic!("expected upsert: {writes:?}");
    };
    assert!(composed.unconfirmed);
    assert_eq!(composed.attempts, 0);

    let in_poll = input(&[("m1", state(&["a"], &[]))], vec![composed.clone()]);
    let plan = poll(&in_poll, &config(), secs(0));
    assert!(plan.retire.is_empty());
    assert_eq!(
        plan.command,
        Some(Command::Change {
            messages: vec![pid("m1")],
            delta: undo,
        })
    );
}
