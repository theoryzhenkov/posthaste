//! Kernel tests. `World` drives a kernel through `step` with explicit clock
//! stamps; the submodules pin the L2-authored-mail tables row by row.

mod copy_op;
mod model;
mod observe;
mod reconcile;
mod rejection;
mod scenarios;
mod send_table;
mod settling;

use std::borrow::ToOwned;
use std::collections::BTreeSet;
use std::string::String;
use std::vec::Vec;

use posthaste_vocab::{Keyword, LocalId, MailboxRole, MessageIdHeader, ProviderId, Timestamp};

use crate::*;

pub(crate) fn lid(value: &str) -> LocalId {
    LocalId::test(value)
}

pub(crate) fn pid(value: &str) -> ProviderId {
    ProviderId::test(value)
}

pub(crate) fn body(value: &str) -> Body {
    Body(value.into())
}

pub(crate) fn rev(value: u32) -> Rev {
    Rev::new(value).unwrap()
}

/// The one entity most tests use.
pub(crate) fn m() -> LocalId {
    lid("m")
}

pub(crate) fn msg_id(local: &str) -> String {
    MessageIdHeader::from_local(&lid(local)).as_str().into()
}

/// A kernel, a config, and a clock the test moves by hand.
pub(crate) struct World {
    pub kernel: Kernel,
    pub config: Config,
    pub now_ms: u64,
    /// Effects of the most recent accepted step.
    pub effects: Vec<Effect>,
    /// Retirements of the most recent accepted step.
    pub retired: Vec<Retired>,
}

impl World {
    pub fn new() -> Self {
        Self {
            kernel: Kernel::new(),
            config: Config {
                undo_window_ms: 10_000,
                send_attempt_cap: 3,
                copy_attempt_cap: 3,
                backoff_base_ms: 1_000,
                backoff_max_ms: 8_000,
                settle_ms: 5_000,
            },
            now_ms: 1_000,
            effects: Vec::new(),
            retired: Vec::new(),
        }
    }

    pub fn clocks(&self) -> Clocks {
        Clocks {
            mono: Instant::from_millis(self.now_ms),
            wall: Timestamp::from_unix_timestamp(1_800_000_000 + (self.now_ms / 1_000) as i64)
                .unwrap(),
        }
    }

    pub fn wall_in_secs(&self, secs: i64) -> Timestamp {
        Timestamp::from_unix_timestamp(1_800_000_000 + (self.now_ms / 1_000) as i64 + secs).unwrap()
    }

    pub fn try_step(&mut self, event: Event) -> Result<(), Rejected> {
        let step = self.kernel.step(self.clocks(), &self.config, event)?;
        self.kernel = step.kernel;
        self.effects = step.effects;
        self.retired = step.retired;
        assert_eq!(step.base, BaseDiff::default());
        Ok(())
    }

    pub fn step(&mut self, event: Event) {
        self.try_step(event.clone())
            .unwrap_or_else(|rejected| panic!("{event:?} was rejected: {rejected}"));
    }

    pub fn user(&mut self, command: Command) {
        self.step(Event::User(command));
    }

    pub fn answer(&mut self, call: CallId, outcome: ProviderOutcome) {
        self.step(Event::Provider(call, outcome));
    }

    pub fn remote(&mut self, delta: RemoteDelta) {
        self.step(Event::Remote(delta));
    }

    /// Moves the clock to `ms` and ticks.
    pub fn tick_at(&mut self, ms: u64) {
        self.now_ms = ms;
        self.step(Event::Tick);
    }

    pub fn restart_at(&mut self, ms: u64) {
        self.now_ms = ms;
        self.step(Event::Restarted);
    }

    pub fn entity(&self) -> &Authored {
        self.kernel.authored(&m()).expect("entity m is live")
    }

    pub fn send(&self) -> &Send {
        &self.entity().send
    }

    pub fn op(&self) -> &CopyOp {
        &self.entity().copies.op
    }

