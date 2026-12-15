//! One test per row of the L2-authored-mail §4 copy-op table, named after the row.

use super::*;

fn edited(world: &mut World) {
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
}

/// Composing at rev 2 with `d1` (rev 1) observed and the save of rev 2 in flight.
fn saving_rev_2() -> World {
    let mut world = World::composed();
    edited(&mut world);
    world
}

/// Composing at rev 2 with `d1` and `d2` observed and `DestroyCopy(d1)` in flight.
fn destroying_d1() -> World {
    let mut world = saving_rev_2();
    world.copy_done();
    assert!(matches!(
        world.op(),
        CopyOp::InFlight { command: CopyCommand::DestroyCopy(id), .. } if id == &pid("d1")
    ));
    world
}

fn in_flight(command: CopyCommand, attempt: u32, call: CallId) -> CopyOp {
    CopyOp::InFlight {
        command,
        attempt,
        call,
    }
}

#[test]
fn row_idle_reconcile_returns_command_issues_it() {
    // SaveDraft
    let mut world = World::new();
    world.compose();
    let (call, command) = world.only_execute();
    assert_eq!(
        command,
        ProviderCommand::SaveDraft {
            id: m(),
            content: world.entity().content.clone()
        }
    );
    assert_eq!(
        world.op(),
        &in_flight(CopyCommand::SaveDraft { rev: Rev::FIRST }, 1, call)
    );

    // DestroyCopy
    let world = destroying_d1();
    let (call, command) = world.only_execute();
    assert_eq!(
        command,
        ProviderCommand::DestroyCopy {
            id: m(),
            copy: pid("d1")
        }
    );
    assert_eq!(
        world.op(),
        &in_flight(CopyCommand::DestroyCopy(pid("d1")), 1, call)
    );

    // FileSent
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(send_ok(SendFiling::Client));
    // the draft goes first, then the Sent copy is filed
    world.copy_done();
    let (call, command) = world.only_execute();
    assert_eq!(
        command,
        ProviderCommand::FileSent {
            id: m(),
            message_id: MessageIdHeader::from_local(&m()),
            content: world.entity().content.clone()
        }
    );
    assert_eq!(world.op(), &in_flight(CopyCommand::FileSent, 1, call));
}

#[test]
fn row_idle_does_not_issue_while_the_scope_is_unsettled() {
    let mut world = World::new();
    world.compose();
    world.copy_outcome(copy_unknown());

    // nothing a user does while unsettled issues a copy command
    edited(&mut world);
    world.tick_at(world.now_ms + 1);

    assert_eq!(world.op(), &CopyOp::Idle);
    assert!(world.executes().is_empty());
}

