//! The kernel value and its `step` function: one event in, the next state and
//! its effects out. After every event, a Sent copy proves delivery, each entity
//! whose copy op is `Idle` and whose observations are `Current` is reconciled,
//! and each that has converged retires.
//!
//! @spec docs/kernel/L1-kernel#2-the-step-contract

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use posthaste_vocab::{Keyword, LocalId, MailboxRole, Timestamp};

use crate::authored::{
    Authored, Body, Content, Copies, CopyOp, CopyState, Hold, Observations, Observed, Rev, Send,
};
use crate::config::Config;
use crate::copies::OpEvent;
use crate::cx::Cx;
use crate::cycles::{Cycle, Cycles};
use crate::event::{
    BaseDiff, CallId, Clocks, Command, CommandKind, Effect, Event, ProviderOutcome, Rejected,
    RemoteDelta, RemoteMessage, Retired, Retirement, Step,
};
use crate::instant::Instant;
use crate::send::{Declined, SendEvent};
use crate::seq::Clock;

/// All kernel state: the authored entities (a `BTreeMap`, so iteration and
/// effect order are deterministic), the running sync cycle, and the logical
/// clock that mints `CallId`s and stamps cycles and readbacks. Base messages live in the store, not here; `Config` is an input to
/// `step`, not state.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Kernel {
    clock: Clock,
    cycles: Cycles,
    authored: BTreeMap<LocalId, Authored>,
}

/// When the shell should next send a `Tick`: the earliest deadline on each
/// clock. A monotonic and a wall reading cannot be compared with each other,
/// so the kernel reports both.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Deadlines {
    pub mono: Option<Instant>,
    pub wall: Option<Timestamp>,
}

/// The step's mutable surroundings, shared by every entity transition.
struct Run<'a> {
    at: &'a Clocks,
    config: &'a Config,
    clock: &'a mut Clock,
    effects: &'a mut Vec<Effect>,
}

impl Run<'_> {
    fn cx<'b>(&'b mut self, id: &'b LocalId) -> Cx<'b> {
        Cx {
            id,
            at: self.at,
            config: self.config,
            clock: &mut *self.clock,
            effects: &mut *self.effects,
        }
    }
}

impl Kernel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn authored(&self, id: &LocalId) -> Option<&Authored> {
        self.authored.get(id)
    }

    pub fn entities(&self) -> impl Iterator<Item = (&LocalId, &Authored)> {
        self.authored.iter()
    }

    /// The earliest deadline on each clock; the shell ticks then. A deadline
    /// that passes while its scope is unsettled waits for `settle_at`
    /// (rule 1), so the later of the two is reported; a wall hold cannot be
    /// compared with a monotonic `settle_at`, so it reports both.
    pub fn next_deadline(&self) -> Deadlines {
        let mut out = Deadlines::default();
        let mut mono = |at: Instant| out.mono = Some(out.mono.map_or(at, |min| min.min(at)));
        let mut wall = None::<Timestamp>;
        for entity in self.authored.values() {
            let settle_at = match entity.copies.observations {
                Observations::Unsettled { settle_at, .. } => Some(settle_at),
                Observations::Current => None,
            };
            let later = |at: Instant| settle_at.map_or(at, |settle_at| at.max(settle_at));
            match &entity.send {
                Send::Held {
                    due: Hold::Monotonic(at),
                }
                | Send::Retrying { at, .. } => mono(later(*at)),
                Send::Held {
                    due: Hold::Wall(at),
                } => {
                    wall = Some(wall.map_or(*at, |min| min.min(*at)));
                    settle_at.into_iter().for_each(&mut mono);
                }
                _ => {}
            }
            if let CopyOp::Backoff { at, .. } = &entity.copies.op {
                mono(*at);
            }
        }
        out.wall = wall;
        out
    }

    /// Applies one event stamped `at`. `Err` leaves the caller holding the
    /// previous kernel. `Tick` and `Restarted` are never rejected.
    pub fn step(&self, at: Clocks, config: &Config, event: Event) -> Result<Step, Rejected> {
        let mut next = self.clone();
        let mut effects = Vec::new();
        let mut retired = Vec::new();
        {
            let Self {
                clock,
                cycles,
                authored,
            } = &mut next;
            let mut run = Run {
                at: &at,
                config,
                clock,
                effects: &mut effects,
            };
            match event {
                Event::User(command) => command_step(authored, &mut run, &mut retired, command)?,
                Event::Provider(call, outcome) => {
                    provider_step(authored, &mut run, call, &outcome)?
                }
                Event::Remote(delta) => remote_step(authored, cycles, &mut run, delta)?,
                Event::Tick => {
                    for (id, entity) in authored.iter_mut() {
                        // No row is not an error: a tick is addressed to every machine.
                        let _ = entity.send_event(SendEvent::Tick, &mut run.cx(id));
                        entity.op_event(OpEvent::Tick, &mut run.cx(id));
                    }
                }
                Event::Restarted => {
                    cycles.restarted();
                    for (id, entity) in authored.iter_mut() {
                        entity.restarted(&mut run.cx(id));
                    }
                }
            }
            for (id, entity) in authored.iter_mut() {
                copy_proves_delivery(entity, &mut run.cx(id));
                entity.issue_if_idle(&mut run.cx(id));
            }
            retire_converged(authored, &mut retired);
        }
        Ok(Step {
            kernel: next,
            effects,
            base: BaseDiff::default(),
            retired,
        })
    }
}

