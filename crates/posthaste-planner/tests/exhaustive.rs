//! Small-universe exhaustive check of the planner: 2 messages, 2 mailboxes, 1
//! keyword. For each base state of each message and every sequence of up to 3
//! user changes, the test claims a command (with the last change either before
//! the claim or while the command is in flight), settles it with each class of
//! outcome, and then runs claim-and-settle rounds to the end. After every step
//! it checks the laws of L2-planner §7.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::*;
use posthaste_algebra::{apply, residual, Delta, MessageState, Patch, Version};
use posthaste_planner::{
    apply_user, poll, settle, BaseWrite, Input, PatchRow, PatchWrite, Retirement, Settled,
    UserChange,
};
use posthaste_port::{Command, ItemOutcome, Outcome, Reason, Tier};
use posthaste_vocab::{MessageRef, ProviderId};

const MESSAGES: [&str; 2] = ["m1", "m2"];

/// What the user has asked of each message, applied in order: the model the
/// view must equal while no row has been given up on.
type Intent = BTreeMap<ProviderId, Option<MessageState>>;

#[derive(Clone)]
struct World {
    base: BTreeMap<ProviderId, MessageState>,
    rows: BTreeMap<MessageRef, PatchRow>,
    intent: Intent,
    order: u64,
    /// What happened so far, printed only when a check fails.
    log: Vec<Logged>,
}

// The fields are only ever read by `Debug`, when a check fails.
#[allow(dead_code)]
#[derive(Clone, Debug)]
enum Logged {
    User(UserChange),
    Claim(Option<Command>),
    Settle(Class, Box<Settled>),
}

impl World {
    fn new(base: &[MessageState; 2]) -> Self {
        let base: BTreeMap<_, _> = MESSAGES
            .iter()
            .map(|m| pid(m))
            .zip(base.iter().cloned())
            .collect();
        Self {
            intent: base
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect(),
            base,
            rows: BTreeMap::new(),
            order: 0,
            log: vec![],
        }
    }

    fn input(&self) -> Input {
        Input {
            messages: self.base.clone(),
            mailboxes: [mb("a"), mb("b")].into(),
            rows: self.rows.clone(),
            ..Input::default()
        }
    }

    fn view(&self, id: &ProviderId) -> Option<MessageState> {
        match (
            self.rows.get(&MessageRef::Remote(id.clone())),
            self.base.get(id),
        ) {
            (
                Some(PatchRow {
                    patch: Patch::Destroy,
                    ..
                }),
                _,
            )
            | (_, None) => None,
            (
                Some(PatchRow {
                    patch: Patch::Change(d),
                    ..
                }),
                Some(s),
            ) => Some(apply(s, d)),
            (None, Some(s)) => Some(s.clone()),
        }
    }

    fn apply_rows(&mut self, writes: &[PatchWrite]) {
        let mut seen = BTreeSet::new();
        for write in writes {
            let target = match write {
                PatchWrite::Upsert(row) => &row.target,
                PatchWrite::Delete(target, _) => target,
            };
            assert!(
                seen.insert(target.clone()),
                "two writes for {target:?}: {writes:?}\n{:#?}",
                self.log
            );
        }
        for write in writes {
            match write {
                PatchWrite::Upsert(row) => {
                    self.rows.insert(row.target.clone(), row.clone());
                }
                PatchWrite::Delete(target, why) => {
                    assert!(
                        self.rows.remove(target).is_some(),
                        "deleted a missing row {target:?}\n{:#?}",
                        self.log
                    );
                    if let (MessageRef::Remote(id), Retirement::Rejected | Retirement::Exhausted) =
                        (target, why)
                    {
                        // The user's wish was given up on: the view falls back to base.
                        self.intent.insert(id.clone(), self.base.get(id).cloned());
                    }
                }
            }
        }
    }

    fn apply_base(&mut self, writes: &[BaseWrite]) {
        for write in writes {
            match write {
                BaseWrite::Through(w) => {
                    let state = self
                        .base
                        .get_mut(&w.id)
                        .expect("write-through to a present message");
                    *state = apply(state, &w.delta);
                }
                BaseWrite::Gone { id, .. } => {
                    self.base.remove(id);
                }
            }
        }
    }

    fn user(&mut self, change: &UserChange) {
        self.log.push(Logged::User(change.clone()));
        let targets: Vec<&MessageRef> = match change {
            UserChange::Change { targets, .. } | UserChange::Destroy { targets } => {
                targets.iter().collect()
            }
        };
        let alive = targets.iter().all(|t| match t {
            MessageRef::Remote(id) => matches!(self.intent.get(id), Some(Some(_))),
            MessageRef::Authored(_) => false,
        });
        let result = apply_user(&self.input(), change, self.order + 1);
        assert_eq!(result.is_ok(), alive, "validate-on-commit\n{:#?}", self.log);
        let Ok(writes) = result else { return };
        self.order += 1;
        self.apply_rows(&writes);
        for target in targets {
            let MessageRef::Remote(id) = target else {
                unreachable!()
            };
            let next = match (change, &self.intent[id]) {
                (UserChange::Change { delta, .. }, Some(s)) => Some(apply(s, delta)),
                _ => None,
            };
            self.intent.insert(id.clone(), next);
        }
    }

