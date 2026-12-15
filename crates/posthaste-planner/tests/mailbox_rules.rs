//! One case per rule of L2-planner §6, the mailbox unit.

mod common;

use common::*;
use posthaste_algebra::{Fact, Version};
use posthaste_planner::mailbox::{
    poll, request, restart, settle, MailboxInput, MailboxOp, MailboxPlan, MailboxRejection,
    MailboxRequest, MailboxSettled, MailboxWrite,
};
use posthaste_port::{
    Command, MailboxMeta, MailboxOutcome, MailboxRequestId, Notice, Outcome, Reason, Tier,
};

const NOW: u64 = 100;

fn id(n: u64) -> MailboxRequestId {
    MailboxRequestId(n)
}

fn meta(name: &str) -> MailboxMeta {
    MailboxMeta {
        name: name.into(),
        parent: None,
        role: None,
    }
}

fn pending(n: u64, op: MailboxOp) -> MailboxRequest {
    MailboxRequest {
        request: id(n),
        op,
        attempts: 0,
        not_before: None,
    }
}

fn create(name: &str) -> MailboxOp {
    MailboxOp::Create {
        parent: None,
        name: name.into(),
    }
}

fn delete(name: &str) -> MailboxOp {
    MailboxOp::Delete { id: mb(name) }
}

fn world(requests: Vec<MailboxRequest>) -> MailboxInput {
    MailboxInput {
        mailboxes: ["a", "b"].iter().map(|m| mb(m)).collect(),
        requests: requests.into_iter().map(|r| (r.request, r)).collect(),
    }
}

fn run(input: &MailboxInput, outcome: MailboxOutcome, tier: Tier) -> MailboxSettled {
    let command = poll(input, secs(NOW)).command.expect("a ready request");
    settle(
        input,
        &config(),
        &command,
        &Outcome::Mailbox(outcome),
        tier,
        Version(50),
        secs(NOW),
    )
}

#[test]
fn a_valid_request_is_added_fresh() {
    let input = world(vec![]);

    assert_eq!(
        request(&input, id(1), create("x")),
        Ok(MailboxWrite::Upsert(pending(1, create("x"))))
    );
    assert!(request(
        &input,
        id(1),
        MailboxOp::Rename {
            id: mb("a"),
            name: "z".into()
        }
    )
    .is_ok());
    assert!(request(&input, id(1), delete("a")).is_ok());
    assert!(request(
        &input,
        id(1),
        MailboxOp::Create {
            parent: Some(mb("a")),
            name: "x".into()
        }
    )
    .is_ok());
}

#[test]
fn mailbox_online_targets_must_be_in_base() {
    let input = world(vec![]);

    assert_eq!(
        request(&input, id(1), delete("zzz")),
        Err(MailboxRejection::UnknownMailbox(mb("zzz")))
    );
    assert_eq!(
        request(
            &input,
            id(1),
            MailboxOp::Rename {
                id: mb("zzz"),
                name: "n".into()
            }
        ),
        Err(MailboxRejection::UnknownMailbox(mb("zzz")))
    );
    assert_eq!(
        request(
            &input,
            id(1),
            MailboxOp::Create {
                parent: Some(mb("zzz")),
                name: "n".into()
            }
        ),
        Err(MailboxRejection::UnknownMailbox(mb("zzz")))
    );
}

#[test]
fn a_pending_delete_hides_the_mailbox_from_targets() {
    let input = world(vec![pending(1, delete("a"))]);

    assert_eq!(input.deleting(), [mb("a")].into());
    for op in [
        delete("b"),
        MailboxOp::Rename {
            id: mb("a"),
            name: "n".into(),
        },
        MailboxOp::Create {
            parent: Some(mb("a")),
            name: "n".into(),
        },
        delete("a"),
    ] {
        let expected = match &op {
            MailboxOp::Delete { id } if *id == mb("b") => continue,
            _ => Err(MailboxRejection::MailboxDeleting(mb("a"))),
        };
        assert_eq!(request(&input, id(2), op), expected);
    }
}

#[test]
fn names_must_not_be_empty() {
    let input = world(vec![pending(1, create("x"))]);

    assert_eq!(
        request(&input, id(2), create("")),
        Err(MailboxRejection::EmptyName)
    );
    assert!(request(&input, id(2), create("y")).is_ok());
}

#[test]
fn settle_finds_the_request_by_id_even_among_identical_ops() {
    let input = world(vec![pending(1, delete("a")), pending(2, delete("a"))]);
    let command = Command::DeleteMailbox {
        request: id(2),
        id: mb("a"),
    };

    let out = settle(
        &input,
        &config(),
        &command,
        &Outcome::Mailbox(MailboxOutcome::Rejected(Reason("no".into()))),
        Tier::Versioned,
        Version(50),
        secs(NOW),
    );

    assert_eq!(out.writes, vec![MailboxWrite::Delete(id(2))]);
}

