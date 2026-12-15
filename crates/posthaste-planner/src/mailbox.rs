//! The mailbox unit: online-only mailbox management. A mailbox the server has
//! not created cannot be the target of a change, so there are no local ids; a
//! request waits here until the server answers it.
//!
//! @spec docs/kernel/L2-planner#6-the-mailbox-unit

use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{Fact, Version};
use posthaste_port::{
    Command, MailboxMeta, MailboxOutcome, MailboxRequestId, Notice, Outcome, Reason, Tier,
};
use posthaste_vocab::{Instant, MailboxId};

use crate::Config;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MailboxOp {
    Create {
        parent: Option<MailboxId>,
        name: String,
    },
    Rename {
        id: MailboxId,
        name: String,
    },
    Delete {
        id: MailboxId,
    },
}

/// One pending mailbox request. Requests run oldest first by `request`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MailboxRequest {
    pub request: MailboxRequestId,
    pub op: MailboxOp,
    pub attempts: u32,
    pub not_before: Option<Instant>,
}

impl MailboxRequest {
    fn command(&self) -> Command {
        match &self.op {
            MailboxOp::Create { parent, name } => Command::CreateMailbox {
                request: self.request,
                parent: parent.clone(),
                name: name.clone(),
            },
            MailboxOp::Rename { id, name } => Command::RenameMailbox {
                request: self.request,
                id: id.clone(),
                name: name.clone(),
            },
            MailboxOp::Delete { id } => Command::DeleteMailbox {
                request: self.request,
                id: id.clone(),
            },
        }
    }
}

/// The rows the mailbox unit needs, loaded by the store.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MailboxInput {
    /// Mailboxes base shows.
    pub mailboxes: BTreeSet<MailboxId>,
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
}