    /// The laws that hold between any two steps.
    fn check(&self, step: &str) {
        for id in MESSAGES.iter().map(|m| pid(m)) {
            assert_eq!(
                self.view(&id),
                self.intent[&id],
                "view = apply(base, patch) after {step}: {id}\n{:#?}",
                self.log
            );
            let row = self.rows.get(&MessageRef::Remote(id.clone()));
            let wanted = match (row, self.base.get(&id)) {
                (
                    Some(PatchRow {
                        patch: Patch::Destroy,
                        ..
                    }),
                    Some(_),
                ) => true,
                (
                    Some(PatchRow {
                        patch: Patch::Change(d),
                        unconfirmed: true,
                        ..
                    }),
                    Some(_),
                ) => !d.is_empty(),
                (
                    Some(PatchRow {
                        patch: Patch::Change(d),
                        unconfirmed: false,
                        ..
                    }),
                    Some(s),
                ) => !residual(s, d).is_empty(),
                (Some(_), None) => false,
                (None, _) => false,
            };
            // Only a poll retires, so between polls a row may be empty-residual;
            // right after one, every row has work to do.
            assert!(
                step != "claim" || row.is_some() == wanted,
                "after a poll a row exists iff its residual is non-empty: {id}\n{:#?}",
                self.log
            );
            if let Some(row) = row {
                assert!(
                    row.attempts <= CAP,
                    "attempts never exceed the cap after {step}\n{:#?}",
                    self.log
                );
            }
        }
    }

    /// A claim: poll, retire, and check the command against the rows.
    fn claim(&mut self, now_secs: u64) -> Option<Command> {
        let plan = poll(&self.input(), &config(), secs(now_secs));
        let writes: Vec<_> = plan
            .retire
            .iter()
            .map(|(t, why)| PatchWrite::Delete(t.clone(), *why))
            .collect();
        self.apply_rows(&writes);
        self.log.push(Logged::Claim(plan.command.clone()));
        self.check("claim");
        self.check_command(plan.command.as_ref());
        plan.command
    }

    fn residual_of(&self, id: &ProviderId) -> Option<Option<Delta>> {
        let row = self.rows.get(&MessageRef::Remote(id.clone()))?;
        Some(match &row.patch {
            Patch::Destroy => None,
            Patch::Change(d) if row.unconfirmed => Some(d.clone()),
            Patch::Change(d) => Some(residual(&self.base[id], d)),
        })
    }

    /// One residual, only rows with it, the oldest ready group, nothing above
    /// the batch limit.
    fn check_command(&self, command: Option<&Command>) {
        let Some(command) = command else {
            assert!(
                self.rows.is_empty(),
                "rows left but no command (all are ready)\n{:#?}",
                self.log
            );
            return;
        };
        let (messages, wanted) = match command {
            Command::Change { messages, delta } => (messages, Some(delta.clone())),
            Command::Destroy { messages } => (messages, None),
            other => panic!("not a planner command: {other:?}"),
        };
        let mut group: Vec<(u64, &ProviderId)> = self
            .rows
            .values()
            .filter_map(|r| match &r.target {
                MessageRef::Remote(id) if self.residual_of(id) == Some(wanted.clone()) => {
                    Some((r.order, id))
                }
                _ => None,
            })
            .collect();
        group.sort();
        let expected: Vec<&ProviderId> = group
            .iter()
            .map(|(_, id)| *id)
            .take(config().batch_limit)
            .collect();
        assert_eq!(
            messages.iter().collect::<Vec<_>>(),
            expected,
            "batch-by-residual\n{:#?}",
            self.log
        );
        let oldest = self.rows.values().min_by_key(|r| r.order).unwrap();
        let MessageRef::Remote(oldest) = &oldest.target else {
            unreachable!()
        };
        assert!(messages.contains(oldest), "oldest-first\n{:#?}", self.log);
    }

    fn settle(&mut self, command: &Command, class: Class, round: u64) {
        let (tier, outcome) = class.outcome(command);
        let out = settle(
            &self.input(),
            &config(),
            command,
            &outcome,
            tier,
            Version(1000 + round),
            secs(round * 1000),
        );
        self.log.push(Logged::Settle(class, Box::new(out.clone())));
        let before: Vec<_> = MESSAGES.iter().map(|m| self.view(&pid(m))).collect();
        self.apply_base(&out.base);
        self.apply_rows(&out.writes);
        let given_up = out.writes.iter().any(|w| {
            matches!(
                w,
                PatchWrite::Delete(_, Retirement::Rejected | Retirement::Exhausted)
            )
        });
        if !given_up {
            let after: Vec<_> = MESSAGES.iter().map(|m| self.view(&pid(m))).collect();
            assert_eq!(
                before, after,
                "no-flicker: settle {class:?} changed the view\n{:#?}",
                self.log
            );
        }
        self.check("settle");
    }
}

