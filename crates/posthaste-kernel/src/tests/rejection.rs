//! Exhaustive rejection matrix: a representative of every `Send` variant (each
//! `Hold` kind, each `Delivered` filing) against every command and outcome kind
//! the tables do not accept. Each rejection must be an `Err`, and a valid event
//! must still work afterwards (so "rejected" is not just "ignored").

use super::send_table::{dispatching, failed, held_mono, retrying, uncertain};
use super::*;

struct Rep {
    name: &'static str,
    world: World,
    /// An event the tables accept in this state.
    valid: Event,
}

fn reps() -> Vec<Rep> {
    let composing = World::composed();

    let held_mono_world = {
        let mut world = World::composed();
        held_mono(&mut world, 10_000);
        world
    };
    let held_wall_world = {
        let mut world = World::composed();
        let at = world.wall_in_secs(60);
        world.user(Command::Send {
            id: m(),
            due: Some(HoldRequest::Until(at)),
        });
        world
    };

    let retrying_world = retrying();
    let retry_at = match retrying_world.send() {
        Send::Retrying { at, .. } => at.as_millis(),
        other => panic!("{other:?}"),
    };

    let delivered_provider = {
        let mut world = dispatching();
        world.send_outcome(send_ok(SendFiling::Provider));
        world.copy_done(); // destroys d1; provider files the Sent copy itself
        assert_eq!(world.op(), &CopyOp::Idle);
        world
    };
    let delivered_client = {
        let mut world = dispatching();
        world.send_outcome(send_ok(SendFiling::Client));
        world.copy_done(); // destroys d1; FileSent is now in flight
        world
    };
    let uncertain_world = {
        // at settle_at, so a `RetrySend` is possible
        let mut world = uncertain();
        world.at_settle();
        world
    };
    let discarded = {
        let mut world = World::composed();
        world.user(Command::Discard { id: m() });
        world
    };

    vec![
        Rep {
            name: "Composing",
            world: composing,
            valid: Event::User(Command::Send { id: m(), due: None }),
        },
        Rep {
            name: "Held(Monotonic)",
            world: held_mono_world,
            valid: Event::User(Command::CancelSend { id: m() }),
        },
        Rep {
            name: "Held(Wall)",
            world: held_wall_world,
            valid: Event::User(Command::CancelSend { id: m() }),
        },
        Rep {
            name: "Dispatching",
            valid: {
                let w = dispatching();
                Event::Provider(
                    w.send_call(),
                    ProviderOutcome::Send(send_ok(SendFiling::Provider)),
                )
            },
            world: dispatching(),
        },
        Rep {
            name: "Retrying",
            world: retrying_world,
            valid: Event::Tick, // stamped below at the deadline
        },
        Rep {
            name: "Uncertain",
            world: uncertain_world,
            valid: Event::User(Command::RetrySend { id: m() }),
        },
        Rep {
            name: "Failed",
            world: failed(),
            valid: Event::User(Command::RetrySend { id: m() }),
        },
        Rep {
            name: "Delivered(Provider)",
            world: delivered_provider,
            valid: Event::Remote(RemoteDelta::CycleStarted),
        },
        Rep {
            name: "Delivered(Client)",
            valid: {
                let call = delivered_client.copy_call();
                Event::Provider(
                    call,
                    ProviderOutcome::Copy(CopyOutcome::Done {
                        readback: readback(vec![sent_row("s1", "m")], vec![]),
                    }),
                )
            },
            world: delivered_client,
        },
        Rep {
            name: "Discarded",
            valid: {
                let call = discarded.copy_call();
                Event::Provider(
                    call,
                    ProviderOutcome::Copy(CopyOutcome::Done {
                        readback: readback(vec![], vec![pid("d1")]),
                    }),
                )
            },
            world: discarded,
        },
    ]
    .into_iter()
    .map(|mut rep| {
        if rep.name == "Retrying" {
            // the valid event is a Tick at the backoff deadline
            rep.world.now_ms = retry_at;
        }
        rep
    })
    .collect()
}

fn commands() -> Vec<(CommandKind, Command)> {
    vec![
        (
            CommandKind::Edit,
            Command::Edit {
                id: m(),
                body: body("x"),
            },
        ),
        (CommandKind::Send, Command::Send { id: m(), due: None }),
        (CommandKind::CancelSend, Command::CancelSend { id: m() }),
        (CommandKind::RetrySend, Command::RetrySend { id: m() }),
        (CommandKind::RetryCopy, Command::RetryCopy { id: m() }),
        (CommandKind::Discard, Command::Discard { id: m() }),
        (CommandKind::Dismiss, Command::Dismiss { id: m() }),
    ]
}