#[test]
fn poll_takes_the_oldest_ready_request() {
    let mut waiting = pending(1, delete("a"));
    waiting.not_before = Some(secs(NOW + 5));
    let input = world(vec![
        waiting,
        pending(2, create("x")),
        pending(3, delete("b")),
    ]);

    assert_eq!(
        poll(&input, secs(NOW)),
        MailboxPlan {
            command: Some(Command::CreateMailbox {
                request: id(2),
                parent: None,
                name: "x".into(),
            }),
            deadline: Some(secs(NOW + 5)),
        }
    );
    assert_eq!(
        poll(&input, secs(NOW + 5)).command,
        Some(Command::DeleteMailbox {
            request: id(1),
            id: mb("a")
        })
    );
}

#[test]
fn poll_maps_each_op_to_its_command() {
    let input = world(vec![pending(
        1,
        MailboxOp::Rename {
            id: mb("a"),
            name: "n".into(),
        },
    )]);

    assert_eq!(
        poll(&input, secs(NOW)).command,
        Some(Command::RenameMailbox {
            request: id(1),
            id: mb("a"),
            name: "n".into()
        })
    );
    assert_eq!(poll(&world(vec![]), secs(NOW)).command, None);
}

#[test]
fn applied_merges_the_fact_and_deletes_the_request() {
    let input = world(vec![pending(1, create("x"))]);
    let fact = Fact::Present {
        id: mb("new"),
        value: meta("x"),
        version: Version(8),
    };

    let out = run(
        &input,
        MailboxOutcome::Applied(fact.clone()),
        Tier::Versioned,
    );

    assert_eq!(out.base, Some(fact));
    assert_eq!(out.writes, vec![MailboxWrite::Delete(id(1))]);
}

#[test]
fn applied_linearizable_takes_the_arrival_version() {
    let input = world(vec![pending(1, delete("a"))]);
    let gone = Fact::Gone {
        id: mb("a"),
        version: Version(0),
    };

    let out = run(&input, MailboxOutcome::Applied(gone), Tier::Linearizable);

    assert_eq!(
        out.base,
        Some(Fact::Gone {
            id: mb("a"),
            version: Version(50)
        })
    );
}

#[test]
fn not_applied_backs_off_then_gives_up_at_the_cap() {
    let first = run(
        &world(vec![pending(1, delete("a"))]),
        MailboxOutcome::NotApplied(Reason("busy".into())),
        Tier::Versioned,
    );
    assert_eq!(
        first.writes,
        vec![MailboxWrite::Upsert(MailboxRequest {
            attempts: 1,
            not_before: Some(secs(NOW + 1)),
            ..pending(1, delete("a"))
        })]
    );

    let mut spent = pending(1, delete("a"));
    spent.attempts = CAP;
    let last = run(
        &world(vec![spent]),
        MailboxOutcome::NotApplied(Reason("busy".into())),
        Tier::Versioned,
    );
    assert_eq!(last.writes, vec![MailboxWrite::Delete(id(1))]);
    assert_eq!(
        last.notices,
        vec![Notice::MailboxExhausted { request: id(1) }]
    );
}

#[test]
fn rejected_deletes_the_request_with_a_notice() {
    let out = run(
        &world(vec![pending(1, create("x"))]),
        MailboxOutcome::Rejected(Reason("exists".into())),
        Tier::Versioned,
    );

    assert_eq!(out.writes, vec![MailboxWrite::Delete(id(1))]);
    assert_eq!(
        out.notices,
        vec![Notice::MailboxRejected {
            request: id(1),
            reason: Reason("exists".into())
        }]
    );
}

#[test]
fn unknown_counts_wants_a_pull_and_repeats_safely() {
    let out = run(
        &world(vec![pending(1, create("x"))]),
        MailboxOutcome::Unknown,
        Tier::Versioned,
    );

    assert!(out.pull_wanted);
    assert_eq!(
        out.writes,
        vec![MailboxWrite::Upsert(MailboxRequest {
            attempts: 1,
            ..pending(1, create("x"))
        })]
    );
}

#[test]
fn unknown_at_the_cap_gives_up() {
    let mut spent = pending(1, create("x"));
    spent.attempts = CAP;

    let out = run(
        &world(vec![spent]),
        MailboxOutcome::Unknown,
        Tier::Versioned,
    );

    assert_eq!(out.writes, vec![MailboxWrite::Delete(id(1))]);
    assert_eq!(
        out.notices,
        vec![Notice::MailboxExhausted { request: id(1) }]
    );
}

#[test]
fn a_wrong_kind_of_outcome_is_unknown() {
    let input = world(vec![pending(1, create("x"))]);
    let command = poll(&input, secs(NOW)).command.unwrap();

    let out = settle(
        &input,
        &config(),
        &command,
        &Outcome::Items(vec![]),
        Tier::Versioned,
        Version(50),
        secs(NOW),
    );

    assert!(out.pull_wanted);
}

#[test]
fn restart_clears_not_before() {
    let mut waiting = pending(1, delete("a"));
    waiting.not_before = Some(secs(999));

    assert_eq!(
        restart(&world(vec![waiting, pending(2, delete("b"))])),
        vec![MailboxWrite::Upsert(pending(1, delete("a")))]
    );
}