#[derive(Clone, Copy, Debug)]
enum Class {
    AppliedVersioned,
    AppliedLinearizable,
    NotApplied,
    Rejected,
    Unknown,
    /// The first message applied, the rest unknown.
    Split,
}

const CLASSES: [Class; 6] = [
    Class::AppliedVersioned,
    Class::AppliedLinearizable,
    Class::NotApplied,
    Class::Rejected,
    Class::Unknown,
    Class::Split,
];

impl Class {
    /// Whether the rounds after the first settle repeat this class. The other
    /// classes are checked for the one settle only: they differ from these
    /// only in what that settle does, and the rounds after it are the same.
    fn repeats(self) -> bool {
        matches!(
            self,
            Self::AppliedVersioned | Self::NotApplied | Self::Unknown
        )
    }

    fn outcome(self, command: &Command) -> (Tier, Outcome) {
        let (Command::Change { messages, .. } | Command::Destroy { messages }) = command else {
            unreachable!()
        };
        let item = |i: usize| match self {
            Self::AppliedVersioned => ItemOutcome::Applied {
                version: Some(Version(7)),
            },
            Self::AppliedLinearizable => ItemOutcome::Applied { version: None },
            Self::NotApplied => ItemOutcome::NotApplied(Reason("n".into())),
            Self::Rejected => ItemOutcome::Rejected(Reason("r".into())),
            Self::Unknown => ItemOutcome::Unknown,
            Self::Split if i == 0 => ItemOutcome::Applied {
                version: Some(Version(7)),
            },
            Self::Split => ItemOutcome::Unknown,
        };
        let tier = match self {
            Self::AppliedLinearizable => Tier::Linearizable,
            _ => Tier::Versioned,
        };
        (
            tier,
            Outcome::Items(
                messages
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (m.clone(), item(i)))
                    .collect(),
            ),
        )
    }
}

fn alphabet() -> Vec<UserChange> {
    let deltas = [
        add(&["a"], &[]),
        remove(&["a"], &[]),
        // a move: add `b`, remove `a`
        Delta::new(state(&["b"], &[]), state(&["a"], &[])).unwrap(),
    ];
    let targets = [vec![rem("m1")], vec![rem("m2")], vec![rem("m1"), rem("m2")]];
    let mut out = Vec::new();
    for t in &targets {
        out.extend(deltas.iter().map(|d| UserChange::Change {
            targets: t.clone(),
            delta: d.clone(),
        }));
        out.push(UserChange::Destroy { targets: t.clone() });
    }
    out
}

fn base_states() -> Vec<MessageState> {
    vec![
        state(&[], &[]),
        state(&["a"], &[]),
        state(&["a", "b"], &["k"]),
    ]
}

fn sequences(alphabet: &[UserChange]) -> Vec<Vec<&UserChange>> {
    let mut all: Vec<Vec<&UserChange>> = vec![vec![]];
    let mut frontier: Vec<Vec<&UserChange>> = vec![vec![]];
    for _ in 0..3 {
        frontier = frontier
            .iter()
            .flat_map(|seq| {
                alphabet
                    .iter()
                    .map(move |c| seq.iter().copied().chain([c]).collect())
            })
            .collect();
        all.extend(frontier.iter().cloned());
    }
    all
}

/// Rounds of claim and settle, `class` every time, until nothing is left to do.
fn run_to_the_end(mut world: World, class: Class, from_round: u64) {
    for round in from_round..from_round + 12 {
        let Some(command) = world.claim(round * 1000) else {
            return;
        };
        world.settle(&command, class, round);
    }
    panic!(
        "finite-retry: still planning after 12 rounds of {class:?}\n{:#?}",
        world.log
    );
}

#[test]
fn the_small_universe() {
    let alphabet = alphabet();
    let sequences = sequences(&alphabet);
    let bases = base_states();
    let mut claims = 0u64;
    for b1 in &bases {
        for b2 in &bases {
            let base = [b1.clone(), b2.clone()];
            for seq in &sequences {
                // The last change lands before the claim, or while it is in flight.
                for in_flight in [false, true] {
                    if in_flight && seq.is_empty() {
                        continue;
                    }
                    let split = seq.len() - usize::from(in_flight);
                    let mut world = World::new(&base);
                    for change in &seq[..split] {
                        world.user(change);
                        world.check("user change");
                    }
                    let Some(command) = world.claim(1000) else {
                        for change in &seq[split..] {
                            world.user(change);
                            world.check("user change");
                        }
                        continue;
                    };
                    claims += 1;
                    for class in CLASSES {
                        let mut next = world.clone();
                        for change in &seq[split..] {
                            next.user(change);
                            next.check("user change");
                        }
                        next.settle(&command, class, 1);
                        if class.repeats() {
                            run_to_the_end(next, class, 2);
                        }
                    }
                }
            }
        }
    }
    assert_eq!(claims, 31_355, "the enumeration changed size");
}
