//! One case per row of the L2-authored-mail §3 table, then the assertions
//! that are not a row of it.

mod common;

use common::*;
use posthaste_port::{Command, SendOutcome};
use posthaste_send::{
    compose, poll, restart, settle, unsent, user, Authored, Entity, Event, Hold, NotSending,
    Rejection, Retirement, Rev, SendState, Write,
};
use posthaste_vocab::{Clocks, MessageIdHeader};

#[test]
fn every_row_of_the_table() {
    for row in &table() {
        let seen = drive(&row.state, &row.ev).unwrap_or_else(|()| panic!("{}: rejected", row.name));
        assert_row(row, &seen);
    }
}

#[test]
fn compose_starts_at_rev_one() {
    let a = compose(local(), content("hi"));

    assert_eq!(a.send, SendState::Composing);
    assert_eq!(a.rev, Rev(1));
    assert_eq!(a.content, content("hi"));
}

#[test]
fn stale_edit_rejected() {
    let a = authored(SendState::Composing);
    let edit = |rev| Event::Edit {
        content: content("x"),
        rev,
    };

    assert_eq!(
        user(&a, edit(Rev(2)), &config(), &now()),
        Err(Rejection::StaleRev)
    );
    assert_eq!(
        user(&a, edit(Rev(4)), &config(), &now()),
        Err(Rejection::StaleRev)
    );
}

#[test]
fn cancel_send_is_refused_once_claimed() {
    let a = authored(SendState::Sending { attempt: 1 });

    assert_eq!(
        user(&a, Event::CancelSend, &config(), &now()),
        Err(Rejection::AlreadySending)
    );
}

#[test]
fn held_is_outbox_not_claimed_before_due() {
    let a = authored(SendState::Held {
        due: Hold::Monotonic(secs(1001)),
        attempt: 0,
    });
    let plan = poll(
        &[Entity {
            authored: a.clone(),
            sent_copy: None,
        }],
        &now(),
    );

    assert!(plan.writes.is_empty());
    assert_eq!(plan.command, None);
    assert_eq!(plan.deadline, Some(secs(1001)));
    assert!(user(&a, Event::CancelSend, &config(), &now()).is_ok());
}

#[test]
fn wall_hold_is_claimed_when_its_time_has_come() {
    let due = Hold::Wall(ts("2026-06-01T00:00:00.000Z"));
    let a = authored(SendState::Held { due, attempt: 0 });
    let at = |wall: &str| Clocks {
        wall: ts(wall),
        ..now()
    };
    let entity = [Entity {
        authored: a,
        sent_copy: None,
    }];

    assert!(poll(&entity, &at("2026-06-01T00:00:00.000Z"))
        .command
        .is_some());
    let early = poll(&entity, &at("2026-05-31T23:59:59.000Z"));
    assert_eq!(early.command, None);
    assert_eq!(early.deadline, Some(secs(1001)));
}

#[test]
fn hold_from_stamp() {
    let a = authored(SendState::Composing);
    let held = |at: Clocks| match user(
        &a,
        Event::Send {
            when: posthaste_send::When::UndoWindow,
        },
        &config(),
        &at,
    ) {
        Ok(Write::Upsert(Authored {
            send: SendState::Held { due, .. },
            ..
        })) => due,
        other => panic!("{other:?}"),
    };

    assert_eq!(held(now()), Hold::Monotonic(secs(1010)));
    assert_eq!(
        held(Clocks {
            mono: secs(5),
            ..now()
        }),
        Hold::Monotonic(secs(15))
    );
}

#[test]
fn message_id_stable_across_attempts() {
    let command = |attempt| {
        let a = authored(SendState::Held {
            due: Hold::Monotonic(secs(0)),
            attempt,
        });
        poll(
            &[Entity {
                authored: a,
                sent_copy: None,
            }],
            &now(),
        )
        .command
    };
    let (first, second) = (command(0), command(2));

    assert_eq!(first.is_some(), second.is_some());
    let Some(Command::Send { message_id, .. }) = first else {
        panic!("no send")
    };
    assert_eq!(message_id, MessageIdHeader::from_local(&local()));
    assert!(matches!(second, Some(Command::Send { message_id: m, .. }) if m == message_id));
}

#[test]
fn unknown_is_uncertain_never_held() {
    let a = authored(SendState::Sending { attempt: 1 });
    let step = settle(&a, &SendOutcome::Unknown, &config(), &now()).unwrap();

    assert_eq!(
        step.writes,
        vec![Write::Upsert(authored(SendState::Uncertain))]
    );
}

#[test]
fn evidence_waits_for_the_outcome_of_a_sending_message() {
    let a = authored(SendState::Sending { attempt: 1 });
    let plan = poll(
        &[Entity {
            authored: a,
            sent_copy: Some(copy()),
        }],
        &now(),
    );

    assert!(plan.writes.is_empty());
    assert_eq!(plan.command, None);
}