/// The commands the §3 and §6 tables accept in each state (the complement is
/// what the matrix rejects).
fn accepted(name: &str, command: CommandKind) -> bool {
    use CommandKind::*;
    match command {
        Edit => matches!(name, "Composing" | "Failed"),
        Send => name == "Composing",
        CancelSend => name.starts_with("Held"),
        RetrySend => matches!(name, "Uncertain" | "Failed"),
        RetryCopy => false, // only a Stuck op: see `retry_copy_needs_a_stuck_op`
        Discard => matches!(name, "Composing" | "Uncertain" | "Failed"),
        Dismiss => false, // only Discarded with a Stuck op: see `dismiss_needs_a_stuck_discard`
    }
}

#[test]
fn every_command_outside_the_tables_is_rejected_and_the_machine_still_works() {
    let mut rejected = 0;
    for rep in reps() {
        for (kind, command) in commands() {
            if accepted(rep.name, kind) {
                continue;
            }
            let mut world = rep.world_clone();
            let before = world.kernel.clone();

            let result = world.try_step(Event::User(command));

            assert_eq!(
                result,
                Err(Rejected::NoTransition {
                    id: m(),
                    command: kind
                }),
                "{} / {kind:?}",
                rep.name
            );
            assert_eq!(world.kernel, before, "{} / {kind:?}", rep.name);
            world.step(rep.valid.clone());
            assert_ne!(
                world.kernel, before,
                "{}: the valid event did nothing",
                rep.name
            );
            rejected += 1;
        }
    }
    // 10 states x 7 commands, minus the 10 accepted pairs
    assert_eq!(rejected, 60);
}

fn outcomes() -> Vec<(&'static str, ProviderOutcome)> {
    let copy = ProviderOutcome::Copy;
    let send = ProviderOutcome::Send;
    vec![
        ("Send::Accepted", send(send_ok(SendFiling::Provider))),
        ("Send::NotDispatched", send(not_dispatched())),
        ("Send::Unknown", send(send_unknown())),
        ("Send::Rejected", send(send_rejected())),
        (
            "Copy::Done",
            copy(CopyOutcome::Done {
                readback: readback(vec![sent_row("x", "m")], vec![]),
            }),
        ),
        ("Copy::NotApplied", copy(not_applied())),
        ("Copy::Unknown", copy(copy_unknown())),
        ("Copy::Rejected", copy(copy_rejected())),
        (
            "Delta::NotApplied",
            ProviderOutcome::Delta(DeltaOutcome::NotApplied {
                reason: Transient("x".into()),
            }),
        ),
    ]
}

#[test]
fn an_outcome_for_a_call_that_is_not_in_flight_is_superseded_and_changes_nothing() {
    let bogus = CallId::from_raw(9_999);
    for rep in reps() {
        for (name, outcome) in outcomes() {
            let mut world = rep.world_clone();
            let before = world.kernel.clone();

            let result = world.try_step(Event::Provider(bogus, outcome));

            assert_eq!(
                result,
                Err(Rejected::Superseded { call: bogus }),
                "{} / {name}",
                rep.name
            );
            assert_eq!(world.kernel, before);
            world.step(rep.valid.clone());
            assert_ne!(
                world.kernel, before,
                "{}: the valid event did nothing",
                rep.name
            );
        }
    }
}

/// live-call-resolves: an outcome for a call that is in flight is never
/// rejected, whatever its kind. An answer that does not fit is unknown.
#[test]
fn an_outcome_for_an_in_flight_call_is_never_rejected() {
    let mut fitted = 0;
    let mut unfitted = 0;
    for rep in reps() {
        let live = [
            match rep.world.send() {
                Send::Dispatching { call, .. } => Some((*call, true)),
                _ => None,
            },
            match rep.world.op() {
                CopyOp::InFlight { call, .. } => Some((*call, false)),
                _ => None,
            },
        ];
        for (call, is_send) in live.into_iter().flatten() {
            for (name, outcome) in outcomes() {
                let mut world = rep.world_clone();
                let fits = matches!(
                    (&outcome, is_send),
                    (ProviderOutcome::Send(_), true) | (ProviderOutcome::Copy(_), false)
                );

                let result = world.try_step(Event::Provider(call, outcome));

                assert!(result.is_ok(), "{} / {name}: {result:?}", rep.name);
                // the call is spent: a second answer is a late one
                assert_eq!(
                    world.try_step(Event::Provider(call, ProviderOutcome::Copy(copy_unknown()))),
                    Err(Rejected::Superseded { call }),
                    "{} / {name}",
                    rep.name
                );
                if fits {
                    fitted += 1;
                } else {
                    unfitted += 1;
                    assert!(
                        matches!(world.observations(), Observations::Unsettled { .. }),
                        "{} / {name}: a misfit is unknown",
                        rep.name
                    );
                }
            }
        }
    }
    assert!(fitted > 0 && unfitted > 0);
}

#[test]
fn tick_and_restarted_are_never_rejected() {
    for rep in reps() {
        for event in [Event::Tick, Event::Restarted] {
            let mut world = rep.world_clone();
            world.try_step(event.clone()).unwrap_or_else(|e| {
                panic!("{} / {event:?}: {e}", rep.name);
            });
        }
    }
}

