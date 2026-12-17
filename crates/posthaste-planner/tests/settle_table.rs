//! One case per row of the L2-planner §5 settle table, plus the write-through
//! version rules of L2-port §3.

mod common;

use common::*;
use posthaste_algebra::{Delta, Patch, Version, WriteThrough};
use posthaste_planner::{settle, BaseWrite, Input, PatchRow, PatchWrite, Retirement, Settled};
use posthaste_port::{Command, ItemOutcome, Notice, Outcome, Reason, Tier};

const NOW: u64 = 100;

fn reason() -> Reason {
    Reason("no".into())
}

fn sent() -> Delta {
    add(&["a"], &[])
}

fn change_command(names: &[&str]) -> Command {
    Command::Change {
        messages: names.iter().map(|n| pid(n)).collect(),
        delta: sent(),
    }
}

fn items(items: &[(&str, ItemOutcome)]) -> Outcome {
    Outcome::Items(items.iter().map(|(n, i)| (pid(n), i.clone())).collect())
}

fn applied(version: Option<u64>) -> ItemOutcome {
    ItemOutcome::Applied {
        version: version.map(Version),
    }
}

/// `m1` has no `a` yet and a row adding it, with the given attempts.
fn one_row(attempts: u32) -> Input {
    let mut r = change_row("m1", sent(), 1);
    r.attempts = attempts;
    input(&[("m1", state(&[], &[]))], vec![r])
}

fn run(input: &Input, command: &Command, outcome: &Outcome, tier: Tier) -> Settled {
    settle(
        input,
        &config(),
        command,
        outcome,
        tier,
        Version(50),
        secs(NOW),
    )
}

fn through(name: &str, version: u64) -> BaseWrite {
    BaseWrite::Through(WriteThrough {
        id: pid(name),
        delta: sent(),
        version: Version(version),
    })
}

fn upsert_of(input: &Input, name: &str, edit: impl FnOnce(&mut PatchRow)) -> PatchWrite {
    let mut row = input.rows[&rem(name)].clone();
    edit(&mut row);
    PatchWrite::Upsert(row)
}

#[test]
fn write_through_applied_versioned_retires_the_row_at_the_outcomes_version() {
    let input = one_row(1);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(Some(9)))]),
        Tier::Versioned,
    );

    assert_eq!(out.base, vec![through("m1", 9)]);
    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Applied)]
    );
    assert!(out.notices.is_empty() && !out.pull_wanted);
}

#[test]
fn write_through_applied_linearizable_takes_the_arrival_version() {
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(None))]),
        Tier::Linearizable,
    );

    assert_eq!(out.base, vec![through("m1", 50)]);
    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Applied)]
    );
}

#[test]
fn applied_without_a_version_in_the_versioned_tier_is_unknown() {
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(None))]),
        Tier::Versioned,
    );

    assert!(out.base.is_empty());
    assert!(out.pull_wanted);
    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| {
            r.attempts = 1;
            r.unconfirmed = true;
        })]
    );
}

#[test]
fn applied_keeps_a_row_the_user_changed_again_meanwhile() {
    // The command sent `add a`; the row now also asks for `add b`.
    let again = change_row("m1", add(&["a", "b"], &[]), 2);
    let input = input(&[("m1", state(&[], &[]))], vec![again]);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(Some(9)))]),
        Tier::Versioned,
    );

    assert_eq!(out.base, vec![through("m1", 9)]);
    assert!(out.writes.is_empty());
}

#[test]
fn applied_with_no_row_still_writes_through() {
    let input = input(&[("m1", state(&[], &[]))], vec![]);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(Some(9)))]),
        Tier::Versioned,
    );

    assert_eq!(out.base, vec![through("m1", 9)]);
    assert!(out.writes.is_empty());
}

#[test]
fn applied_destroy_writes_a_gone_fact_and_retires_the_row() {
    let input = input(
        &[("m1", state(&["a"], &[]))],
        vec![row(rem("m1"), Patch::Destroy, 1)],
    );
    let command = Command::Destroy {
        messages: vec![pid("m1")],
    };

    let out = run(
        &input,
        &command,
        &items(&[("m1", applied(None))]),
        Tier::Linearizable,
    );

    assert_eq!(
        out.base,
        vec![BaseWrite::Gone {
            id: pid("m1"),
            version: Version(50)
        }]
    );
    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Applied)]
    );
}

#[test]
fn not_applied_below_cap_counts_and_backs_off() {
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::NotApplied(reason()))]),
        Tier::Versioned,
    );

    // attempts 1: backoff(1) = base = 1 s
    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| {
            r.attempts = 1;
            r.not_before = Some(secs(NOW + 1));
        })]
    );
    assert!(out.base.is_empty() && out.notices.is_empty() && !out.pull_wanted);
}

#[test]
fn backoff_doubles_with_each_attempt() {
    let input = one_row(1);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::NotApplied(reason()))]),
        Tier::Versioned,
    );

    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| {
            r.attempts = 2;
            r.not_before = Some(secs(NOW + 2));
        })]
    );
}

