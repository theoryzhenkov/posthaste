//! Observation (§4): classifying rows into copies by exact lookup, the
//! per-object ordering rule, removals, absence from a complete id set;
//! retirement (§6); and kernel-level contracts (call ids, deadlines,
//! serialization).

use std::collections::BTreeSet;

use super::*;

/// Composing `m` at rev 1 with no copy observed: the save was lost, so the
/// scope is unsettled and rows are the only input (and nothing acts on them).
fn unobserved() -> World {
    let mut world = World::new();
    world.compose();
    world.copy_outcome(copy_unknown());
    world
}

fn row(id: &str) -> RemoteMessage {
    RemoteMessage {
        id: pid(id),
        message_id: None,
        authored_local_id: None,
        authored_rev: None,
        keywords: BTreeSet::new(),
        roles: BTreeSet::new(),
    }
}

fn seen(world: &World, id: &str) -> Seq {
    world.entity().copies.objects[&pid(id)].seen
}

#[test]
fn a_draft_is_a_copy_by_authored_local_id() {
    let mut world = unobserved();
    let mut by_header = row("a");
    by_header.authored_local_id = Some(m());
    by_header.keywords = [Keyword::DRAFT].into();

    world.cycle(vec![by_header]);

    assert_eq!(world.drafts(), [("a".to_owned(), None)]);
}

#[test]
fn a_draft_is_a_copy_by_message_id_in_the_drafts_mailbox() {
    let mut world = unobserved();
    let mut by_message_id = row("a");
    by_message_id.message_id = Some(msg_id("m"));
    by_message_id.roles = [MailboxRole::Drafts].into();
    by_message_id.authored_rev = Some(rev(1));

    world.cycle(vec![by_message_id]);

    assert_eq!(world.drafts(), [("a".to_owned(), Some(1))]);
}

#[test]
fn message_ids_match_normalized_with_or_without_angle_brackets() {
    let normalized = MessageIdHeader::from_local(&m()).normalized().to_owned();
    for spelling in [msg_id("m"), normalized, format!(" {} ", msg_id("m"))] {
        let mut world = unobserved();
        let mut sent = sent_row("s", "m");
        sent.message_id = Some(spelling.clone());

        world.cycle(vec![sent]);

        assert_eq!(world.observed("s"), Some(CopyState::Sent), "{spelling:?}");
    }
}

#[test]
fn rows_of_other_entities_and_ordinary_mail_are_ignored() {
    let mut world = unobserved();
    let mut other_entity = draft_row("a", "other", 1);
    other_entity.message_id = Some(msg_id("other"));
    let mut inbox_self_send = sent_row("b", "m");
    inbox_self_send.roles = [MailboxRole::Inbox].into(); // sent to ourselves, received in Inbox
    let no_headers_draft = {
        let mut r = row("c");
        r.keywords = [Keyword::DRAFT].into();
        r
    };

    world.cycle(vec![other_entity, inbox_self_send, no_headers_draft]);

    assert!(world.entity().copies.objects.is_empty());
}

#[test]
fn a_sent_copy_is_in_sent_without_draft_and_carries_the_message_id() {
    let mut world = unobserved();
    // in Sent but still $draft: a draft copy, not a Sent copy
    let mut still_draft = sent_row("a", "m");
    still_draft.keywords = [Keyword::DRAFT].into();
    // in Sent with another Message-ID: ordinary mail
    let mut other_id = sent_row("b", "m");
    other_id.message_id = Some(msg_id("other"));

    world.cycle(vec![still_draft, other_id]);
    assert_eq!(world.entity().copies.sent_copy(), None);
    assert_eq!(world.drafts(), [("a".to_owned(), None)]);

    world.cycle(vec![sent_row("s", "m")]);
    // Composing has no row for a Sent copy: the send machine does not move
    assert_eq!(world.send(), &Send::Composing);
    assert_eq!(world.entity().copies.sent_copy(), Some(&pid("s")));
}

#[test]
fn recording_a_known_copy_again_changes_only_when_it_was_seen() {
    let mut world = unobserved();
    world.cycle(vec![draft_row("a", "m", 1)]);
    let first = seen(&world, "a");

    world.cycle(vec![draft_row("a", "m", 1)]);

    assert_eq!(world.observed("a"), Some(CopyState::Draft(Some(rev(1)))));
    assert!(seen(&world, "a") > first, "the newer observation replaces");
}

