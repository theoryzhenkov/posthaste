use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{compose_patch, residual, Delta, MessageState, Patch};
use posthaste_vocab::{Instant, LocalId, MailboxId, MessageRef, ProviderId};

/// The net change the user wants for one message and the provider does not
/// yet show. At most one row per message.
///
/// @spec docs/kernel/L2-planner#1-the-patch-plane
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatchRow {
    /// `Remote`, or `Authored` for a delivered message awaiting its Sent copy.
    pub target: MessageRef,
    pub patch: Patch,
    pub attempts: u32,
    pub not_before: Option<Instant>,
    /// When the user last changed it; the oldest is planned first.
    pub order: u64,
    /// An earlier command for this row had an `Unknown` outcome: base may lag
    /// the server, so the row plans its whole `patch` and does not retire as
    /// `Satisfied` until an `Applied` outcome settles it.
    pub unconfirmed: bool,
}

/// Every way a row leaves the patch plane.
///
/// @spec docs/kernel/L2-planner#5-settling
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Retirement {
    Applied,
    Satisfied,
    Obsolete,
    Rejected,
    Exhausted,
    /// An authored message retired and its row moved to its Sent copy.
    Rekeyed,
}

/// A change to the patch plane, for the store's one writer to apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PatchWrite {
    Upsert(PatchRow),
    Delete(MessageRef, Retirement),
}

/// The rows a planner function needs, loaded by the store.
///
/// `messages` holds the present base state of at least every message named by
/// the rows or targets of the call; a message missing from it is gone.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Input {
    pub messages: BTreeMap<ProviderId, MessageState>,
    /// Authored messages that are `Delivered` and have no Sent copy in base yet.
    pub delivered: BTreeSet<LocalId>,
    /// Mailboxes base shows.
    pub mailboxes: BTreeSet<MailboxId>,
    /// Mailboxes with a pending delete request.
    pub deleting: BTreeSet<MailboxId>,
    pub rows: BTreeMap<MessageRef, PatchRow>,
}

/// What a row still asks of the provider, never empty.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Residual {
    Change(Delta),
    Destroy,
}

/// The part of `patch` that `base` does not already show; `None` is `∅`. With
/// no base state (an authored target) the whole delta remains.
pub(crate) fn residual_of(base: Option<&MessageState>, patch: &Patch) -> Option<Residual> {
    match patch {
        Patch::Destroy => Some(Residual::Destroy),
        Patch::Change(delta) => {
            let rest = base.map_or_else(|| delta.clone(), |state| residual(state, delta));
            (!rest.is_empty()).then_some(Residual::Change(rest))
        }
    }
}

impl PatchWrite {
    /// The one way a row leaves.
    pub(crate) fn retire(target: MessageRef, why: Retirement) -> Self {
        Self::Delete(target, why)
    }
}

/// What the user asks of existing mail.
///
/// @spec docs/kernel/L2-planner#2-user-changes
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UserChange {
    Change {
        targets: Vec<MessageRef>,
        delta: Delta,
    },
    Destroy {
        targets: Vec<MessageRef>,
    },
}

impl UserChange {
    fn targets(&self) -> &[MessageRef] {
        match self {
            Self::Change { targets, .. } | Self::Destroy { targets } => targets,
        }
    }

    fn patch(&self) -> Patch {
        match self {
            Self::Change { delta, .. } => Patch::Change(delta.clone()),
            Self::Destroy { .. } => Patch::Destroy,
        }
    }
}

/// Why a user change was refused. A refused change changes nothing.
///
/// @spec docs/kernel/L2-planner#2-user-changes
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Rejection {
    NoTargets,
    /// Not in base, or not a delivered authored message awaiting its copy.
    InvisibleTarget(MessageRef),
    /// The target already has a `Destroy` patch.
    TargetDestroyed(MessageRef),
    /// The delta adds a mailbox base does not show.
    MailboxAbsent(MailboxId),
    /// The delta adds a mailbox with a pending delete.
    MailboxDeleting(MailboxId),
}

