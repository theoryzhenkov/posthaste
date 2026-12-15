//! One test per row of the L2-authored-mail §3 send table, named after the row.

use super::*;

pub(crate) fn held_mono(world: &mut World, in_ms: u64) -> Hold {
    // the undo window is 10 s; a hold of another length is a restart's re-arm
    assert_eq!(in_ms, world.config.undo_window_ms);
    world.user(Command::Send {
        id: m(),
        due: Some(HoldRequest::UndoWindow),
    });
    Hold::Monotonic(Instant::from_millis(world.now_ms + in_ms))
}

pub(crate) fn dispatching() -> World {
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world
}

pub(crate) fn retrying() -> World {
    let mut world = dispatching();
    world.send_outcome(not_dispatched());
    world
}

pub(crate) fn uncertain() -> World {
    let mut world = dispatching();
    world.send_outcome(send_unknown());
    world
}

pub(crate) fn failed() -> World {
    let mut world = dispatching();
    world.send_outcome(send_rejected());
    world
}

/// Composing, with a save in flight that came back unknown: `Unsettled` until
/// `now + settle_ms`.
pub(crate) fn unsettled_composing() -> World {
    let mut world = World::new();
    world.compose();
    world.copy_outcome(copy_unknown());
    assert_eq!(
        world.settle_at(),
        Instant::from_millis(world.now_ms + world.config.settle_ms)
    );
    world
}

fn execute_send_of(world: &World) -> (CallId, ProviderCommand) {
    let (call, command) = world.only_execute();
    match &command {
        ProviderCommand::Send {
            id,
            message_id,
            content,
        } => {
            assert_eq!(id, &m());
            assert_eq!(message_id, &MessageIdHeader::from_local(&m()));
            assert_eq!(content, &world.entity().content);
        }
        other => panic!("expected Execute(Send), got {other:?}"),
    }
    (call, command)
}

#[test]
fn row_compose_creates_composing() {
    let mut world = World::new();

    world.compose();

    assert_eq!(world.send(), &Send::Composing);
    assert_eq!(world.entity().content.rev, Rev::FIRST);
    assert_eq!(world.observations(), Observations::Current);
    // the reconciler, not the transition, asks for the first save
    assert!(matches!(
        world.only_execute().1,
        ProviderCommand::SaveDraft { .. }
    ));
}

#[test]
fn row_adopt_draft_creates_composing_holding_the_row() {
    let mut world = World::new();
    let mut row = draft_row("old", "m", 7);
    row.authored_rev = Some(rev(1));

    world.user(Command::AdoptDraft {
        id: m(),
        row,
        body: body("adopted"),
    });

    assert_eq!(world.send(), &Send::Composing);
    assert_eq!(world.drafts(), [("old".to_owned(), Some(1))]);
    assert!(
        world.executes().is_empty(),
        "the adopted copy is wanted as is"
    );
}

#[test]
fn row_adopt_draft_takes_the_rows_own_rev_or_none() {
    let mut world = World::new();
    let mut foreign = draft_row("old", "m", 1);
    foreign.authored_local_id = None;
    foreign.authored_rev = None;

    world.user(Command::AdoptDraft {
        id: m(),
        row: foreign,
        body: body("adopted"),
    });

    // no rev header: not the wanted copy, so the entity saves its own first
    assert_eq!(world.drafts(), [("old".to_owned(), None)]);
    assert!(matches!(
        world.only_execute().1,
        ProviderCommand::SaveDraft { .. }
    ));
}

#[test]
fn row_edit_in_composing_bumps_the_rev() {
    let mut world = World::composed();

    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });

    assert_eq!(world.send(), &Send::Composing);
    assert_eq!(world.entity().content.rev, rev(2));
    assert_eq!(world.entity().content.body, body("v2"));
}

#[test]
fn row_edit_in_failed_returns_to_composing() {
    let mut world = failed();

    world.user(Command::Edit {
        id: m(),
        body: body("fixed"),
    });

    assert_eq!(world.send(), &Send::Composing);
    assert_eq!(world.entity().content.rev, rev(2));
}