impl MailboxInput {
    /// The mailboxes with a pending delete, for the patch plane's validation.
    pub fn deleting(&self) -> BTreeSet<MailboxId> {
        self.requests
            .values()
            .filter_map(|r| match &r.op {
                MailboxOp::Delete { id } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MailboxWrite {
    Upsert(MailboxRequest),
    Delete(MailboxRequestId),
}

/// Why a mailbox request was refused. A refused request changes nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MailboxRejection {
    EmptyName,
    /// The mailbox is not in base.
    UnknownMailbox(MailboxId),
    /// The mailbox has a pending delete.
    MailboxDeleting(MailboxId),
}

/// Validates a new request against the view and adds it. `request` is the
/// store's next id.
///
/// @spec docs/kernel/L2-planner#6-the-mailbox-unit
pub fn request(
    input: &MailboxInput,
    request: MailboxRequestId,
    op: MailboxOp,
) -> Result<MailboxWrite, MailboxRejection> {
    let deleting = input.deleting();
    let usable = |id: &MailboxId| {
        if !input.mailboxes.contains(id) {
            Err(MailboxRejection::UnknownMailbox(id.clone()))
        } else if deleting.contains(id) {
            Err(MailboxRejection::MailboxDeleting(id.clone()))
        } else {
            Ok(())
        }
    };
    match &op {
        MailboxOp::Create { parent, name } => {
            non_empty(name)?;
            parent.as_ref().map_or(Ok(()), usable)?;
        }
        MailboxOp::Rename { id, name } => {
            non_empty(name)?;
            usable(id)?;
        }
        MailboxOp::Delete { id } => usable(id)?,
    }
    Ok(MailboxWrite::Upsert(MailboxRequest {
        request,
        op,
        attempts: 0,
        not_before: None,
    }))
}

fn non_empty(name: &str) -> Result<(), MailboxRejection> {
    if name.is_empty() {
        Err(MailboxRejection::EmptyName)
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MailboxPlan {
    pub command: Option<Command>,
    /// The earliest `not_before` still in the future.
    pub deadline: Option<Instant>,
}

/// The oldest ready request, as a command whose ensure check makes repeating
/// it safe.
///
/// @spec docs/kernel/L2-planner#6-the-mailbox-unit
pub fn poll(input: &MailboxInput, now: Instant) -> MailboxPlan {
    let ready = |r: &&MailboxRequest| r.not_before.is_none_or(|at| at <= now);
    MailboxPlan {
        command: input
            .requests
            .values()
            .find(ready)
            .map(MailboxRequest::command),
        deadline: input
            .requests
            .values()
            .filter_map(|r| r.not_before.filter(|at| *at > now))
            .min(),
    }
}

/// What the settle transaction records for the mailbox unit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MailboxSettled {
    pub writes: Vec<MailboxWrite>,
    /// Merged into base with `join`.
    pub base: Option<Fact<MailboxId, MailboxMeta>>,
    pub notices: Vec<Notice>,
    pub pull_wanted: bool,
}

/// Settles a claimed mailbox command. `Applied(fact)` merges the fact (at
/// `arrival` in the linearizable tier) and deletes the request; refused and
/// unknown outcomes follow the patch table. An outcome of the wrong kind
/// counts as `Unknown`.
///
/// @spec docs/kernel/L2-planner#6-the-mailbox-unit
pub fn settle(
    input: &MailboxInput,
    config: &Config,
    command: &Command,
    outcome: &Outcome,
    tier: Tier,
    arrival: Version,
    now: Instant,
) -> MailboxSettled {
    let mut out = MailboxSettled::default();
    let (Command::CreateMailbox { request, .. }
    | Command::RenameMailbox { request, .. }
    | Command::DeleteMailbox { request, .. }) = command
    else {
        return out;
    };
    let Some(req) = input.requests.get(request) else {
        return out;
    };
    match outcome {
        Outcome::Mailbox(MailboxOutcome::Applied(fact)) => {
            out.base = Some(at_version(fact, tier, arrival));
            out.writes.push(MailboxWrite::Delete(req.request));
        }
        Outcome::Mailbox(MailboxOutcome::NotApplied(_)) => not_applied(&mut out, config, req, now),
        Outcome::Mailbox(MailboxOutcome::Rejected(reason)) => rejected(&mut out, req, reason),
        _ => unknown(&mut out, config, req),
    }
    out
}

fn at_version(
    fact: &Fact<MailboxId, MailboxMeta>,
    tier: Tier,
    arrival: Version,
) -> Fact<MailboxId, MailboxMeta> {
    match (tier, fact) {
        (Tier::Versioned, _) => fact.clone(),
        (Tier::Linearizable, Fact::Present { id, value, .. }) => Fact::Present {
            id: id.clone(),
            value: value.clone(),
            version: arrival,
        },
        (Tier::Linearizable, Fact::Gone { id, .. }) => Fact::Gone {
            id: id.clone(),
            version: arrival,
        },
    }
}

fn not_applied(out: &mut MailboxSettled, config: &Config, req: &MailboxRequest, now: Instant) {
    match config.next_attempt(req.attempts) {
        Some(attempts) => out.writes.push(MailboxWrite::Upsert(MailboxRequest {
            attempts,
            not_before: Some(config.retry_at(attempts, now)),
            ..req.clone()
        })),
        None => exhausted(out, req),
    }
}

fn unknown(out: &mut MailboxSettled, config: &Config, req: &MailboxRequest) {
    out.pull_wanted = true;
    match config.next_attempt(req.attempts) {
        Some(attempts) => out.writes.push(MailboxWrite::Upsert(MailboxRequest {
            attempts,
            ..req.clone()
        })),
        None => exhausted(out, req),
    }
}

fn rejected(out: &mut MailboxSettled, req: &MailboxRequest, reason: &Reason) {
    out.writes.push(MailboxWrite::Delete(req.request));
    out.notices.push(Notice::MailboxRejected {
        request: req.request,
        reason: reason.clone(),
    });
}

fn exhausted(out: &mut MailboxSettled, req: &MailboxRequest) {
    out.writes.push(MailboxWrite::Delete(req.request));
    out.notices.push(Notice::MailboxExhausted {
        request: req.request,
    });
}

/// Clears every request's `not_before`: a monotonic reading from before a
/// restart means nothing after it.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub fn restart(input: &MailboxInput) -> Vec<MailboxWrite> {
    input
        .requests
        .values()
        .filter(|r| r.not_before.is_some())
        .map(|r| {
            MailboxWrite::Upsert(MailboxRequest {
                not_before: None,
                ..r.clone()
            })
        })
        .collect()
}
