//! Scenarios: the review's two critical bugs, the retry path of a failing
//! destroy, and the checker's findings (H3, the lingering request).

use super::*;

/// Every call the kernel has outstanding, from its own state.
fn outstanding(world: &World) -> usize {
    world
        .kernel
        .entities()
        .map(|(_, a)| {
            usize::from(matches!(a.send, Send::Dispatching { .. }))
                + usize::from(matches!(a.copies.op, CopyOp::InFlight { .. }))
        })
        .sum()
}

fn destroy_of(copy: &str) -> ProviderCommand {
    ProviderCommand::DestroyCopy {
        id: m(),
        copy: pid(copy),
    }
}

fn saved(id: &str, at_rev: u32) -> ProviderOutcome {
    ProviderOutcome::Copy(CopyOutcome::Done {
        readback: readback(vec![draft_row(id, "m", at_rev)], vec![]),
    })
}

// --- C1: a save in flight when the draft is discarded or sent ----------------

#[test]
fn c1_discard_while_a_save_is_in_flight_destroys_the_late_copy_and_retires_after() {
    let mut world = World::new();
    world.compose();
    let save = world.copy_call();

    // the user discards while the save is still out
    world.user(Command::Discard { id: m() });
    assert_eq!(world.send(), &Send::Discarded);
    assert!(
        world.executes().is_empty(),
        "one copy command in flight at a time"
    );
    assert!(world.retired.is_empty());

    // the save lands after all: the copy is observed, then destroyed
    world.answer(save, saved("d1", 1));
    assert_eq!(world.only_execute().1, destroy_of("d1"));
    assert!(world.retired.is_empty(), "not retired before convergence");

    world.copy_done();

    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Destroyed
        }]
    );
    assert_eq!(outstanding(&world), 0);
}

#[test]
fn c1_discard_while_a_save_is_unknown_destroys_the_copy_sync_shows_after_settling() {
    let mut world = World::new();
    world.compose();
    world.copy_outcome(copy_unknown());
    world.user(Command::Discard { id: m() });

    // a cycle that started before settle_at shows nothing yet; one that started
    // at settle_at shows the late-landing copy, and only then is it destroyed
    world.cycle(vec![]);
    assert!(world.retired.is_empty(), "not retired while unsettled");
    world.at_settle();
    world.remote(RemoteDelta::CycleStarted);
    world.remote(changes(vec![draft_row("late", "m", 1)], vec![]));
    assert!(
        world.executes().is_empty(),
        "no command until the cycle completes"
    );
    world.remote(RemoteDelta::CycleCompleted);

    assert_eq!(world.only_execute().1, destroy_of("late"));
    world.copy_done();
    assert_eq!(world.retired.len(), 1);
    assert_eq!(world.retired[0].reason, Retirement::Destroyed);
}

#[test]
fn c1_send_while_a_save_is_in_flight_leaves_no_draft_behind() {
    let mut world = World::new();
    world.compose();
    let save = world.copy_call();

    world.user(Command::Send { id: m(), due: None });
    let send_call = world.only_execute().0;
    assert!(matches!(world.send(), Send::Dispatching { .. }));

    // the save lands while the send is out: nothing is destroyed during the send
    world.answer(save, saved("d1", 1));
    assert!(world.executes().is_empty());

    // the send is accepted: the draft goes
    world.answer(
        send_call,
        ProviderOutcome::Send(send_ok(SendFiling::Provider)),
    );
    assert_eq!(world.only_execute().1, destroy_of("d1"));
    world.copy_done();
    assert!(
        world.retired.is_empty(),
        "the Sent copy is not observed yet"
    );

    world.cycle(vec![sent_row("s1", "m")]);
    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Adopted { sent: pid("s1") }
        }]
    );
}

// --- C2: a crash during a save ------------------------------------------------

#[test]
fn c2_crash_during_a_save_resumes_after_a_cycle_that_starts_at_settle_at() {
    let mut world = World::new();
    world.compose();

    world.restart_at(5);
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
    // time passes and the user keeps typing: nothing is issued to the scope
    world.tick_at(3_000);
    world.user(Command::Edit {
        id: m(),
        body: body("typed after the crash"),
    });
    assert!(world.executes().is_empty());
    // a cycle that started before settle_at does not settle it
    world.cycle(vec![]);
    assert!(world.executes().is_empty());

    world.at_settle();
    world.cycle(vec![]);

    // the save of the current rev goes out again
    let (_, command) = world.only_execute();
    assert_eq!(
        command,
        ProviderCommand::SaveDraft {
            id: m(),
            content: world.entity().content.clone()
        }
    );
    assert_eq!(world.entity().content.rev, rev(2));
}

#[test]
fn c2_crash_during_a_save_that_landed_finds_it_in_the_settling_cycle_and_does_not_save_twice() {
    let mut world = World::new();
    world.compose();
    world.restart_at(5);
    world.at_settle();

    // the save had landed: the cycle observes it at the wanted rev
    world.cycle(vec![draft_row("d1", "m", 1)]);

    assert!(world.executes().is_empty());
    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(world.observations(), Observations::Current);
}