    pub fn observations(&self) -> Observations {
        self.entity().copies.observations
    }

    /// What the kernel last observed of a copy, `Gone` included.
    pub fn observed(&self, id: &str) -> Option<CopyState> {
        self.entity()
            .copies
            .objects
            .get(&pid(id))
            .map(|held| held.value)
    }

    /// The draft copies the kernel has observed, by id and rev.
    pub fn drafts(&self) -> Vec<(String, Option<u32>)> {
        self.entity()
            .copies
            .objects
            .iter()
            .filter_map(|(id, held)| match held.value {
                CopyState::Draft(held) => Some((id.as_str().to_owned(), held.map(Rev::get))),
                CopyState::Sent | CopyState::Gone => None,
            })
            .collect()
    }

    /// `settle_at` of an unsettled scope.
    pub fn settle_at(&self) -> Instant {
        match self.observations() {
            Observations::Unsettled { settle_at, .. } => settle_at,
            Observations::Current => panic!("observations are Current"),
        }
    }

    /// The clock reading a cycle must start at to settle the scope.
    pub fn at_settle(&mut self) {
        self.now_ms = self.settle_at().as_millis();
    }

    /// The single `Execute` of the last step.
    pub fn only_execute(&self) -> (CallId, ProviderCommand) {
        let mut executes = self.executes();
        assert_eq!(executes.len(), 1, "effects: {:?}", self.effects);
        executes.remove(0)
    }

    pub fn executes(&self) -> Vec<(CallId, ProviderCommand)> {
        self.effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Execute(call, command) => Some((*call, command.clone())),
                Effect::Notify(_) => None,
            })
            .collect()
    }

    pub fn notices(&self) -> Vec<Notice> {
        self.effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Notify(notice) => Some(notice.clone()),
                Effect::Execute(..) => None,
            })
            .collect()
    }

    /// The call a `Dispatching` send waits on.
    pub fn send_call(&self) -> CallId {
        match self.send() {
            Send::Dispatching { call, .. } => *call,
            other => panic!("not dispatching: {other:?}"),
        }
    }

    /// The call an `InFlight` copy op waits on.
    pub fn copy_call(&self) -> CallId {
        match self.op() {
            CopyOp::InFlight { call, .. } => *call,
            other => panic!("copy op not in flight: {other:?}"),
        }
    }

    // --- shortcuts ---------------------------------------------------------

    pub fn compose(&mut self) {
        self.user(Command::Compose {
            id: m(),
            body: body("hello"),
        });
    }

    /// Answers the in-flight copy command with its natural success.
    pub fn copy_done(&mut self) {
        let (command, call) = match self.op() {
            CopyOp::InFlight { command, call, .. } => (command.clone(), *call),
            other => panic!("copy op not in flight: {other:?}"),
        };
        let readback = match command {
            CopyCommand::SaveDraft { rev } => Readback {
                present: vec![draft_row(&format!("d{}", rev.get()), "m", rev.get())],
                removed: vec![],
            },
            CopyCommand::DestroyCopy(id) => Readback {
                present: vec![],
                removed: vec![id],
            },
            CopyCommand::FileSent => Readback {
                present: vec![sent_row("s1", "m")],
                removed: vec![],
            },
        };
        self.answer(call, ProviderOutcome::Copy(CopyOutcome::Done { readback }));
    }

    pub fn copy_outcome(&mut self, outcome: CopyOutcome) {
        let call = self.copy_call();
        self.answer(call, ProviderOutcome::Copy(outcome));
    }

    pub fn send_outcome(&mut self, outcome: SendOutcome) {
        let call = self.send_call();
        self.answer(call, ProviderOutcome::Send(outcome));
    }

    /// Composing, its first save landed as `d1`, op `Idle`.
    pub fn composed() -> Self {
        let mut world = Self::new();
        world.compose();
        world.copy_done();
        assert_eq!(world.send(), &Send::Composing);
        assert_eq!(world.op(), &CopyOp::Idle);
        assert_eq!(world.observations(), Observations::Current);
        world
    }

    /// A cycle that starts `settle_ms` from now, so it settles a scope that
    /// became unsettled now.
    pub fn settling_cycle(&mut self, rows: Vec<RemoteMessage>) {
        self.now_ms += self.config.settle_ms;
        self.cycle(rows);
    }

    /// One whole cycle that delivers `delta`. `effects` and `retired` hold
    /// what its steps produced together.
    pub fn cycle_delta(&mut self, delta: RemoteDelta) {
        self.cycle_of(Some(delta));
    }

    pub fn cycle(&mut self, rows: Vec<RemoteMessage>) {
        self.cycle_of((!rows.is_empty()).then(|| changes(rows, Vec::new())));
    }

    fn cycle_of(&mut self, delta: Option<RemoteDelta>) {
        let mut effects = Vec::new();
        let mut retired = Vec::new();
        let steps = [
            Some(RemoteDelta::CycleStarted),
            delta,
            Some(RemoteDelta::CycleCompleted),
        ];
        for delta in steps.into_iter().flatten() {
            self.remote(delta);
            effects.append(&mut self.effects);
            retired.append(&mut self.retired);
        }
        self.effects = effects;
        self.retired = retired;
    }
}