#[test]
fn finite_retry_not_applied_at_cap_deletes_with_a_notice() {
    let input = one_row(CAP);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::NotApplied(reason()))]),
        Tier::Versioned,
    );

    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Exhausted)]
    );
    assert_eq!(
        out.notices,
        vec![Notice::ChangeExhausted { target: rem("m1") }]
    );
}

#[test]
fn rejected_deletes_with_a_notice() {
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::Rejected(reason()))]),
        Tier::Versioned,
    );

    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Rejected)]
    );
    assert_eq!(
        out.notices,
        vec![Notice::ChangeRejected {
            target: rem("m1"),
            reason: reason()
        }]
    );
}

#[test]
fn unknown_below_cap_counts_and_wants_a_pull() {
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::Unknown)]),
        Tier::Versioned,
    );

    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| {
            r.attempts = 1;
            r.unconfirmed = true;
        })]
    );
    assert!(out.pull_wanted);
    assert!(out.base.is_empty() && out.notices.is_empty());
}

#[test]
fn finite_retry_unknown_at_cap_deletes_with_a_notice() {
    let input = one_row(CAP);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::Unknown)]),
        Tier::Versioned,
    );

    assert_eq!(
        out.writes,
        vec![PatchWrite::Delete(rem("m1"), Retirement::Exhausted)]
    );
    assert_eq!(
        out.notices,
        vec![Notice::ChangeExhausted { target: rem("m1") }]
    );
}

#[test]
fn a_missing_item_or_a_wrong_kind_of_outcome_is_unknown() {
    let input = one_row(0);
    let unknown = vec![upsert_of(&input, "m1", |r| {
        r.attempts = 1;
        r.unconfirmed = true;
    })];

    for outcome in [
        items(&[("other", applied(Some(1)))]),
        Outcome::Send(posthaste_port::SendOutcome::Accepted),
    ] {
        let out = run(&input, &change_command(&["m1"]), &outcome, Tier::Versioned);
        assert_eq!(out.writes, unknown);
        assert!(out.pull_wanted);
    }
}

#[test]
fn a_batch_settles_item_by_item() {
    let input = input(
        &[
            ("m1", state(&[], &[])),
            ("m2", state(&[], &[])),
            ("m3", state(&[], &[])),
        ],
        vec![
            change_row("m1", sent(), 1),
            change_row("m2", sent(), 2),
            change_row("m3", sent(), 3),
        ],
    );

    let out = run(
        &input,
        &change_command(&["m1", "m2", "m3"]),
        &items(&[
            ("m1", applied(Some(4))),
            ("m2", ItemOutcome::Rejected(reason())),
            ("m3", ItemOutcome::Unknown),
        ]),
        Tier::Versioned,
    );

    assert_eq!(out.base, vec![through("m1", 4)]);
    assert_eq!(out.writes.len(), 3);
    assert!(out.pull_wanted);
}

#[test]
fn a_refused_item_changes_no_view() {
    // NotApplied leaves the patch untouched: only attempts and not_before move.
    let input = one_row(0);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::NotApplied(reason()))]),
        Tier::Versioned,
    );

    let [PatchWrite::Upsert(after)] = &out.writes[..] else {
        panic!("{:?}", out.writes)
    };
    assert_eq!(after.patch, input.rows[&rem("m1")].patch);
}

#[test]
fn other_commands_settle_nothing_here() {
    let out = run(
        &one_row(0),
        &Command::DeleteMailbox {
            request: posthaste_port::MailboxRequestId(1),
            id: mb("a"),
        },
        &items(&[]),
        Tier::Versioned,
    );

    assert_eq!(out, Settled::default());
}

#[test]
fn unknown_does_not_retire_an_in_flight_undo_and_marks_unconfirmed() {
    // Base has no `a`; command sent `add a`, user undid (`remove a`) in flight.
    // Residual against base is empty, but Unknown must keep the row unconfirmed.
    let undo_row = change_row("m1", remove(&["a"], &[]), 2);
    let input = input(&[("m1", state(&[], &[]))], vec![undo_row]);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", ItemOutcome::Unknown)]),
        Tier::Versioned,
    );

    assert!(out.pull_wanted);
    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| {
            r.attempts = 1;
            r.unconfirmed = true;
        })]
    );
}

#[test]
fn applied_clears_unconfirmed_when_row_stays_for_a_further_change() {
    let mut row = change_row("m1", add(&["a", "b"], &[]), 2);
    row.unconfirmed = true;
    let input = input(&[("m1", state(&[], &[]))], vec![row]);

    let out = run(
        &input,
        &change_command(&["m1"]),
        &items(&[("m1", applied(Some(9)))]),
        Tier::Versioned,
    );

    assert_eq!(out.base, vec![through("m1", 9)]);
    assert_eq!(
        out.writes,
        vec![upsert_of(&input, "m1", |r| r.unconfirmed = false)]
    );
}
