//! The small app tables: snoozes, undo history, address book, backfill jobs.

use super::*;

#[test]
fn snoozes_come_due_in_order_and_clear() {
    let harness = Harness::new();
    let a2 = account("a2");
    let due = |now: i64| -> Vec<(String, String, i64)> {
        harness
            .app
            .due_snoozes(now)
            .unwrap()
            .into_iter()
            .map(|snooze: DueSnooze| {
                (
                    snooze.account_id.to_string(),
                    snooze.provider_id.to_string(),
                    snooze.until_unix,
                )
            })
            .collect()
    };
    let row = |account: &str, id: &str, until: i64| (account.to_string(), id.to_string(), until);
    harness.app.snooze(&a1(), &pid("m1"), 100).unwrap();
    harness.app.snooze(&a1(), &pid("m2"), 50).unwrap();
    harness.app.snooze(&a2, &pid("m1"), 70).unwrap();

    assert!(due(49).is_empty());
    assert_eq!(due(60), [row("a1", "m2", 50)]);
    assert_eq!(
        due(100),
        [
            row("a1", "m2", 50),
            row("a2", "m1", 70),
            row("a1", "m1", 100)
        ]
    );

    // Snoozing again replaces the return time.
    harness.app.snooze(&a1(), &pid("m2"), 500).unwrap();
    assert_eq!(due(100), [row("a2", "m1", 70), row("a1", "m1", 100)]);

    assert!(harness.app.clear_snooze(&a1(), &pid("m1")).unwrap());
    assert!(!harness.app.clear_snooze(&a1(), &pid("m1")).unwrap());
    assert_eq!(due(1000), [row("a2", "m1", 70), row("a1", "m2", 500)]);
}

#[test]
fn a_snooze_backlog_drains_in_bounded_batches() {
    let harness = Harness::new();
    let backlog = DUE_SNOOZE_BATCH_LIMIT + 20;
    for index in 0..backlog {
        harness
            .app
            .snooze(&a1(), &pid(&format!("m{index:04}")), 10)
            .unwrap();
    }
    let batch = harness.app.due_snoozes(10).unwrap();
    assert_eq!(batch.len(), DUE_SNOOZE_BATCH_LIMIT);
    for snooze in &batch {
        harness
            .app
            .clear_snooze(&snooze.account_id, &snooze.provider_id)
            .unwrap();
    }
    assert_eq!(harness.app.due_snoozes(10).unwrap().len(), 20);
}

// ---- undo history -----------------------------------------------------------

fn step_ids(steps: &[posthaste_domain_model::RevLogStep]) -> Vec<&str> {
    steps.iter().map(|step| step.step_id.as_str()).collect()
}