impl Authored {
    /// `Restarted`: every command in flight is unknown, and a settle bound
    /// taken before the crash is taken again from this stamp.
    fn restarted(&mut self, cx: &mut Cx<'_>) {
        let in_flight = matches!(self.send, Send::Dispatching { .. })
            || matches!(self.copies.op, CopyOp::InFlight { .. });
        // No row is not an error: `Restarted` is addressed to every machine.
        let _ = self.send_event(SendEvent::Restarted, cx);
        self.op_event(OpEvent::Restarted, cx);
        self.rearm_settling(in_flight, cx);
    }
}

fn command_step(
    authored: &mut BTreeMap<LocalId, Authored>,
    run: &mut Run<'_>,
    retired: &mut Vec<Retired>,
    command: Command,
) -> Result<(), Rejected> {
    match command {
        Command::Compose { id, body } => insert_new(authored, id, body, BTreeMap::new()),
        Command::AdoptDraft { id, row, body } => {
            if authored.contains_key(&id) {
                return Err(Rejected::DuplicateEntity(id));
            }
            if !is_draft_row(&row) {
                return Err(Rejected::NotADraft(row.id));
            }
            if let Some(owner) = row.authored_local_id.as_ref().filter(|owner| **owner != id) {
                return Err(Rejected::DraftOfAnother {
                    row: row.id,
                    owner: owner.clone(),
                });
            }
            let taken = authored.iter().find(|(_, entity)| {
                entity
                    .copies
                    .objects
                    .get(&row.id)
                    .is_some_and(|held| held.value != CopyState::Gone)
            });
            if let Some((owner, _)) = taken {
                return Err(Rejected::AlreadyACopy {
                    row: row.id,
                    owner: owner.clone(),
                });
            }
            // The copy's rev is the row's own, absent if it has none.
            let seen = run.clock.mint();
            let objects = BTreeMap::from([(
                row.id,
                Observed {
                    value: CopyState::Draft(row.authored_rev),
                    seen,
                },
            )]);
            insert_new(authored, id, body, objects)
        }
        Command::Edit { id, body } => {
            let entity = entity_mut(authored, &id)?;
            entity
                .send_event(SendEvent::Edit, &mut run.cx(&id))
                .map_err(|declined| declined_as(&id, CommandKind::Edit, declined))?;
            let rev = entity
                .content
                .rev
                .next()
                .ok_or_else(|| Rejected::RevExhausted(id.clone()))?;
            entity.content = Content { rev, body };
            entity.op_event(OpEvent::Unstick, &mut run.cx(&id));
            Ok(())
        }
        Command::Send { id, due } => {
            let entity = entity_mut(authored, &id)?;
            entity
                .send_event(SendEvent::Send(due), &mut run.cx(&id))
                .map_err(|declined| declined_as(&id, CommandKind::Send, declined))
        }
        Command::CancelSend { id } => {
            let entity = entity_mut(authored, &id)?;
            entity
                .send_event(SendEvent::CancelSend, &mut run.cx(&id))
                .map_err(|declined| declined_as(&id, CommandKind::CancelSend, declined))
        }
        Command::RetrySend { id } => {
            let entity = entity_mut(authored, &id)?;
            entity
                .send_event(SendEvent::RetrySend, &mut run.cx(&id))
                .map_err(|declined| declined_as(&id, CommandKind::RetrySend, declined))
        }
        Command::RetryCopy { id } => {
            let entity = entity_mut(authored, &id)?;
            if entity.op_event(OpEvent::Unstick, &mut run.cx(&id)) {
                Ok(())
            } else {
                Err(no_transition(id, CommandKind::RetryCopy))
            }
        }
        Command::Discard { id } => {
            let entity = entity_mut(authored, &id)?;
            entity
                .send_event(SendEvent::Discard, &mut run.cx(&id))
                .map_err(|declined| declined_as(&id, CommandKind::Discard, declined))
        }
        // A discarded message whose copy could not be removed leaves on dismissal.
        Command::Dismiss { id } => {
            let entity = entity_mut(authored, &id)?;
            match (&entity.send, &entity.copies.op) {
                (Send::Discarded, CopyOp::Stuck { .. }) => {
                    authored.remove(&id);
                    retired.push(Retired {
                        id,
                        reason: Retirement::Destroyed,
                    });
                    Ok(())
                }
                _ => Err(no_transition(id, CommandKind::Dismiss)),
            }
        }
    }
}