#[test]
fn row_send_with_undo_window_holds_from_the_stamp() {
    let mut world = World::composed();

    world.user(Command::Send {
        id: m(),
        due: Some(HoldRequest::UndoWindow),
    });

    assert_eq!(
        world.send(),
        &Send::Held {
            due: Hold::Monotonic(Instant::from_millis(world.now_ms + 10_000))
        }
    );
    assert!(world.executes().is_empty());
}

#[test]
fn row_send_until_holds_on_the_wall_clock() {
    let mut world = World::composed();
    let at = world.wall_in_secs(60);

    world.user(Command::Send {
        id: m(),
        due: Some(HoldRequest::Until(at)),
    });

    assert_eq!(
        world.send(),
        &Send::Held {
            due: Hold::Wall(at)
        }
    );
    assert!(world.executes().is_empty());
}

#[test]
fn row_send_without_hold_dispatches_attempt_1() {
    let mut world = World::composed();

    world.user(Command::Send { id: m(), due: None });

    let (call, _) = execute_send_of(&world);
    assert_eq!(world.send(), &Send::Dispatching { attempt: 1, call });
}

#[test]
fn row_send_without_hold_before_settle_at_holds_until_settle_at() {
    let mut world = unsettled_composing();
    let settle_at = world.settle_at();

    world.user(Command::Send { id: m(), due: None });

    assert_eq!(
        world.send(),
        &Send::Held {
            due: Hold::Monotonic(settle_at)
        }
    );
    assert!(world.executes().is_empty(), "no command before settle_at");
    // a tick before settle_at moves nothing; at settle_at the send goes out
    world.tick_at(settle_at.as_millis() - 1);
    assert!(matches!(world.send(), Send::Held { .. }));
    world.tick_at(settle_at.as_millis());
    let (call, _) = execute_send_of(&world);
    assert_eq!(world.send(), &Send::Dispatching { attempt: 1, call });
}

#[test]
fn row_held_tick_due_passed_dispatches() {
    let walls = |world: &World| Hold::Wall(world.wall_in_secs(5));
    let monos = |world: &World| Hold::Monotonic(Instant::from_millis(world.now_ms + 10_000));
    for hold in [walls as fn(&World) -> Hold, monos] {
        let mut world = World::composed();
        let due = hold(&world);
        let request = match due {
            Hold::Wall(at) => HoldRequest::Until(at),
            Hold::Monotonic(_) => HoldRequest::UndoWindow,
        };
        world.user(Command::Send {
            id: m(),
            due: Some(request),
        });
        let wait = if matches!(due, Hold::Wall(_)) {
            5_000
        } else {
            10_000
        };

        world.tick_at(world.now_ms + wait - 1_000);
        assert_eq!(world.send(), &Send::Held { due }, "not yet due: {due:?}");
        assert!(world.effects.is_empty());

        world.tick_at(world.now_ms + 1_000);
        let (call, _) = execute_send_of(&world);
        assert_eq!(world.send(), &Send::Dispatching { attempt: 1, call });
    }
}

#[test]
fn row_held_tick_due_passed_before_settle_at_waits_for_it() {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    let due = held_mono(&mut world, 10_000);
    world.now_ms += 9_000;
    // the save in flight is lost: unsettled until 5 s from now, after the hold is due
    world.copy_outcome(copy_unknown());
    let settle_at = world.settle_at();
    assert!(settle_at.as_millis() > world.now_ms + 1_000);

    world.tick_at(world.now_ms + 2_000);
    assert_eq!(world.send(), &Send::Held { due }, "due, but not settled");
    assert!(world.executes().is_empty());
    // the shell is told to tick at the later of the two
    assert_eq!(world.kernel.next_deadline().mono, Some(settle_at));

    world.tick_at(settle_at.as_millis());
    let (call, _) = execute_send_of(&world);
    assert_eq!(world.send(), &Send::Dispatching { attempt: 1, call });
}