#[test]
fn the_rev_log_appends_undoes_redoes_and_drops_the_redo_tail() {
    let harness = Harness::new();
    let append = |message: &str, second: i64| {
        let diff = json!({ "keywords": { "added": ["$flagged"], "removed": [] }, "note": message });
        harness
            .app
            .append_rev_step(
                &a1(),
                &NewRevStep {
                    message_id: message,
                    source_id: "a1",
                    diff: &diff,
                },
                at(second),
            )
            .unwrap()
    };
    let snapshot = || harness.app.rev_log_snapshot(&a1()).unwrap();

    let fresh = snapshot();
    assert!(fresh.steps.is_empty());
    assert_eq!(fresh.cursor.cursor_step_id, None);
    assert!(fresh.cursor.redo_tail.is_empty());
    assert!(harness.app.rev_step_back(&a1()).unwrap().is_none());
    assert!(harness.app.rev_step_forward(&a1()).unwrap().is_none());

    let (s1, s2, s3) = (append("m1", 1), append("m2", 2), append("m3", 3));
    assert_eq!([s1.seq, s2.seq, s3.seq], [1, 2, 3]);
    assert_eq!(s2.message_id, "m2");
    assert_eq!(s2.source_id, "a1");
    assert_eq!(s2.created_at, at(2));
    let appended = snapshot();
    assert_eq!(appended.steps, [s1.clone(), s2.clone(), s3.clone()]);
    assert_eq!(appended.steps[1].diff["note"], "m2");
    assert_eq!(appended.cursor.cursor_step_id.as_ref(), Some(&s3.step_id));
    assert!(appended.cursor.redo_tail.is_empty());

    // Undo returns the step to revert and moves the cursor below it.
    assert_eq!(harness.app.rev_step_back(&a1()).unwrap(), Some(s3.clone()));
    assert_eq!(harness.app.rev_step_back(&a1()).unwrap(), Some(s2.clone()));
    let undone = snapshot();
    assert_eq!(undone.cursor.cursor_step_id.as_ref(), Some(&s1.step_id));
    assert_eq!(
        undone.cursor.redo_tail,
        [s2.step_id.as_str(), s3.step_id.as_str()]
    );
    assert_eq!(undone.steps.len(), 3);

    // Redo returns the step to re-apply and moves the cursor onto it.
    assert_eq!(
        harness.app.rev_step_forward(&a1()).unwrap(),
        Some(s2.clone())
    );
    let redone = snapshot();
    assert_eq!(redone.cursor.cursor_step_id.as_ref(), Some(&s2.step_id));
    assert_eq!(redone.cursor.redo_tail, [s3.step_id.as_str()]);

    // A forward action drops the undone steps; their order numbers are not reused.
    let s4 = append("m4", 4);
    assert_eq!(s4.seq, 4);
    let forked = snapshot();
    assert_eq!(
        step_ids(&forked.steps),
        [
            s1.step_id.as_str(),
            s2.step_id.as_str(),
            s4.step_id.as_str()
        ]
    );
    assert_eq!(forked.cursor.cursor_step_id.as_ref(), Some(&s4.step_id));
    assert!(forked.cursor.redo_tail.is_empty());
    assert!(harness.app.rev_step_forward(&a1()).unwrap().is_none());

    // Undo everything: the cursor leaves the log and every step is redoable.
    for expected in [&s4, &s2, &s1] {
        assert_eq!(
            harness.app.rev_step_back(&a1()).unwrap().as_ref(),
            Some(expected)
        );
    }
    assert!(harness.app.rev_step_back(&a1()).unwrap().is_none());
    let all_undone = snapshot();
    assert_eq!(all_undone.cursor.cursor_step_id, None);
    assert_eq!(all_undone.cursor.redo_tail.len(), 3);

    // A forward action from there starts the history over.
    let s5 = append("m5", 5);
    assert_eq!(s5.seq, 5);
    let restarted = snapshot();
    assert_eq!(restarted.steps, std::slice::from_ref(&s5));
    assert_eq!(restarted.cursor.cursor_step_id, Some(s5.step_id));

    // Another account has its own history.
    let other = harness.app.rev_log_snapshot(&account("a2")).unwrap();
    assert!(other.steps.is_empty());
}

#[test]
fn the_rev_log_keeps_a_bounded_history() {
    let harness = Harness::new();
    let diff = json!({});
    let total = MAX_REV_LOG_HISTORY + 10;
    for index in 0..total {
        harness
            .app
            .append_rev_step(
                &a1(),
                &NewRevStep {
                    message_id: &format!("m{index}"),
                    source_id: "a1",
                    diff: &diff,
                },
                at(0),
            )
            .unwrap();
    }
    let snapshot = harness.app.rev_log_snapshot(&a1()).unwrap();
    assert_eq!(snapshot.steps.len(), MAX_REV_LOG_HISTORY);
    assert_eq!(snapshot.steps[0].message_id, "m10");
    assert_eq!(snapshot.steps[0].seq, 11);
    let newest = snapshot.steps.last().unwrap();
    assert_eq!(newest.message_id, format!("m{}", total - 1));
    assert_eq!(
        snapshot.cursor.cursor_step_id.as_ref(),
        Some(&newest.step_id)
    );
}

// ---- address book -----------------------------------------------------------

fn recipient(name: Option<&str>, email: &str) -> Recipient {
    Recipient {
        name: name.map(ToString::to_string),
        email: email.to_string(),
    }
}

