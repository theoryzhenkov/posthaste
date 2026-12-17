//! The bounds the checker runs under. Each scenario is a small closed world the
//! checker explores to exhaustion, and runs once per ordering tier. Every count
//! is a number of occurrences the model may still offer (see [`Counts`]).
//!
//! The state space is the product of every budget, so each scenario gives a few
//! budgets room and holds the rest at zero; what it explores, it explores
//! completely. The world itself is fixed: two messages, two mailboxes plus Sent
//! and Drafts, one keyword, one authored message, an attempt cap of 2.

use posthaste_port::Tier;

use crate::ids::Msg;
use crate::model::{Bounds, Counts};

pub struct Scenario {
    pub name: String,
    pub bounds: Bounds,
    /// A model boundary: stop after generating this many states.
    pub target_states: usize,
}

/// A scenario before its tier is chosen.
struct Spec {
    name: &'static str,
    counts: Counts,
    rejections: bool,
    liveness: bool,
    msgs: &'static [Msg],
}

/// Every scenario may pull twice; the rest of the budget is its own.
const ZERO: Counts = Counts {
    pulls: 2,
    ..Bounds::base(Tier::Versioned).counts
};

const M1: &[Msg] = &[Msg::M1];
const BOTH: &[Msg] = Msg::MAIL.as_slice();

fn spec(name: &'static str, counts: Counts) -> Spec {
    Spec {
        name,
        counts,
        rejections: false,
        liveness: false,
        msgs: M1,
    }
}

impl Spec {
    fn rejections(mut self) -> Self {
        self.rejections = true;
        self
    }

    fn liveness(mut self) -> Self {
        self.liveness = true;
        self
    }

    fn both_messages(mut self) -> Self {
        self.msgs = BOTH;
        self
    }
}

/// Each spec under both tiers.
fn tiers(specs: Vec<Spec>, target_states: usize) -> Vec<Scenario> {
    specs
        .into_iter()
        .flat_map(|spec| {
            [
                (Tier::Versioned, "versioned"),
                (Tier::Linearizable, "linearizable"),
            ]
            .into_iter()
            .map(move |(tier, label)| Scenario {
                name: format!("{} [{label}]", spec.name),
                bounds: Bounds {
                    counts: spec.counts,
                    rejections: spec.rejections,
                    liveness: spec.liveness,
                    msgs: spec.msgs,
                    ..Bounds::base(tier)
                },
                target_states,
            })
        })
        .collect()
}

/// Small enough for `just backend test`: all together in well under a minute.
pub fn ci() -> Vec<Scenario> {
    tiers(
        vec![
            spec(
                "ci/changes+undo",
                Counts {
                    deltas: 2,
                    undos: 1,
                    ..ZERO
                },
            ),
            spec(
                "ci/changes+foreign",
                Counts {
                    deltas: 2,
                    foreign: 1,
                    ..ZERO
                },
            ),
            spec(
                "ci/batch+destroy",
                Counts {
                    deltas: 1,
                    destroys: 1,
                    ..ZERO
                },
            )
            .both_messages(),
            spec(
                "ci/changes+faults",
                Counts {
                    deltas: 2,
                    crashes: 1,
                    lates: 1,
                    ..ZERO
                },
            ),
            spec(
                "ci/changes+unsent",
                Counts {
                    deltas: 2,
                    crashes: 1,
                    unsents: 1,
                    offlines: 1,
                    ..ZERO
                },
            )
            .rejections(),
            spec(
                "ci/send",
                Counts {
                    composes: 1,
                    edits: 1,
                    sends: 1,
                    cancels: 1,
                    discards: 1,
                    retries: 1,
                    pulls: 3,
                    ..ZERO
                },
            )
            .rejections(),
            spec(
                "ci/send+faults",
                Counts {
                    composes: 1,
                    sends: 1,
                    retries: 1,
                    crashes: 1,
                    lates: 1,
                    unsents: 1,
                    offlines: 1,
                    pulls: 3,
                    ..ZERO
                },
            )
            .rejections(),
            spec(
                "ci/send+changes",
                Counts {
                    composes: 1,
                    sends: 1,
                    deltas: 1,
                    crashes: 1,
                    unsents: 1,
                    pulls: 3,
                    ..ZERO
                },
            ),
        ],
        30_000_000,
    )
}

/// Larger worlds for `just backend kernel-check` (nightly CI).
/// Each scenario stays small enough to exhaust cleanly within a 16 GB runner.
pub fn deep() -> Vec<Scenario> {
    tiers(
        vec![
            spec(
                "deep/changes+undo+crash+late",
                Counts {
                    deltas: 2,
                    undos: 1,
                    crashes: 1,
                    lates: 1,
                    ..ZERO
                },
            ),
            spec(
                "deep/changes+undo+reject+crash",
                Counts {
                    deltas: 2,
                    undos: 1,
                    crashes: 1,
                    ..ZERO
                },
            )
            .rejections(),
            spec(
                "deep/changes+undo+foreign",
                Counts {
                    deltas: 2,
                    undos: 1,
                    foreign: 1,
                    ..ZERO
                },
            ),
            spec(
                "deep/changes+foreign+destroy",
                Counts {
                    deltas: 2,
                    foreign: 1,
                    destroys: 1,
                    ..ZERO
                },
            ),
            spec(
                "deep/batch+faults",
                Counts {
                    deltas: 2,
                    crashes: 1,
                    lates: 1,
                    ..ZERO
                },
            )
            .both_messages(),
            spec(
                "deep/send+changes+faults",
                Counts {
                    composes: 1,
                    sends: 1,
                    retries: 1,
                    deltas: 1,
                    crashes: 1,
                    lates: 1,
                    unsents: 1,
                    ..ZERO
                },
            )
            .rejections(),
            spec(
                "deep/send+edit+cancel+crash",
                Counts {
                    composes: 1,
                    edits: 1,
                    sends: 1,
                    cancels: 1,
                    retries: 1,
                    discards: 1,
                    crashes: 1,
                    lates: 1,
                    pulls: 3,
                    ..ZERO
                },
            ),
        ],
        50_000_000,
    )
}

/// The liveness drain runs on every state, so these worlds are smaller.
pub fn liveness() -> Vec<Scenario> {
    tiers(
        vec![
            spec(
                "liveness/changes+foreign",
                Counts {
                    deltas: 2,
                    foreign: 1,
                    ..ZERO
                },
            )
            .liveness(),
            spec(
                "liveness/changes+crash",
                Counts {
                    deltas: 1,
                    foreign: 1,
                    crashes: 1,
                    lates: 1,
                    ..ZERO
                },
            )
            .liveness(),
            spec(
                "liveness/send+crash",
                Counts {
                    composes: 1,
                    sends: 1,
                    retries: 1,
                    crashes: 1,
                    lates: 1,
                    unsents: 1,
                    ..ZERO
                },
            )
            .rejections()
            .liveness(),
        ],
        20_000_000,
    )
}
