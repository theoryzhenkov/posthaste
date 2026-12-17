use posthaste_port::Command;
use posthaste_vocab::{Instant, MessageRef};

use crate::patch::{residual_of, Residual};
use crate::{Config, Input, PatchRow, Retirement};

/// What the claim transaction learns from the patch plane.
///
/// @spec docs/kernel/L2-planner#4-planning
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub retire: Vec<(MessageRef, Retirement)>,
    pub command: Option<Command>,
    /// The earliest `not_before` still in the future.
    pub deadline: Option<Instant>,
}

/// A row that stays, with what it still asks of the provider.
struct Live<'a> {
    row: &'a PatchRow,
    residual: Residual,
}

/// Retires rows base already shows or no longer has, then takes the oldest
/// ready row's group: every ready row with the same residual, oldest first, up
/// to the batch limit. `Authored` rows wait for their rekey.
///
/// @spec docs/kernel/L2-planner#4-planning
pub fn poll(input: &Input, config: &Config, now: Instant) -> Plan {
    let mut retire = Vec::new();
    let mut live = Vec::new();
    for row in input.rows.values() {
        let MessageRef::Remote(id) = &row.target else {
            continue;
        };
        let Some(base) = input.messages.get(id) else {
            retire.push((row.target.clone(), Retirement::Obsolete));
            continue;
        };
        match residual_of((!row.unconfirmed).then_some(base), &row.patch) {
            None => retire.push((row.target.clone(), Retirement::Satisfied)),
            Some(residual) => live.push(Live { row, residual }),
        }
    }
    let deadline = live
        .iter()
        .filter_map(|l| l.row.not_before.filter(|at| *at > now))
        .min();
    live.retain(|l| l.row.not_before.is_none_or(|at| at <= now));
    live.sort_by(|a, b| sort_key(a.row).cmp(&sort_key(b.row)));
    Plan {
        retire,
        command: group_command(&live, config.batch_limit.max(1)),
        deadline,
    }
}

fn sort_key(row: &PatchRow) -> (u64, &MessageRef) {
    (row.order, &row.target)
}

/// The command for the oldest of `ready` (sorted oldest first) and every other
/// row with its residual, up to `limit`.
fn group_command(ready: &[Live<'_>], limit: usize) -> Option<Command> {
    let oldest = ready.first()?;
    let messages = ready
        .iter()
        .filter(|l| l.residual == oldest.residual)
        .filter_map(|l| match &l.row.target {
            MessageRef::Remote(id) => Some(id.clone()),
            MessageRef::Authored(_) => None,
        })
        .take(limit)
        .collect();
    Some(match &oldest.residual {
        Residual::Change(delta) => Command::Change {
            messages,
            delta: delta.clone(),
        },
        Residual::Destroy => Command::Destroy { messages },
    })
}
