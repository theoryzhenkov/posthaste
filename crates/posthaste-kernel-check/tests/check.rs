//! Runs of the pipeline model against the real kernel.
//!
//! The CI-sized scenarios run with `just backend test`; the deep and liveness
//! scenarios are `#[ignore]`d and run by `just backend kernel-check`. Every
//! scenario must exhaust its state space: a run that stops at its state target
//! proves nothing about the states it did not reach, so it fails.

use std::collections::BTreeSet;

use posthaste_kernel_check::report::{default_threads, run_scenarios, violated_names, Report};
use posthaste_kernel_check::scenarios;

fn threads() -> usize {
    default_threads()
}

fn assert_clean(reports: &[(String, Report)]) {
    let violated = violated_names(reports);
    assert!(violated.is_empty(), "violated properties: {violated:?}");
    let truncated: Vec<_> = reports
        .iter()
        .filter(|(_, report)| report.truncated)
        .map(|(name, _)| name.as_str())
        .collect();
    assert!(
        truncated.is_empty(),
        "scenarios stopped at their state target, not exhausted: {truncated:?}"
    );
}

#[test]
fn ci_scenarios_hold() {
    let reports = run_scenarios(&scenarios::ci(), threads());
    assert_clean(&reports);

    // A safety property that passes proves nothing if the model cannot reach
    // the situations it guards, so each witness must be reached somewhere.
    let reached: BTreeSet<_> = reports
        .iter()
        .flat_map(|(_, report)| report.witnessed.iter().copied())
        .collect();
    let missed: Vec<_> = reports
        .iter()
        .flat_map(|(_, report)| report.unwitnessed.iter().copied())
        .filter(|witness| !reached.contains(witness))
        .collect();
    assert!(missed.is_empty(), "witnesses never reached: {missed:?}");
}

#[test]
#[ignore = "deep scenarios; run by `just backend kernel-check`"]
fn deep_scenarios_hold() {
    assert_clean(&run_scenarios(&scenarios::deep(), threads()));
}

#[test]
#[ignore = "liveness scenarios; run by `just backend kernel-check`"]
fn liveness_scenarios_hold() {
    assert_clean(&run_scenarios(&scenarios::liveness(), threads()));
}