/// Validates and composes one user change. It never retires a row, even one
/// base already shows: only `poll` and `settle`, where base and the in-flight
/// command are both settled, retire. `order` is the store's next sequence
/// number.
///
/// @spec docs/kernel/L2-planner#2-user-changes
pub fn apply_user(
    input: &Input,
    change: &UserChange,
    order: u64,
) -> Result<Vec<PatchWrite>, Rejection> {
    validate(input, change)?;
    let incoming = change.patch();
    let targets: BTreeSet<&MessageRef> = change.targets().iter().collect();
    Ok(targets
        .into_iter()
        .map(|target| compose_row(input, target, &incoming, order))
        .collect())
}

fn validate(input: &Input, change: &UserChange) -> Result<(), Rejection> {
    if change.targets().is_empty() {
        return Err(Rejection::NoTargets);
    }
    for target in change.targets() {
        check_target(input, target)?;
    }
    match change {
        UserChange::Change { delta, .. } => check_mailboxes(input, delta),
        UserChange::Destroy { .. } => Ok(()),
    }
}

fn check_target(input: &Input, target: &MessageRef) -> Result<(), Rejection> {
    let visible = match target {
        MessageRef::Remote(id) => input.messages.contains_key(id),
        MessageRef::Authored(local) => input.delivered.contains(local),
    };
    if !visible {
        return Err(Rejection::InvisibleTarget(target.clone()));
    }
    match input.rows.get(target) {
        Some(PatchRow {
            patch: Patch::Destroy,
            ..
        }) => Err(Rejection::TargetDestroyed(target.clone())),
        _ => Ok(()),
    }
}

fn check_mailboxes(input: &Input, delta: &Delta) -> Result<(), Rejection> {
    for id in &delta.add().mailboxes {
        if !input.mailboxes.contains(id) {
            return Err(Rejection::MailboxAbsent(id.clone()));
        }
        if input.deleting.contains(id) {
            return Err(Rejection::MailboxDeleting(id.clone()));
        }
    }
    Ok(())
}

fn compose_row(input: &Input, target: &MessageRef, incoming: &Patch, order: u64) -> PatchWrite {
    let existing = input.rows.get(target);
    let patch = existing.map_or_else(
        || incoming.clone(),
        |row| compose_patch(&row.patch, incoming),
    );
    PatchWrite::Upsert(PatchRow {
        target: target.clone(),
        patch,
        attempts: 0,
        not_before: None,
        order,
        unconfirmed: existing.is_some_and(|row| row.unconfirmed),
    })
}

/// Moves the row of a retired authored message to its Sent copy, composing it
/// with the copy's own row in `order` if there is one.
///
/// @spec docs/kernel/L2-authored-mail#5-retirement
pub fn rekey(
    authored: Option<&PatchRow>,
    copy: &ProviderId,
    copy_row: Option<&PatchRow>,
) -> Vec<PatchWrite> {
    let Some(authored) = authored else {
        return Vec::new();
    };
    let target = MessageRef::Remote(copy.clone());
    let moved = match copy_row {
        None => PatchRow {
            target,
            ..authored.clone()
        },
        Some(other) => {
            let (first, second) = if authored.order <= other.order {
                (authored, other)
            } else {
                (other, authored)
            };
            PatchRow {
                target,
                patch: compose_patch(&first.patch, &second.patch),
                attempts: 0,
                not_before: None,
                order: second.order,
                unconfirmed: authored.unconfirmed || other.unconfirmed,
            }
        }
    };
    vec![
        PatchWrite::retire(authored.target.clone(), Retirement::Rekeyed),
        PatchWrite::Upsert(moved),
    ]
}

/// A monotonic reading from before a restart means nothing after it: clears
/// every row's `not_before`.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub fn restart(input: &Input) -> Vec<PatchWrite> {
    input
        .rows
        .values()
        .filter(|row| row.not_before.is_some())
        .map(|row| {
            PatchWrite::Upsert(PatchRow {
                not_before: None,
                ..row.clone()
            })
        })
        .collect()
}