#[test]
fn row_held_cancel_returns_to_composing() {
    let mut world = World::composed();
    held_mono(&mut world, 10_000);

    world.user(Command::CancelSend { id: m() });

    assert_eq!(world.send(), &Send::Composing);
}

#[test]
fn row_held_restarted_rearms_a_monotonic_due() {
    let mut world = World::composed();
    held_mono(&mut world, 10_000);

    // the monotonic clock restarted from a small reading
    world.restart_at(100);

    assert_eq!(
        world.send(),
        &Send::Held {
            due: Hold::Monotonic(Instant::from_millis(100 + 10_000))
        }
    );
}

#[test]
fn row_held_restarted_keeps_a_wall_due() {
    let mut world = World::composed();
    let at = world.wall_in_secs(60);
    world.user(Command::Send {
        id: m(),
        due: Some(HoldRequest::Until(at)),
    });

    world.restart_at(100);

    assert_eq!(
        world.send(),
        &Send::Held {
            due: Hold::Wall(at)
        }
    );
}

#[test]
fn row_dispatching_accepted_delivers_and_records_the_readback() {
    for filing in [SendFiling::Provider, SendFiling::Client] {
        let mut world = dispatching();

        world.send_outcome(SendOutcome::Accepted {
            filing,
            readback: readback(vec![sent_row("s1", "m")], vec![]),
        });

        // delivered, and the Sent copy it read back is observed at once
        assert_eq!(world.observed("s1"), Some(CopyState::Sent));
        assert_eq!(world.send(), &Send::Delivered { filing });
    }
}

#[test]
fn row_dispatching_not_dispatched_below_cap_retries() {
    let mut world = dispatching();

    world.send_outcome(not_dispatched());

    // backoff(1) = base
    assert_eq!(
        world.send(),
        &Send::Retrying {
            attempt: 1,
            at: Instant::from_millis(world.now_ms + 1_000)
        }
    );
    assert!(world.notices().is_empty());
}

#[test]
fn row_dispatching_not_dispatched_records_what_the_attempt_left_behind() {
    let mut world = dispatching();
    // a JMAP send that created its email but failed to submit it
    let mut vehicle = draft_row("v1", "m", 1);
    vehicle.authored_local_id = None;
    vehicle.authored_rev = None;

    world.send_outcome(SendOutcome::NotDispatched {
        reason: Transient("busy".into()),
        readback: readback(vec![vehicle], vec![]),
    });

    assert!(matches!(world.send(), Send::Retrying { .. }));
    assert_eq!(world.observed("v1"), Some(CopyState::Draft(None)));
}

#[test]
fn row_dispatching_not_dispatched_at_cap_fails() {
    let mut world = dispatching();
    for attempt in 1..world.config.send_attempt_cap {
        world.send_outcome(not_dispatched());
        let at = match world.send() {
            Send::Retrying { at, .. } => at.as_millis(),
            other => panic!("{other:?}"),
        };
        world.tick_at(at);
        assert!(matches!(world.send(), Send::Dispatching { attempt: a, .. } if *a == attempt + 1));
    }

    world.send_outcome(not_dispatched());

    assert_eq!(
        world.send(),
        &Send::Failed {
            reason: FailReason::AttemptsExhausted
        }
    );
    assert_eq!(world.notices(), [Notice::SendFailed { id: m() }]);
}

#[test]
fn row_dispatching_rejected_fails_and_records_the_readback() {
    let mut world = dispatching();

    world.send_outcome(SendOutcome::Rejected {
        reason: rejected_reason(),
        readback: readback(vec![draft_row("v1", "m", 1)], vec![]),
    });

    assert_eq!(
        world.send(),
        &Send::Failed {
            reason: FailReason::Rejected(rejected_reason())
        }
    );
    assert_eq!(world.notices(), [Notice::SendFailed { id: m() }]);
    assert_eq!(world.observed("v1"), Some(CopyState::Draft(Some(rev(1)))));
}

