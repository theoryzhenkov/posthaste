//! L1-kernel §4: one logical clock, and `Unsettled` until a cycle that started
//! at or after `settle_at` completes.

use super::send_table::unsettled_composing;
use super::*;

#[test]
fn a_cycle_that_started_before_settle_at_does_not_settle_the_scope() {
    let mut world = unsettled_composing();
    let settle_at = world.settle_at();

    world.now_ms = settle_at.as_millis() - 1;
    world.cycle(vec![]);

    assert_eq!(world.settle_at(), settle_at);
    assert!(world.executes().is_empty());
}

#[test]
fn a_cycle_that_started_at_settle_at_settles_the_scope() {
    let mut world = unsettled_composing();

    world.at_settle();
    world.cycle(vec![]);

    assert_eq!(world.observations(), Observations::Current);
    // reconcile now runs: nothing is observed, so the save is issued again
    assert!(matches!(
        world.only_execute().1,
        ProviderCommand::SaveDraft { .. }
    ));
}

#[test]
fn a_cycle_running_when_the_outcome_was_unknown_does_not_settle_it() {
    let mut world = World::new();
    world.compose();
    world.remote(RemoteDelta::CycleStarted); // before the unknown outcome
    world.copy_outcome(copy_unknown());
    world.at_settle();

    world.remote(RemoteDelta::CycleCompleted);

    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
}

#[test]
fn an_abandoned_cycle_settles_nothing() {
    let mut world = unsettled_composing();
    world.at_settle();
    world.remote(RemoteDelta::CycleStarted); // at settle_at, but...
    world.now_ms += 1;
    world.remote(RemoteDelta::CycleStarted); // ...the shell cancelled it

    // the abandoned cycle does not complete; the second one does, and it
    // started at or after settle_at too, so it settles
    world.remote(RemoteDelta::CycleCompleted);
    assert_eq!(world.observations(), Observations::Current);

    // whereas a cycle running at a restart is abandoned for good
    let mut world = unsettled_composing();
    world.at_settle();
    world.remote(RemoteDelta::CycleStarted);
    world.restart_at(world.now_ms);
    assert_eq!(
        world.try_step(Event::Remote(RemoteDelta::CycleCompleted)),
        Err(Rejected::NoCycleRunning)
    );
    assert!(matches!(
        world.observations(),
        Observations::Unsettled { .. }
    ));
}

#[test]
fn restarted_takes_the_settle_bound_again_from_its_own_stamp() {
    let mut world = unsettled_composing();

    // the monotonic clock restarted from a small reading: the old settle_at
    // means nothing, so it is armed again
    world.restart_at(10);

    assert_eq!(world.settle_at(), Instant::from_millis(10 + 5_000));
}

#[test]
fn a_current_scope_stays_current_across_a_restart_with_nothing_in_flight() {
    let mut world = World::composed();

    world.restart_at(10);

    assert_eq!(world.observations(), Observations::Current);
}

#[test]
fn no_decision_on_absence_or_a_mutable_property_is_made_while_unsettled() {
    let mut world = unsettled_composing();

    // absence: "nothing is there, so create it" waits
    world.tick_at(world.now_ms + 1);
    assert!(world.executes().is_empty());

    // a mutable property: "this copy is still a draft, so destroy it" waits
    world.cycle(vec![draft_row("d9", "m", 7)]);
    assert!(world.executes().is_empty());
}