fn declined_as(id: &LocalId, command: CommandKind, declined: Declined) -> Rejected {
    match declined {
        Declined::NoRow => no_transition(id.clone(), command),
        Declined::NotBefore(at) => Rejected::NotBefore { id: id.clone(), at },
    }
}

fn insert_new(
    authored: &mut BTreeMap<LocalId, Authored>,
    id: LocalId,
    body: Body,
    objects: BTreeMap<posthaste_vocab::ProviderId, Observed<CopyState>>,
) -> Result<(), Rejected> {
    if authored.contains_key(&id) {
        return Err(Rejected::DuplicateEntity(id));
    }
    authored.insert(
        id,
        Authored {
            content: Content {
                rev: Rev::FIRST,
                body,
            },
            send: Send::Composing,
            copies: Copies {
                objects,
                op: CopyOp::Idle,
                observations: Observations::Current,
            },
        },
    );
    Ok(())
}

fn is_draft_row(row: &RemoteMessage) -> bool {
    row.keywords.contains(&Keyword::DRAFT) || row.roles.contains(&MailboxRole::Drafts)
}

fn entity_mut<'a>(
    authored: &'a mut BTreeMap<LocalId, Authored>,
    id: &LocalId,
) -> Result<&'a mut Authored, Rejected> {
    authored
        .get_mut(id)
        .ok_or_else(|| Rejected::UnknownEntity(id.clone()))
}

fn no_transition(id: LocalId, command: CommandKind) -> Rejected {
    Rejected::NoTransition { id, command }
}