#[test]
fn the_address_book_remembers_addresses_by_last_use() {
    let harness = Harness::new();
    let listed = |limit: usize| -> Vec<(String, Option<String>, Timestamp)> {
        harness
            .app
            .list_addresses(&a1(), limit)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.email, entry.name, entry.last_used_at))
            .collect()
    };
    let row = |email: &str, name: Option<&str>, second: i64| {
        (email.to_string(), name.map(ToString::to_string), at(second))
    };
    harness
        .app
        .record_addresses(
            &a1(),
            &[
                recipient(Some("Bob"), " Bob@Example.com "),
                recipient(None, "carol@example.com"),
                recipient(Some("Nobody"), "  "),
            ],
            at(100),
        )
        .unwrap();
    assert_eq!(
        listed(10),
        [
            row("bob@example.com", Some("Bob"), 100),
            row("carol@example.com", None, 100),
        ]
    );

    // A later use without a name keeps the name and moves the address up.
    harness
        .app
        .record_addresses(&a1(), &[recipient(None, "CAROL@example.com")], at(200))
        .unwrap();
    harness
        .app
        .record_addresses(&a1(), &[recipient(Some(" "), "bob@example.com")], at(150))
        .unwrap();
    assert_eq!(
        listed(10),
        [
            row("carol@example.com", None, 200),
            row("bob@example.com", Some("Bob"), 150),
        ]
    );

    // Older mail recorded later does not move an address back; a new name wins.
    harness
        .app
        .record_addresses(
            &a1(),
            &[recipient(Some("Robert"), "bob@example.com")],
            at(50),
        )
        .unwrap();
    assert_eq!(
        listed(10),
        [
            row("carol@example.com", None, 200),
            row("bob@example.com", Some("Robert"), 150),
        ]
    );
    assert_eq!(listed(1), [row("carol@example.com", None, 200)]);
    assert!(listed(0).is_empty());
    assert!(harness
        .app
        .list_addresses(&account("a2"), 10)
        .unwrap()
        .is_empty());
}

// ---- backfill jobs ----------------------------------------------------------

#[test]
fn a_backfill_job_records_its_progress_until_it_finishes() {
    let harness = Harness::new();
    let job = harness
        .app
        .create_backfill_job(&a1(), "rule-tag-invoices", at(100))
        .unwrap();
    assert_eq!(job.account_id, a1());
    assert_eq!(job.rule_id, "rule-tag-invoices");
    assert_eq!(job.status, BackfillStatus::Pending);
    assert_eq!((job.matched, job.applied), (0, 0));
    assert_eq!(job.started_at, at(100));
    assert_eq!(job.finished_at, None);
    assert_eq!(
        harness.app.list_backfill_jobs(&a1()).unwrap(),
        std::slice::from_ref(&job)
    );

    let progress = |status, matched, applied, last_error: Option<&str>| BackfillProgress {
        status,
        matched,
        applied,
        last_error: last_error.map(ToString::to_string),
    };
    let running = harness
        .app
        .update_backfill_job(
            job.id,
            &progress(BackfillStatus::Running, 10, 4, None),
            at(110),
        )
        .unwrap()
        .expect("the job exists");
    assert_eq!(running.status, BackfillStatus::Running);
    assert_eq!((running.matched, running.applied), (10, 4));
    assert_eq!(running.finished_at, None);
    assert!(!running.status.is_finished());

    // A failed batch is recorded; a retry clears the finish time again.
    let failed = harness
        .app
        .update_backfill_job(
            job.id,
            &progress(BackfillStatus::Failed, 10, 4, Some("provider offline")),
            at(120),
        )
        .unwrap()
        .expect("the job exists");
    assert_eq!(failed.finished_at, Some(at(120)));
    assert_eq!(failed.last_error.as_deref(), Some("provider offline"));
    let retried = harness
        .app
        .update_backfill_job(
            job.id,
            &progress(BackfillStatus::Running, 10, 6, None),
            at(130),
        )
        .unwrap()
        .expect("the job exists");
    assert_eq!(retried.finished_at, None);
    assert_eq!(retried.last_error, None);

    let completed = harness
        .app
        .update_backfill_job(
            job.id,
            &progress(BackfillStatus::Completed, 12, 12, None),
            at(140),
        )
        .unwrap()
        .expect("the job exists");
    assert_eq!(completed.status, BackfillStatus::Completed);
    assert_eq!(completed.finished_at, Some(at(140)));
    assert_eq!(completed.started_at, at(100));

    // Jobs list oldest first, per account; an unknown id updates nothing.
    let second = harness
        .app
        .create_backfill_job(&a1(), "rule-archive-old", at(150))
        .unwrap();
    let other = harness
        .app
        .create_backfill_job(&account("a2"), "rule-other", at(160))
        .unwrap();
    assert_eq!(
        harness.app.list_backfill_jobs(&a1()).unwrap(),
        [completed, second]
    );
    assert_eq!(
        harness.app.list_backfill_jobs(&account("a2")).unwrap(),
        [other]
    );
    assert!(harness
        .app
        .update_backfill_job(
            9999,
            &progress(BackfillStatus::Running, 1, 1, None),
            at(170)
        )
        .unwrap()
        .is_none());
}