#[test]
fn row_dispatching_unknown_is_uncertain_and_unsettles_the_scope() {
    let mut world = dispatching();
    let cause = Uncertainty::Reported("reset".into());

    world.send_outcome(SendOutcome::Unknown {
        cause: cause.clone(),
    });

    assert_eq!(world.send(), &Send::Uncertain { cause });
    assert_eq!(world.notices(), [Notice::SendUncertain { id: m() }]);
    assert_eq!(
        world.settle_at(),
        Instant::from_millis(world.now_ms + world.config.settle_ms)
    );
}

#[test]
fn row_dispatching_an_answer_that_does_not_fit_is_uncertain_not_rejected() {
    let mut world = dispatching();
    let call = world.send_call();

    // a copy outcome for a send call
    world.answer(call, ProviderOutcome::Copy(copy_unknown()));

    assert_eq!(
        world.send(),
        &Send::Uncertain {
            cause: Uncertainty::Misfit
        }
    );
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
}

#[test]
fn row_dispatching_restarted_is_uncertain_and_unsettles_from_the_restart() {
    let mut world = dispatching();

    world.restart_at(50);

    assert_eq!(
        world.send(),
        &Send::Uncertain {
            cause: Uncertainty::Restarted
        }
    );
    assert_eq!(world.notices(), [Notice::SendUncertain { id: m() }]);
    assert!(
        world.executes().is_empty(),
        "never re-dispatched after a crash"
    );
    assert_eq!(world.settle_at(), Instant::from_millis(50 + 5_000));
}

#[test]
fn row_retrying_tick_at_passed_dispatches_next_attempt() {
    let mut world = retrying();
    let Send::Retrying { at, .. } = *world.send() else {
        unreachable!()
    };

    world.tick_at(at.as_millis() - 1);
    assert!(matches!(world.send(), Send::Retrying { .. }));
    world.tick_at(at.as_millis());

    let (call, _) = execute_send_of(&world);
    assert_eq!(world.send(), &Send::Dispatching { attempt: 2, call });
}

#[test]
fn row_retrying_tick_before_settle_at_waits() {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(not_dispatched());
    let Send::Retrying { at, .. } = *world.send() else {
        unreachable!()
    };
    // the save in flight is lost after the backoff was set, so settle_at is later
    world.now_ms = at.as_millis() - 1;
    world.copy_outcome(copy_unknown());
    let settle_at = world.settle_at();

    world.tick_at(at.as_millis());
    assert!(matches!(world.send(), Send::Retrying { .. }));
    assert!(world.executes().is_empty());
    assert_eq!(world.kernel.next_deadline().mono, Some(settle_at));

    world.tick_at(settle_at.as_millis());
    assert!(matches!(world.send(), Send::Dispatching { attempt: 2, .. }));
}

#[test]
fn row_retrying_restarted_rearms_the_backoff() {
    let mut world = retrying();

    world.restart_at(7);

    assert_eq!(
        world.send(),
        &Send::Retrying {
            attempt: 1,
            at: Instant::from_millis(7 + 1_000)
        }
    );
}

#[test]
fn row_uncertain_or_failed_retry_send_starts_a_fresh_budget() {
    for mut world in [uncertain(), failed()] {
        world.now_ms += world.config.settle_ms; // past settle_at, if any

        world.user(Command::RetrySend { id: m() });

        let (call, _) = execute_send_of(&world);
        assert_eq!(world.send(), &Send::Dispatching { attempt: 1, call });
    }
}

#[test]
fn row_uncertain_retry_send_before_settle_at_is_rejected_with_the_time() {
    let mut world = uncertain();
    let settle_at = world.settle_at();
    let before = world.kernel.clone();

    let result = world.try_step(Event::User(Command::RetrySend { id: m() }));

    assert_eq!(
        result,
        Err(Rejected::NotBefore {
            id: m(),
            at: settle_at
        })
    );
    assert_eq!(world.kernel, before);
    world.tick_at(settle_at.as_millis());
    world.user(Command::RetrySend { id: m() });
    assert!(matches!(world.send(), Send::Dispatching { .. }));
}

