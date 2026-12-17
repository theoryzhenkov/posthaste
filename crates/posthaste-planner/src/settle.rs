use posthaste_algebra::{apply, Delta, Version, WriteThrough};
use posthaste_port::{Command, ItemOutcome, Notice, Outcome, Reason, Tier};
use posthaste_vocab::{Instant, MessageRef, ProviderId};

use crate::patch::residual_of;
use crate::{Config, Input, PatchRow, PatchWrite, Retirement};

/// A known change to base, merged by the store with `join` in the settle
/// transaction.
///
/// @spec docs/kernel/L2-planner#5-settling
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BaseWrite {
    Through(WriteThrough),
    Gone { id: ProviderId, version: Version },
}

/// What the settle transaction records for the patch plane.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settled {
    pub writes: Vec<PatchWrite>,
    pub base: Vec<BaseWrite>,
    pub notices: Vec<Notice>,
    /// An unknown outcome: the driver wants a pull before the next claim.
    pub pull_wanted: bool,
}

/// What the claimed command asked for, per message.
enum Sent<'a> {
    Change(&'a Delta),
    Destroy,
}

struct Ctx<'a> {
    input: &'a Input,
    config: &'a Config,
    sent: Sent<'a>,
    tier: Tier,
    arrival: Version,
    now: Instant,
}

/// Settles a claimed `Change` or `Destroy`: the §5 table, item by item. A
/// message the outcome does not answer, or an outcome of the wrong kind, counts
/// as `Unknown`. In the versioned tier an `Applied` without a version is an
/// adapter bug and also counts as `Unknown`; in the linearizable tier the
/// write-through takes `arrival`. Other commands settle nothing here.
///
/// @spec docs/kernel/L2-planner#5-settling
pub fn settle(
    input: &Input,
    config: &Config,
    command: &Command,
    outcome: &Outcome,
    tier: Tier,
    arrival: Version,
    now: Instant,
) -> Settled {
    let (messages, sent) = match command {
        Command::Change { messages, delta } => (messages, Sent::Change(delta)),
        Command::Destroy { messages } => (messages, Sent::Destroy),
        _ => return Settled::default(),
    };
    let ctx = Ctx {
        input,
        config,
        sent,
        tier,
        arrival,
        now,
    };
    let mut out = Settled::default();
    for id in messages {
        ctx.item(&mut out, id, &item_outcome(outcome, id));
    }
    out
}

fn item_outcome(outcome: &Outcome, id: &ProviderId) -> ItemOutcome {
    match outcome {
        Outcome::Items(items) => items
            .iter()
            .find(|(item, _)| item == id)
            .map_or(ItemOutcome::Unknown, |(_, item)| item.clone()),
        _ => ItemOutcome::Unknown,
    }
}

impl Ctx<'_> {
    fn item(&self, out: &mut Settled, id: &ProviderId, item: &ItemOutcome) {
        let target = MessageRef::Remote(id.clone());
        let row = self.input.rows.get(&target);
        if let ItemOutcome::Applied { version } = item {
            if let Some(version) = self.write_version(*version) {
                return self.applied(out, id, row, version);
            }
        }
        // A refusal, an unknown outcome, or an `Applied` without the version
        // its tier requires (an adapter bug, so unknown). Only a refusal proves
        // the server did not change (promise A3), so only a refusal may retire
        // an already-satisfied row against base.
        match item {
            ItemOutcome::NotApplied(_) => {
                let row = row.filter(|row| !Self::retire_if_shown(self.input, out, id, row));
                self.not_applied(out, row);
            }
            ItemOutcome::Rejected(reason) => {
                let row = row.filter(|row| !Self::retire_if_shown(self.input, out, id, row));
                Self::rejected(out, row, reason);
            }
            ItemOutcome::Applied { .. } | ItemOutcome::Unknown => self.unknown(out, row),
        }
    }

    /// A row base already satisfies (the user undid its change while the
    /// command was in flight) leaves as `Satisfied` on refusal, provided base
    /// is not lagging an earlier unknown outcome, so a refusal never counts
    /// against, or warns about, a change nobody wants.
    fn retire_if_shown(input: &Input, out: &mut Settled, id: &ProviderId, row: &PatchRow) -> bool {
        if row.unconfirmed {
            return false;
        }
        let shown = input
            .messages
            .get(id)
            .is_some_and(|state| residual_of(Some(state), &row.patch).is_none());
        if shown {
            out.writes.push(PatchWrite::retire(
                row.target.clone(),
                Retirement::Satisfied,
            ));
        }
        shown
    }

    /// The version a known change enters base at; `None` is an adapter bug.
    fn write_version(&self, reported: Option<Version>) -> Option<Version> {
        match self.tier {
            Tier::Versioned => reported,
            Tier::Linearizable => Some(self.arrival),
        }
    }

    fn applied(
        &self,
        out: &mut Settled,
        id: &ProviderId,
        row: Option<&PatchRow>,
        version: Version,
    ) {
        out.base.push(match self.sent {
            Sent::Change(delta) => BaseWrite::Through(WriteThrough {
                id: id.clone(),
                delta: delta.clone(),
                version,
            }),
            Sent::Destroy => BaseWrite::Gone {
                id: id.clone(),
                version,
            },
        });
        if let Some(row) = row {
            if self.shown_after(id, row) {
                out.writes
                    .push(PatchWrite::retire(row.target.clone(), Retirement::Applied));
            } else if row.unconfirmed {
                out.writes.push(PatchWrite::Upsert(PatchRow {
                    unconfirmed: false,
                    ..row.clone()
                }));
            }
        }
    }

    /// Whether base, once the sent change is written through, shows all of
    /// `row`. A row the user changed again while the command ran stays.
    fn shown_after(&self, id: &ProviderId, row: &PatchRow) -> bool {
        match self.sent {
            Sent::Destroy => true,
            Sent::Change(delta) => {
                self.input.messages.get(id).is_some_and(|state| {
                    residual_of(Some(&apply(state, delta)), &row.patch).is_none()
                })
            }
        }
    }

    fn not_applied(&self, out: &mut Settled, row: Option<&PatchRow>) {
        let Some(row) = row else { return };
        match self.config.next_attempt(row.attempts) {
            Some(attempts) => out.writes.push(PatchWrite::Upsert(PatchRow {
                attempts,
                not_before: Some(self.config.retry_at(attempts, self.now)),
                ..row.clone()
            })),
            None => Self::exhausted(out, row),
        }
    }

    fn unknown(&self, out: &mut Settled, row: Option<&PatchRow>) {
        out.pull_wanted = true;
        let Some(row) = row else { return };
        match self.config.next_attempt(row.attempts) {
            Some(attempts) => out.writes.push(PatchWrite::Upsert(PatchRow {
                attempts,
                unconfirmed: true,
                ..row.clone()
            })),
            None => Self::exhausted(out, row),
        }
    }

    fn rejected(out: &mut Settled, row: Option<&PatchRow>, reason: &Reason) {
        let Some(row) = row else { return };
        out.writes
            .push(PatchWrite::retire(row.target.clone(), Retirement::Rejected));
        out.notices.push(Notice::ChangeRejected {
            target: row.target.clone(),
            reason: reason.clone(),
        });
    }

    fn exhausted(out: &mut Settled, row: &PatchRow) {
        out.writes.push(PatchWrite::retire(
            row.target.clone(),
            Retirement::Exhausted,
        ));
        out.notices.push(Notice::ChangeExhausted {
            target: row.target.clone(),
        });
    }
}