pub(crate) fn changes(upserts: Vec<RemoteMessage>, removed: Vec<ProviderId>) -> RemoteDelta {
    RemoteDelta::Changes {
        scope: Scope::Account,
        upserts,
        removed,
        next: Checkpoint::default(),
    }
}

/// A draft copy of `local` at `at_rev`, in Drafts with `$draft` and headers.
pub(crate) fn draft_row(id: &str, local: &str, at_rev: u32) -> RemoteMessage {
    RemoteMessage {
        id: pid(id),
        message_id: Some(msg_id(local)),
        authored_local_id: Some(lid(local)),
        authored_rev: Some(rev(at_rev)),
        keywords: BTreeSet::from([Keyword::DRAFT]),
        roles: BTreeSet::from([MailboxRole::Drafts]),
    }
}

/// A Sent copy of `local`.
pub(crate) fn sent_row(id: &str, local: &str) -> RemoteMessage {
    RemoteMessage {
        id: pid(id),
        message_id: Some(msg_id(local)),
        authored_local_id: None,
        authored_rev: None,
        keywords: BTreeSet::from([Keyword::SEEN]),
        roles: BTreeSet::from([MailboxRole::Sent]),
    }
}

pub(crate) fn readback(present: Vec<RemoteMessage>, removed: Vec<ProviderId>) -> Readback {
    Readback { present, removed }
}

/// An accepted send whose readback lists nothing.
pub(crate) fn send_ok(filing: SendFiling) -> SendOutcome {
    SendOutcome::Accepted {
        filing,
        readback: Readback::default(),
    }
}

pub(crate) fn not_dispatched() -> SendOutcome {
    SendOutcome::NotDispatched {
        reason: Transient("busy".into()),
        readback: Readback::default(),
    }
}

pub(crate) fn send_rejected() -> SendOutcome {
    SendOutcome::Rejected {
        reason: rejected_reason(),
        readback: Readback::default(),
    }
}

pub(crate) fn send_unknown() -> SendOutcome {
    SendOutcome::Unknown {
        cause: Uncertainty::Reported("timeout".into()),
    }
}

pub(crate) fn copy_unknown() -> CopyOutcome {
    CopyOutcome::Unknown {
        cause: Uncertainty::Reported("timeout".into()),
    }
}

pub(crate) fn rejected_reason() -> RejectReason {
    RejectReason("no".into())
}

pub(crate) fn copy_rejected() -> CopyOutcome {
    CopyOutcome::Rejected {
        reason: rejected_reason(),
    }
}

pub(crate) fn not_applied() -> CopyOutcome {
    CopyOutcome::NotApplied {
        reason: Transient("busy".into()),
    }
}