#[test]
fn a_known_copy_that_changes_rev_is_updated_and_one_that_leaves_drafts_is_gone() {
    let mut world = unobserved();
    world.cycle(vec![draft_row("a", "m", 1)]);

    world.cycle(vec![draft_row("a", "m", 2)]);
    assert_eq!(world.drafts(), [("a".to_owned(), Some(2))]);

    // moved to Archive: no longer a draft copy, even though its headers still name us
    let mut moved = draft_row("a", "m", 2);
    moved.keywords.clear();
    moved.roles = [MailboxRole::Archive].into();
    world.cycle(vec![moved]);
    assert!(world.drafts().is_empty());
    assert_eq!(world.observed("a"), Some(CopyState::Gone));
}

#[test]
fn removals_and_complete_id_sets_remove_copies_in_their_scope_only() {
    let mut world = unobserved();
    world.cycle(vec![draft_row("a", "m", 1), draft_row("b", "m", 1)]);

    world.cycle_delta(changes(vec![], vec![pid("a")]));
    assert_eq!(world.drafts(), [("b".to_owned(), Some(1))]);
    assert_eq!(world.observed("a"), Some(CopyState::Gone));

    // a complete Sent mailbox listing says nothing about drafts
    let snapshot = |scope, keep: &[&str]| RemoteDelta::Snapshot {
        scope,
        page: vec![],
        ids: Some(CompleteIdSet(keep.iter().map(|id| pid(id)).collect())),
        next: Checkpoint::default(),
    };
    world.cycle_delta(snapshot(Scope::Mailbox(MailboxRole::Sent), &[]));
    assert_eq!(world.drafts(), [("b".to_owned(), Some(1))]);

    world.cycle_delta(snapshot(Scope::Mailbox(MailboxRole::Drafts), &["zzz"]));
    assert!(world.drafts().is_empty());
}

#[test]
fn a_removal_of_an_id_that_is_no_copy_of_ours_records_nothing() {
    let mut world = unobserved();

    world.cycle_delta(changes(vec![], vec![pid("somebody-elses-mail")]));

    assert!(world.entity().copies.objects.is_empty());
}

#[test]
fn a_snapshot_page_is_observed_like_upserts() {
    let mut world = unobserved();

    world.cycle_delta(RemoteDelta::Snapshot {
        scope: Scope::Mailbox(MailboxRole::Drafts),
        page: vec![draft_row("a", "m", 1)],
        ids: None,
        next: Checkpoint::default(),
    });

    assert_eq!(world.drafts(), [("a".to_owned(), Some(1))]);
}

#[test]
fn an_adopted_draft_without_our_headers_is_not_forgotten_by_the_next_sync() {
    let mut world = World::new();
    let mut foreign = row("old");
    foreign.keywords = [Keyword::DRAFT].into();
    world.user(Command::AdoptDraft {
        id: m(),
        row: foreign.clone(),
        body: body("adopted"),
    });
    assert!(matches!(
        world.only_execute().1,
        ProviderCommand::SaveDraft { .. }
    ));

    world.cycle(vec![foreign]);

    // known by id, so recorded; it has no rev header, so it is not the wanted
    // copy: the entity saves its own (already in flight since the adoption)
    // and then removes this one
    assert_eq!(world.drafts(), [("old".to_owned(), None)]);
    assert!(world.executes().is_empty());
    world.copy_done();
    assert_eq!(
        world.only_execute().1,
        ProviderCommand::DestroyCopy {
            id: m(),
            copy: pid("old")
        }
    );
}

// --- ordering by Seq ---------------------------------------------------------

/// Composing at rev 2: `d1` destroyed by a readback, `d2` observed; a fetch
/// that started before the readback is still to be delivered.
fn destroyed_d1_with_a_stale_fetch_pending() -> World {
    let mut world = World::composed();
    world.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world.remote(RemoteDelta::CycleStarted); // started before every answer below
    world.copy_done(); // d2 saved
    world.copy_done(); // d1 destroyed
    assert_eq!(world.observed("d1"), Some(CopyState::Gone));
    assert_eq!(world.op(), &CopyOp::Idle);
    world
}