#[test]
fn dismiss_needs_a_stuck_discard() {
    // extension row: §6 "retires when the user dismisses the notice", rejected otherwise
    let mut world = World::composed();
    world.user(Command::Discard { id: m() });
    world.copy_outcome(copy_rejected());
    assert!(matches!(world.op(), CopyOp::Stuck { .. }));

    world.user(Command::Dismiss { id: m() });

    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Destroyed
        }]
    );
    assert!(world.kernel.authored(&m()).is_none());
}

#[test]
fn retry_copy_needs_a_stuck_op_and_retry_send_does_not_unstick() {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world.copy_outcome(copy_rejected());
    assert!(matches!(world.op(), CopyOp::Stuck { .. }));
    // the send machine's retry acts on the send machine only
    assert_eq!(
        world.try_step(Event::User(Command::RetrySend { id: m() })),
        Err(Rejected::NoTransition {
            id: m(),
            command: CommandKind::RetrySend
        })
    );
    assert!(matches!(world.op(), CopyOp::Stuck { .. }));

    world.user(Command::RetryCopy { id: m() });

    assert!(matches!(world.op(), CopyOp::InFlight { .. }));
}

#[test]
fn unknown_and_duplicate_entities_are_rejected() {
    let mut world = World::new();
    for (_, command) in commands() {
        assert_eq!(
            world.try_step(Event::User(command)),
            Err(Rejected::UnknownEntity(m()))
        );
    }

    world.compose();
    assert_eq!(
        world.try_step(Event::User(Command::Compose {
            id: m(),
            body: body("again")
        })),
        Err(Rejected::DuplicateEntity(m()))
    );
    assert_eq!(
        world.try_step(Event::User(Command::AdoptDraft {
            id: m(),
            row: draft_row("d", "m", 1),
            body: body("again")
        })),
        Err(Rejected::DuplicateEntity(m()))
    );
}

#[test]
fn adopting_a_row_that_is_not_a_draft_is_rejected() {
    let mut world = World::new();

    let result = world.try_step(Event::User(Command::AdoptDraft {
        id: m(),
        row: sent_row("s", "x"),
        body: body("b"),
    }));

    assert_eq!(result, Err(Rejected::NotADraft(pid("s"))));
}

#[test]
fn adopting_a_draft_of_another_entity_or_one_already_adopted_is_rejected() {
    let mut world = World::new();

    // its headers name another entity
    assert_eq!(
        world.try_step(Event::User(Command::AdoptDraft {
            id: m(),
            row: draft_row("d", "other", 1),
            body: body("b"),
        })),
        Err(Rejected::DraftOfAnother {
            row: pid("d"),
            owner: lid("other")
        })
    );

    // already a copy of a live entity
    world.user(Command::AdoptDraft {
        id: m(),
        row: draft_row("d", "m", 1),
        body: body("b"),
    });
    let second = lid("second");
    let mut again = draft_row("d", "second", 1);
    again.authored_local_id = None;
    assert_eq!(
        world.try_step(Event::User(Command::AdoptDraft {
            id: second,
            row: again,
            body: body("b"),
        })),
        Err(Rejected::AlreadyACopy {
            row: pid("d"),
            owner: m()
        })
    );
}

#[test]
fn cycle_markers_complete_once_a_start_abandons_a_running_cycle_and_reset_waits_for_3c() {
    let mut world = World::new();

    assert_eq!(
        world.try_step(Event::Remote(RemoteDelta::CycleCompleted)),
        Err(Rejected::NoCycleRunning)
    );
    world.remote(RemoteDelta::CycleStarted);
    // a second start is the shell cancelling the first: accepted, never rejected
    world.remote(RemoteDelta::CycleStarted);
    assert_eq!(
        world.try_step(Event::Remote(RemoteDelta::Reset {
            scope: Scope::Account
        })),
        Err(Rejected::Unsupported)
    );
    world.remote(RemoteDelta::CycleCompleted);
    // the abandoned cycle never completes: one completion, then none is running
    assert_eq!(
        world.try_step(Event::Remote(RemoteDelta::CycleCompleted)),
        Err(Rejected::NoCycleRunning)
    );
}

#[test]
fn edit_at_the_last_rev_is_rejected_not_wrapped() {
    let mut world = World::composed();
    world.kernel = {
        let mut json: serde_json::Value = serde_json::to_value(&world.kernel).unwrap();
        json["authored"]["m"]["content"]["rev"] = u32::MAX.into();
        serde_json::from_value(json).unwrap()
    };

    let result = world.try_step(Event::User(Command::Edit {
        id: m(),
        body: body("x"),
    }));

    assert_eq!(result, Err(Rejected::RevExhausted(m())));
}

impl Rep {
    fn world_clone(&self) -> World {
        let mut world = World::new();
        world.kernel = self.world.kernel.clone();
        world.now_ms = self.world.now_ms;
        world
    }
}