#[test]
fn c2_a_cycle_running_at_the_crash_cannot_settle_the_scope() {
    let mut world = World::new();
    world.remote(RemoteDelta::CycleStarted);
    world.compose();
    world.restart_at(5);

    // the old cycle's completion arrives from a dead process: nothing is running
    assert_eq!(
        world.try_step(Event::Remote(RemoteDelta::CycleCompleted)),
        Err(Rejected::NoCycleRunning)
    );
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
}

// --- H3: a stale observation must not destroy the Sent copy ---------------------

/// A JMAP send creates its email in Drafts, a fetch observes it there as a
/// rev-less draft copy, the send lands in Sent and its answer is lost. The
/// stale observation must not get the Sent copy destroyed.
#[test]
fn h3_a_stale_draft_observation_of_the_send_vehicle_never_destroys_the_sent_copy() {
    let mut world = dispatching_with_d1_observed();
    // the fetch saw the email the send had created, still in Drafts
    let mut vehicle = draft_row("v1", "m", 1);
    vehicle.authored_local_id = None;
    vehicle.authored_rev = None;
    world.remote(RemoteDelta::CycleStarted);
    world.remote(changes(vec![vehicle], vec![]));
    // the send landed and its answer was lost
    world.send_outcome(send_unknown());
    assert!(matches!(world.send(), Send::Uncertain { .. }));

    // the rest of the cycle completes: it started before settle_at, so the
    // scope is unsettled and the "draft copy" is not destroyed
    world.remote(RemoteDelta::CycleCompleted);
    assert!(world.executes().is_empty());

    // a cycle that started at settle_at shows the email where it is now
    world.at_settle();
    world.cycle(vec![sent_row("v1", "m")]);
    assert!(matches!(world.send(), Send::Delivered { .. }));
    assert_eq!(world.observed("v1"), Some(CopyState::Sent));
    // only the saved draft is destroyed
    assert_eq!(world.only_execute().1, destroy_of("d1"));
}

fn dispatching_with_d1_observed() -> World {
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world
}

// --- the lingering request ------------------------------------------------------

#[test]
fn a_lingering_send_after_an_unknown_answer_is_never_retired_around() {
    // The send's answer is lost; the entity is discarded; nothing may retire
    // it until a cycle that started at settle_at shows whether the send landed.
    let mut world = dispatching_with_d1_observed();
    world.send_outcome(send_unknown());
    world.user(Command::Discard { id: m() });
    assert_eq!(world.send(), &Send::Discarded);
    assert!(world.executes().is_empty(), "no command while unsettled");

    world.cycle(vec![]);
    assert!(world.retired.is_empty(), "the send may still land");
    assert!(world.executes().is_empty());

    // the send had landed: the cycle at settle_at shows it, so the discarded
    // message shows as sent, because it was
    world.at_settle();
    world.cycle(vec![sent_row("s1", "m")]);
    assert!(matches!(world.send(), Send::Delivered { .. }));
    assert_eq!(world.only_execute().1, destroy_of("d1"));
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
fn a_further_unknown_outcome_moves_since_and_settle_at_forward() {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world.copy_outcome(copy_unknown());
    let Observations::Unsettled { since, settle_at } = world.observations() else {
        panic!("not unsettled")
    };

    // nothing is issued before settle_at, so the send waits; a second unknown
    // after it extends the bound
    world.user(Command::Send { id: m(), due: None });
    assert!(matches!(world.send(), Send::Held { .. }));
    world.tick_at(settle_at.as_millis());
    world.send_outcome(send_unknown());

    let Observations::Unsettled {
        since: later_since,
        settle_at: later,
    } = world.observations()
    else {
        panic!("not unsettled")
    };
    assert!(later_since > since);
    assert_eq!(
        later,
        Instant::from_millis(settle_at.as_millis() + world.config.settle_ms)
    );
}

// --- failing destroys ----------------------------------------------------------

#[test]
fn a_failing_destroy_retries_with_backoff_and_converges() {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world.copy_done(); // save d2; destroy d1 follows
    let mut attempts = 1;

    // the provider refuses twice, then accepts
    for _ in 0..2 {
        world.copy_outcome(not_applied());
        let CopyOp::Backoff { at, .. } = *world.op() else {
            panic!("{:?}", world.op())
        };
        world.tick_at(at.as_millis());
        attempts += 1;
        assert!(matches!(
            world.op(),
            CopyOp::InFlight { attempt, command: CopyCommand::DestroyCopy(_), .. } if *attempt == attempts
        ));
    }
    world.copy_done();

    assert_eq!(world.op(), &CopyOp::Idle);
    assert_eq!(world.drafts(), [("d2".to_owned(), Some(2))]);
    assert!(world.notices().is_empty());
}

#[test]
fn a_destroy_that_never_works_goes_stuck_with_a_notice_and_dismissal_retires_a_discard() {
    let mut world = World::composed();
    world.user(Command::Discard { id: m() });
    loop {
        world.copy_outcome(not_applied());
        match world.op().clone() {
            CopyOp::Backoff { at, .. } => world.tick_at(at.as_millis()),
            CopyOp::Stuck { reason } => {
                assert_eq!(world.notices(), [Notice::CopyStuck { id: m(), reason }]);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(
        world.retired.is_empty(),
        "a stuck discard does not retire by itself"
    );

    world.user(Command::Dismiss { id: m() });

    assert_eq!(world.retired[0].reason, Retirement::Destroyed);
}