#[test]
fn a_fetch_older_than_a_readback_does_not_override_it() {
    let mut world = destroyed_d1_with_a_stale_fetch_pending();

    // the fetch, taken before d1 was destroyed, still shows d1 (and not d2)
    world.remote(changes(vec![draft_row("d1", "m", 1)], vec![]));

    assert_eq!(
        world.observed("d1"),
        Some(CopyState::Gone),
        "not resurrected"
    );
    assert_eq!(world.observed("d2"), Some(CopyState::Draft(Some(rev(2)))));
    assert!(world.executes().is_empty(), "so nothing is destroyed again");
}

#[test]
fn a_stale_snapshot_absence_does_not_override_a_readback_either() {
    let mut world = destroyed_d1_with_a_stale_fetch_pending();

    // the old snapshot has never heard of d2
    world.remote(RemoteDelta::Snapshot {
        scope: Scope::Account,
        page: vec![draft_row("d1", "m", 1)],
        ids: Some(CompleteIdSet([pid("d1")].into())),
        next: Checkpoint::default(),
    });

    assert_eq!(world.observed("d2"), Some(CopyState::Draft(Some(rev(2)))));
    assert_eq!(world.observed("d1"), Some(CopyState::Gone));
    assert!(world.executes().is_empty());
}

#[test]
fn a_fetch_started_after_a_readback_replaces_it() {
    let mut world = destroyed_d1_with_a_stale_fetch_pending();
    world.remote(RemoteDelta::CycleCompleted);

    // another client changed d2 since
    let mut foreign = draft_row("d2", "m", 2);
    foreign.authored_rev = Some(rev(9));
    world.cycle(vec![foreign]);

    assert_eq!(world.observed("d2"), Some(CopyState::Draft(Some(rev(9)))));
}

#[test]
fn a_gone_record_is_dropped_once_a_cycle_that_started_after_it_completes() {
    let mut world = destroyed_d1_with_a_stale_fetch_pending();

    // the cycle that was running when d1 went gone does not drop it
    world.remote(RemoteDelta::CycleCompleted);
    assert_eq!(world.observed("d1"), Some(CopyState::Gone));

    world.cycle(vec![]);
    assert_eq!(world.observed("d1"), None);
}

#[test]
fn deltas_of_one_cycle_are_applied_in_order() {
    let mut world = unobserved();

    world.remote(RemoteDelta::CycleStarted);
    world.remote(changes(vec![draft_row("a", "m", 1)], vec![]));
    world.remote(changes(vec![], vec![pid("a")]));
    world.remote(RemoteDelta::CycleCompleted);

    assert_eq!(world.observed("a"), Some(CopyState::Gone));
}

#[test]
fn rows_an_abandoned_cycle_delivered_are_still_observations() {
    let mut world = unobserved();
    world.remote(RemoteDelta::CycleStarted);
    world.remote(changes(vec![draft_row("a", "m", 1)], vec![]));

    world.remote(RemoteDelta::CycleStarted); // the shell cancelled the first

    assert_eq!(world.observed("a"), Some(CopyState::Draft(Some(rev(1)))));
}

#[test]
fn a_delta_outside_a_cycle_is_rejected() {
    let mut world = unobserved();

    let result = world.try_step(Event::Remote(changes(vec![draft_row("a", "m", 1)], vec![])));

    assert_eq!(result, Err(Rejected::NoCycleRunning));
}

// --- retirement (§6) -------------------------------------------------------

#[test]
fn delivered_retires_as_adopted_when_converged_with_its_sent_copy() {
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(send_ok(SendFiling::Provider));
    world.copy_done(); // d1 destroyed
    assert!(world.retired.is_empty(), "no Sent copy observed yet");
    assert!(world.kernel.authored(&m()).is_some());

    world.cycle(vec![sent_row("s1", "m")]);

    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Adopted { sent: pid("s1") }
        }]
    );
    assert!(world.kernel.authored(&m()).is_none());
}

#[test]
fn discarded_retires_as_destroyed_once_no_copy_remains() {
    let mut world = World::composed();
    world.user(Command::Discard { id: m() });
    assert!(world.retired.is_empty());

    world.copy_done();

    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Destroyed
        }]
    );
}

#[test]
fn discarded_retires_when_the_backoff_finds_nothing_left_to_do() {
    let mut world = World::new();
    world.compose();
    world.copy_outcome(not_applied());
    world.user(Command::Discard { id: m() });
    let CopyOp::Backoff { at, .. } = *world.op() else {
        panic!("{:?}", world.op())
    };
    assert!(world.retired.is_empty());

    world.tick_at(at.as_millis());

    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Destroyed
        }]
    );
}