#[test]
fn evidence_blocks_a_claim() {
    let a = authored(held(0));
    let plan = poll(
        &[Entity {
            authored: a,
            sent_copy: Some(copy()),
        }],
        &now(),
    );

    assert_eq!(plan.command, None);
    assert_eq!(
        plan.writes,
        vec![Write::Upsert(authored(SendState::Delivered))]
    );
}

#[test]
fn retire_on_copy_hands_back_the_copy() {
    let a = authored(SendState::Delivered);
    let plan = poll(
        &[Entity {
            authored: a,
            sent_copy: Some(copy()),
        }],
        &now(),
    );

    assert_eq!(
        plan.writes,
        vec![Write::Remove {
            local: local(),
            retirement: Retirement::Adopted { copy: copy() }
        }]
    );
}

#[test]
fn one_command_at_a_time_earliest_due_then_local_id() {
    let mk = |id: &str, due: Hold, copy: Option<posthaste_vocab::ProviderId>| Entity {
        authored: Authored {
            local: posthaste_vocab::LocalId::new(id).unwrap(),
            ..authored(SendState::Held { due, attempt: 0 })
        },
        sent_copy: copy,
    };
    let mono = |n| Hold::Monotonic(secs(n));
    let wall = Hold::Wall(ts("2026-05-31T00:00:00.000Z"));
    let entities = vec![
        mk("a", mono(100), None),
        mk("b", mono(100), None),
        mk("c", mono(500), None),
        mk("d", wall, None),
        mk("e", mono(1), Some(copy())),
    ];
    let claimed = |plan: &posthaste_send::Plan| match &plan.command {
        Some(Command::Send { local, .. }) => local.as_str().to_owned(),
        other => panic!("{other:?}"),
    };

    // `d`'s wall hold fell due a day ago, long before any monotonic one.
    assert_eq!(claimed(&poll(&entities, &now())), "d");
    // Without it, `a` and `b` tie and the lowest id wins.
    assert_eq!(claimed(&poll(&entities[..3], &now())), "a");
    // `e` has evidence: it is delivered, never claimed.
    let plan = poll(&entities, &now());
    assert_eq!(plan.writes.len(), 2);
    assert!(matches!(&plan.writes[0], Write::Upsert(a) if a.local.as_str() == "e"));
}

#[test]
fn poll_does_not_depend_on_the_order_of_its_input() {
    let mk = |id: &str, n: u64, copy: Option<posthaste_vocab::ProviderId>| Entity {
        authored: Authored {
            local: posthaste_vocab::LocalId::new(id).unwrap(),
            ..authored(SendState::Held {
                due: Hold::Monotonic(secs(n)),
                attempt: 0,
            })
        },
        sent_copy: copy,
    };
    let entities = vec![
        mk("a", 100, None),
        mk("b", 100, None),
        mk("c", 7, None),
        mk("d", 1, Some(copy())),
    ];
    let expected = poll(&entities, &now());

    let mut order: Vec<usize> = (0..entities.len()).collect();
    // every permutation, by Heap's algorithm
    let mut counters = vec![0; order.len()];
    let mut i = 0;
    while i < order.len() {
        if counters[i] < i {
            order.swap(if i % 2 == 0 { 0 } else { counters[i] }, i);
            let shuffled: Vec<Entity> = order.iter().map(|&k| entities[k].clone()).collect();
            assert_eq!(poll(&shuffled, &now()), expected, "{order:?}");
            counters[i] += 1;
            i = 0;
        } else {
            counters[i] = 0;
            i += 1;
        }
    }
}

#[test]
fn unsent_reverts_the_claim_without_counting_it() {
    let a = authored(SendState::Sending { attempt: 2 });

    assert_eq!(
        unsent(&a, &now()),
        Ok(Write::Upsert(authored(SendState::Held {
            due: Hold::Monotonic(secs(1000)),
            attempt: 1,
        })))
    );
    assert_eq!(
        unsent(&authored(SendState::Uncertain), &now()),
        Err(NotSending)
    );
}

#[test]
fn settle_of_an_entity_that_is_not_sending_changes_nothing() {
    let a = authored(SendState::Uncertain);

    assert_eq!(
        settle(&a, &SendOutcome::Accepted, &config(), &now()),
        Err(NotSending)
    );
}

#[test]
fn restart_leaves_wall_holds_and_stray_sendings_alone() {
    let wall = authored(SendState::Held {
        due: Hold::Wall(wall_due()),
        attempt: 0,
    });
    let stray = Authored {
        local: posthaste_vocab::LocalId::new("l2").unwrap(),
        ..authored(SendState::Sending { attempt: 1 })
    };

    let step = restart(&[wall, stray], None, &config(), &now());

    assert!(step.writes.is_empty() && step.notices.is_empty());
}