/// Routes an outcome to the entity whose in-flight call it answers. The call
/// is recorded in the entity's state (`Dispatching.call`, `InFlight.call`),
/// which also records its kind. An outcome for a call that is in flight is
/// never rejected: the call is spent, and an answer that does not fit it is an
/// unknown outcome.
fn provider_step(
    authored: &mut BTreeMap<LocalId, Authored>,
    run: &mut Run<'_>,
    call: CallId,
    outcome: &ProviderOutcome,
) -> Result<(), Rejected> {
    let owner = authored
        .iter()
        .find_map(|(id, entity)| match (&entity.send, &entity.copies.op) {
            (Send::Dispatching { call: held, .. }, _) if *held == call => {
                Some((id.clone(), CallKind::Send))
            }
            (_, CopyOp::InFlight { call: held, .. }) if *held == call => {
                Some((id.clone(), CallKind::Copy))
            }
            _ => None,
        });
    let Some((id, kind)) = owner else {
        return Err(Rejected::Superseded { call });
    };
    let entity = entity_mut(authored, &id)?;
    let mut cx = run.cx(&id);
    let moved = match (kind, outcome) {
        (CallKind::Send, ProviderOutcome::Send(outcome)) => entity
            .send_event(SendEvent::Outcome(outcome), &mut cx)
            .is_ok(),
        (CallKind::Send, _) => entity.send_event(SendEvent::Misfit, &mut cx).is_ok(),
        (CallKind::Copy, ProviderOutcome::Copy(outcome)) => {
            entity.op_event(OpEvent::Outcome(outcome), &mut cx)
        }
        (CallKind::Copy, _) => entity.op_event(OpEvent::Misfit, &mut cx),
    };
    // Every outcome of an in-flight call has a row; this guards totality only.
    if moved {
        Ok(())
    } else {
        Err(Rejected::Superseded { call })
    }
}

#[derive(Clone, Copy)]
enum CallKind {
    Send,
    Copy,
}

fn remote_step(
    authored: &mut BTreeMap<LocalId, Authored>,
    cycles: &mut Cycles,
    run: &mut Run<'_>,
    delta: RemoteDelta,
) -> Result<(), Rejected> {
    match delta {
        RemoteDelta::CycleStarted => {
            let seq = run.clock.mint();
            cycles.start(Cycle {
                seq,
                started: run.at.mono,
            });
            Ok(())
        }
        RemoteDelta::CycleCompleted => {
            let done = cycles.complete()?;
            for entity in authored.values_mut() {
                entity.cycle_completed(done);
            }
            Ok(())
        }
        RemoteDelta::Changes {
            upserts, removed, ..
        } => {
            let seen = cycles.running()?.seq;
            for (id, entity) in authored.iter_mut() {
                for row in &upserts {
                    entity.observe_row(id, row, seen);
                }
                for gone in &removed {
                    entity.observe_removed(gone, seen);
                }
            }
            Ok(())
        }
        RemoteDelta::Snapshot {
            scope, page, ids, ..
        } => {
            let seen = cycles.running()?.seq;
            for (id, entity) in authored.iter_mut() {
                for row in &page {
                    entity.observe_row(id, row, seen);
                }
                if let Some(keep) = &ids {
                    entity.observe_absent(scope, keep, seen);
                }
            }
            Ok(())
        }
        RemoteDelta::Reset { .. } => Err(Rejected::Unsupported),
    }
}

/// The §3 row "a Sent copy is observed": monotonic evidence, so no `Current`
/// witness.
fn copy_proves_delivery(entity: &mut Authored, cx: &mut Cx<'_>) {
    if entity.copies.sent_copy().is_some() {
        // No row (Composing, Held, Delivered) is not an error.
        let _ = entity.send_event(SendEvent::SentCopyObserved, cx);
    }
}

/// §6: `Delivered` (with its Sent copy observed) or `Discarded`, op `Idle`,
/// `Current` observations, and nothing left to reconcile.
fn retire_converged(authored: &mut BTreeMap<LocalId, Authored>, retired: &mut Vec<Retired>) {
    let done: Vec<Retired> = authored
        .iter()
        .filter_map(|(id, entity)| {
            let observed = entity.copies.current()?;
            let reason = entity.retirement(observed)?;
            Some(Retired {
                id: id.clone(),
                reason,
            })
        })
        .collect();
    for retirement in done {
        authored.remove(&retirement.id);
        retired.push(retirement);
    }
}