#[test]
fn row_sent_copy_observed_delivers_from_every_unfinished_state() {
    type Build = fn() -> World;
    let states: [(&str, Build); 4] = [
        ("retrying", retrying),
        ("uncertain", uncertain),
        ("failed", failed),
        ("discarded", || {
            let mut world = World::composed();
            world.user(Command::Discard { id: m() });
            world
        }),
    ];
    for (name, build) in states {
        let mut world = build();

        world.cycle(vec![sent_row("s1", "m")]);

        assert_eq!(
            world.send(),
            &Send::Delivered {
                filing: SendFiling::Provider
            },
            "{name}"
        );
        assert!(world.retired.is_empty(), "{name}");
    }
}

#[test]
fn row_sent_copy_observed_needs_no_current_witness_but_destroys_nothing_unsettled() {
    let mut world = uncertain();
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));

    // a cycle that started before settle_at: the scope stays unsettled
    world.cycle(vec![sent_row("s1", "m")]);

    // delivery is monotonic evidence, used at once
    assert!(matches!(world.send(), Send::Delivered { .. }));
    // but cleaning up the draft is a decision that waits for settling
    assert!(world.executes().is_empty());
    assert!(world.retired.is_empty());

    world.settling_cycle(vec![sent_row("s1", "m")]);
    assert_eq!(
        world.only_execute().1,
        ProviderCommand::DestroyCopy {
            id: m(),
            copy: pid("d1")
        }
    );
    world.copy_done();
    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Adopted { sent: pid("s1") }
        }]
    );
}

#[test]
fn a_sent_copy_seen_while_dispatching_waits_for_the_answer() {
    // Not the spec's table: its call is still in flight and could be a second
    // send (a retry after an earlier attempt's copy was seen).
    let mut world = dispatching();

    world.cycle(vec![sent_row("s1", "m")]);
    assert!(matches!(world.send(), Send::Dispatching { .. }));
    assert!(world.executes().is_empty());

    world.send_outcome(send_unknown());

    assert!(matches!(world.send(), Send::Delivered { .. }));
    assert!(
        matches!(world.observations(), Observations::Unsettled { .. }),
        "the unknown answer still unsettles the scope"
    );
}

#[test]
fn a_spent_dispatch_call_is_superseded() {
    let mut world = dispatching();
    let call = world.send_call();
    world.send_outcome(send_unknown());

    let late = world.try_step(Event::Provider(
        call,
        ProviderOutcome::Send(send_ok(SendFiling::Client)),
    ));

    assert_eq!(late, Err(Rejected::Superseded { call }));
}

#[test]
fn row_discard_from_composing_uncertain_failed() {
    let states: [fn() -> World; 3] = [World::composed, uncertain, failed];
    for build in states {
        let mut world = build();

        world.user(Command::Discard { id: m() });

        assert_eq!(world.send(), &Send::Discarded);
    }
}

#[test]
fn a_send_is_dispatched_only_by_the_rows_that_name_it() {
    // Composing + Send, Held + Tick, Retrying + Tick, Uncertain/Failed +
    // RetrySend: each emits exactly one Execute(Send); nothing else does.
    let mut world = World::composed();
    held_mono(&mut world, 10_000);
    world.tick_at(world.now_ms + 10_000);
    assert_eq!(world.executes().len(), 1);
    world.send_outcome(not_dispatched());
    world.tick_at(world.now_ms + 1_000);
    assert_eq!(world.executes().len(), 1);
    // ticks, cycles and answers to other calls never dispatch
    world.tick_at(world.now_ms + 1_000);
    world.cycle(vec![]);
    assert!(world.executes().is_empty());
}