#[test]
fn row_in_flight_done_idles_and_records_the_readback() {
    // Saved
    let mut world = World::new();
    world.compose();
    world.copy_done();
    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(world.drafts(), [("d1".to_owned(), Some(1))]);

    // Destroyed: recorded as gone, not forgotten
    let mut world = destroying_d1();
    world.copy_done();
    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(world.drafts(), [("d2".to_owned(), Some(2))]);
    assert_eq!(world.observed("d1"), Some(CopyState::Gone));

    // Filed
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(send_ok(SendFiling::Client));
    world.copy_done();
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
fn row_in_flight_done_that_does_not_answer_its_command_is_unknown_not_rejected() {
    let mut world = saving_rev_2();
    let call = world.copy_call();

    // a readback of some other command (a destroy of d1) for a save
    world.answer(
        call,
        ProviderOutcome::Copy(CopyOutcome::Done {
            readback: readback(vec![], vec![pid("d1")]),
        }),
    );

    assert_eq!(world.op(), &CopyOp::Idle);
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
    // nothing from the misfit readback was recorded
    assert_eq!(world.observed("d1"), Some(CopyState::Draft(Some(rev(1)))));
}

#[test]
fn row_in_flight_an_answer_of_the_wrong_kind_is_unknown_not_rejected() {
    let mut world = saving_rev_2();
    let call = world.copy_call();

    world.answer(call, ProviderOutcome::Send(send_ok(SendFiling::Provider)));

    assert_eq!(world.op(), &CopyOp::Idle);
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
}

#[test]
fn row_in_flight_not_applied_below_cap_backs_off() {
    let mut world = saving_rev_2();

    world.copy_outcome(not_applied());

    assert_eq!(
        world.op(),
        &CopyOp::Backoff {
            attempt: 1,
            at: Instant::from_millis(world.now_ms + 1_000)
        }
    );
    assert!(world.executes().is_empty());
    assert_eq!(world.observations(), Observations::Current, "a refusal");
}

#[test]
fn row_in_flight_not_applied_at_cap_is_stuck() {
    let mut world = saving_rev_2();
    for _ in 1..world.config.copy_attempt_cap {
        world.copy_outcome(not_applied());
        let CopyOp::Backoff { at, .. } = *world.op() else {
            panic!("{:?}", world.op())
        };
        world.tick_at(at.as_millis());
    }

    world.copy_outcome(not_applied());

    let reason = StuckReason::AttemptsExhausted;
    assert_eq!(
        world.op(),
        &CopyOp::Stuck {
            reason: reason.clone()
        }
    );
    assert_eq!(world.notices(), [Notice::CopyStuck { id: m(), reason }]);
}

#[test]
fn row_in_flight_rejected_is_stuck() {
    let mut world = saving_rev_2();

    world.copy_outcome(copy_rejected());

    let reason = StuckReason::Rejected(rejected_reason());
    assert_eq!(
        world.op(),
        &CopyOp::Stuck {
            reason: reason.clone()
        }
    );
    assert_eq!(world.notices(), [Notice::CopyStuck { id: m(), reason }]);
    assert_eq!(world.observations(), Observations::Current, "a refusal");
}

#[test]
fn row_in_flight_unknown_idles_and_unsettles_the_scope() {
    let mut world = saving_rev_2();

    world.copy_outcome(copy_unknown());

    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(
        world.settle_at(),
        Instant::from_millis(world.now_ms + world.config.settle_ms)
    );
    assert!(world.executes().is_empty());
}

#[test]
fn row_in_flight_restarted_idles_and_unsettles_from_the_restart() {
    let mut world = saving_rev_2();

    world.restart_at(50);

    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(world.settle_at(), Instant::from_millis(50 + 5_000));
    assert!(world.executes().is_empty());
}

#[test]
fn row_idle_after_unknown_reissues_once_a_cycle_after_settle_at_completes() {
    let mut world = saving_rev_2();
    world.copy_outcome(copy_unknown());

    world.settling_cycle(vec![]);

    // settled, and reconciled in the same step: the save is issued again
    assert_eq!(world.observations(), Observations::Current);
    assert!(matches!(
        world.op(),
        CopyOp::InFlight {
            attempt: 1,
            command: CopyCommand::SaveDraft { .. },
            ..
        }
    ));
}

#[test]
fn row_backoff_tick_at_passed_issues_the_next_attempt() {
    let mut world = destroying_d1();
    world.copy_outcome(not_applied());
    let CopyOp::Backoff { at, .. } = *world.op() else {
        panic!("{:?}", world.op())
    };

    world.tick_at(at.as_millis() - 1);
    assert!(matches!(world.op(), CopyOp::Backoff { .. }));
    assert!(world.effects.is_empty());
    world.tick_at(at.as_millis());

    let (call, command) = world.only_execute();
    assert!(matches!(command, ProviderCommand::DestroyCopy { .. }));
    assert_eq!(
        world.op(),
        &in_flight(CopyCommand::DestroyCopy(pid("d1")), 2, call)
    );
}

#[test]
fn row_backoff_tick_at_passed_idles_when_reconcile_returns_none() {
    let mut world = destroying_d1();
    world.copy_outcome(not_applied());
    // sync shows the copy gone (someone else removed it)
    world.cycle_delta(changes(vec![], vec![pid("d1")]));
    assert!(
        matches!(world.op(), CopyOp::Backoff { .. }),
        "observation does not issue"
    );
    let CopyOp::Backoff { at, .. } = *world.op() else {
        unreachable!()
    };

    world.tick_at(at.as_millis());

    assert_eq!(world.op(), &CopyOp::Idle);
    assert!(world.executes().is_empty());
}

#[test]
fn row_backoff_tick_at_passed_idles_when_the_scope_is_unsettled() {
    let mut world = destroying_d1();
    world.copy_outcome(not_applied());
    let CopyOp::Backoff { at, .. } = *world.op() else {
        panic!("{:?}", world.op())
    };
    // the send goes unknown meanwhile: the scope is unsettled
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(send_unknown());

    world.tick_at(at.as_millis());

    assert_eq!(world.op(), &CopyOp::Idle);
    assert!(world.executes().is_empty());
}

#[test]
fn row_backoff_restarted_rearms() {
    let mut world = destroying_d1();
    world.copy_outcome(not_applied());

    world.restart_at(9);

    assert_eq!(
        world.op(),
        &CopyOp::Backoff {
            attempt: 1,
            at: Instant::from_millis(9 + 1_000)
        }
    );
}

#[test]
fn row_stuck_retry_copy_edit_or_restart_idles() {
    let stuck = || {
        let mut world = saving_rev_2();
        world.copy_outcome(copy_rejected());
        world
    };
    let unstick: [fn(&mut World); 3] = [
        |w| w.user(Command::RetryCopy { id: m() }),
        |w| {
            w.user(Command::Edit {
                id: m(),
                body: body("v3"),
            })
        },
        |w| w.restart_at(10),
    ];
    for how in unstick {
        let mut world = stuck();

        how(&mut world);

        // idle, then reconciled again in the same step
        assert!(
            matches!(
                world.op(),
                CopyOp::InFlight {
                    attempt: 1,
                    command: CopyCommand::SaveDraft { .. },
                    ..
                }
            ),
            "{:?}",
            world.op()
        );
    }
}

#[test]
fn stuck_is_left_alone_by_ticks_and_cycles() {
    let mut world = saving_rev_2();
    world.copy_outcome(copy_rejected());

    world.tick_at(1_000_000);
    world.cycle(vec![]);

    assert!(matches!(world.op(), CopyOp::Stuck { .. }));
}