#[test]
fn retirement_waits_for_a_current_witness() {
    let mut world = World::new();
    world.compose();
    world.user(Command::Discard { id: m() });
    world.copy_outcome(copy_unknown()); // the save may still land

    // nothing observed, op idle, but the scope is unsettled
    world.cycle(vec![]);
    assert!(world.retired.is_empty(), "retired on an unsettled scope");

    world.settling_cycle(vec![]);
    assert_eq!(
        world.retired,
        [Retired {
            id: m(),
            reason: Retirement::Destroyed
        }]
    );
}

// --- kernel contracts ------------------------------------------------------

#[test]
fn one_counter_mints_call_ids_cycle_stamps_and_readback_stamps() {
    let mut world = World::new();
    world.compose();
    let save = world.only_execute().0;
    world.copy_done();
    let readback_seen = seen(&world, "d1");
    world.remote(RemoteDelta::CycleStarted);
    world.remote(changes(vec![draft_row("d1", "m", 1)], vec![]));
    let cycle_seen = seen(&world, "d1");
    world.remote(RemoteDelta::CycleCompleted);
    world.user(Command::Send { id: m(), due: None });
    let send = world.only_execute().0;

    // Seq order is the order of issue
    assert!(save.as_raw() < readback_seen.as_raw());
    assert!(readback_seen.as_raw() < cycle_seen.as_raw());
    assert!(cycle_seen.as_raw() < send.as_raw());
    // the same state and event give the same stamps
    assert_eq!(World::composed().kernel, World::composed().kernel);
}

#[test]
fn next_deadline_reports_the_earliest_on_each_clock() {
    let mut world = World::composed();
    assert_eq!(world.kernel.next_deadline(), Deadlines::default());

    super::send_table::held_mono(&mut world, 10_000);
    assert_eq!(
        world.kernel.next_deadline(),
        Deadlines {
            mono: Some(Instant::from_millis(world.now_ms + 10_000)),
            wall: None
        }
    );

    world.user(Command::CancelSend { id: m() });
    let due = world.wall_in_secs(30);
    world.user(Command::Send {
        id: m(),
        due: Some(HoldRequest::Until(due)),
    });
    assert_eq!(
        world.kernel.next_deadline(),
        Deadlines {
            mono: None,
            wall: Some(due)
        }
    );
}

#[test]
fn next_deadline_includes_retrying_and_backoff() {
    let world = super::send_table::retrying();
    let Send::Retrying { at, .. } = *world.send() else {
        unreachable!()
    };
    assert_eq!(world.kernel.next_deadline().mono, Some(at));

    // an earlier copy backoff wins
    let mut world2 = World::composed();
    world2.user(Command::Edit {
        id: m(),
        body: body("v2"),
    });
    world2.copy_outcome(not_applied());
    let CopyOp::Backoff { at, .. } = *world2.op() else {
        unreachable!()
    };
    assert_eq!(world2.kernel.next_deadline().mono, Some(at));
}

#[test]
fn the_kernel_round_trips_through_serde_and_holds_no_config() {
    let mut world = World::composed();
    world.user(Command::Send { id: m(), due: None });
    world.send_outcome(send_unknown());
    let json = serde_json::to_string(&world.kernel).unwrap();

    let back: Kernel = serde_json::from_str(&json).unwrap();

    assert_eq!(back, world.kernel);
    for config_field in ["undo_window", "attempt_cap", "backoff", "settle_ms"] {
        assert!(!json.contains(config_field), "{config_field} in {json}");
    }
}

#[test]
fn zero_is_not_a_rev_on_the_wire() {
    assert!(serde_json::from_str::<Rev>("0").is_err());
    assert_eq!(serde_json::from_str::<Rev>("3").unwrap(), rev(3));
}

#[test]
fn backoff_doubles_up_to_the_cap() {
    let config = World::new().config;

    let waits: Vec<u64> = (1..=6).map(|attempt| config.backoff_ms(attempt)).collect();

    assert_eq!(waits, [1_000, 2_000, 4_000, 8_000, 8_000, 8_000]);
    assert_eq!(config.backoff_ms(u32::MAX), 8_000);
}
