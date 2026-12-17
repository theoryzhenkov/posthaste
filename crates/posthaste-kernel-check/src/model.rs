//! The Stateright model: the real kernel transactions against an in-memory
//! store and the provider model of [`crate::provider`], with a little ghost state
//! for the properties.
//!
//! Every action is one step of one actor:
//!
//! - the user (changes, undo, destroy, compose and the send machine's events);
//! - the driver (pull, claim, execute in two halves, settle, `Unsent`, going
//!   offline and online);
//! - faults (a crash and restart, a lingering request landing late);
//! - a foreign writer on the server;
//! - time (the clock moves to the next deadline).
//!
//! Each action applies the real transaction and the store's writer to the
//! state. A user event the kernel rejects is not a transition.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use posthaste_algebra::{apply, diff, Delta, MessageState};
use posthaste_kernel::{
    claim, ingest, restart, settle, user, Config, JournalWrite, UserEvent, Writes,
};
use posthaste_planner::{PatchWrite, Retirement, UserChange};
use posthaste_port::{Command, Notice, Outcome, Promises, SendOutcome, Tier, Unsent};
use posthaste_send::{Event, When};
use posthaste_vocab::{Backoff, Clocks, Instant, MessageRef, Timestamp};
use stateright::{Model, Property};

use crate::ids::{bits, content, local, Msg, ARCH, INBOX, SEEN};
use crate::props::{self, witness};
use crate::provider::{unknown_outcome, Foreign, ListingKind, Provider, Reach};
use crate::store::{shared_initial_mailboxes, Store};

/// How many times each kind of step may still occur. A scenario's bounds are
/// the initial counts.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Counts {
    pub deltas: u8,
    pub undos: u8,
    pub destroys: u8,
    pub composes: u8,
    pub edits: u8,
    pub sends: u8,
    pub cancels: u8,
    pub retries: u8,
    pub discards: u8,
    pub crashes: u8,
    /// Requests that may be left lingering at the provider.
    pub lates: u8,
    pub foreign: u8,
    pub offlines: u8,
    pub unsents: u8,
    /// In the linearizable tier every pull takes a fresh version, so pulls must
    /// be bounded for the space to be finite.
    pub pulls: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub tier: Tier,
    pub counts: Counts,
    /// The provider may refuse permanently as well as transiently.
    pub rejections: bool,
    /// The clock stops here; a boundary of the model.
    pub max_clock: u64,
    /// Check liveness on every state (slow).
    pub liveness: bool,
    /// The messages the user and the foreign writer act on.
    pub msgs: &'static [Msg],
}

impl Bounds {
    pub const fn base(tier: Tier) -> Self {
        Self {
            tier,
            counts: Counts {
                deltas: 0,
                undos: 0,
                destroys: 0,
                composes: 0,
                edits: 0,
                sends: 0,
                cancels: 0,
                retries: 0,
                discards: 0,
                crashes: 0,
                lates: 0,
                foreign: 0,
                offlines: 0,
                unsents: 0,
                pulls: 0,
            },
            rejections: false,
            max_clock: 16,
            liveness: false,
            msgs: &Msg::MAIL,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    Archive,
    Unarchive,
    MarkSeen,
}

impl Kind {
    fn delta(self) -> Delta {
        let moved = |from, to| Delta::new(bits(to, 0), bits(from, 0)).expect("disjoint");
        match self {
            Kind::Archive => moved(INBOX, ARCH),
            Kind::Unarchive => moved(ARCH, INBOX),
            Kind::MarkSeen => Delta::adding(bits(0, SEEN)),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Delta(Msg, Kind),
    Undo,
    Destroy(Msg),
    Compose,
    Edit,
    Send(When),
    Cancel,
    Retry,
    Discard,
    Pull {
        picks: Vec<(Msg, usize)>,
        listing: ListingKind,
    },
    Claim,
    Reach(Reach),
    /// The answer returns; `known` false is an answer lost on the way.
    Answer {
        known: bool,
    },
    Settle,
    Unsent,
    Offline,
    Online,
    Crash,
    Restart,
    Land(usize),
    Foreign(Msg, Foreign),
    Advance,
}

/// The driver's loop, one step at a time.
#[derive(Clone, Debug, PartialEq)]
pub enum Driver {
    Idle,
    /// Journaled; the command has not reached the provider.
    Claimed,
    /// The provider did its part. `known` is whether the honest answer may
    /// still come back.
    Reached {
        outcome: Outcome,
        known: bool,
    },
    Answered(Result<Outcome, Unsent>),
    /// Crashed; only a restart follows.
    Down,
}

/// What the properties remember about the user's intent and the world.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ghost {
    /// The view the user last asked for, per message (`None`: destroyed).
    pub intent: BTreeMap<Msg, Option<MessageState>>,
    /// Messages a foreign writer changed, a late landing hit, or a notice named.
    pub tainted: BTreeSet<Msg>,
    /// The last user change and the view before it, for undo.
    pub last: Option<(Msg, MessageState)>,
    /// Submissions the provider accepted.
    pub submissions: u8,
    /// A send's outcome was unknown and no `RetrySend` has followed.
    pub send_unknown: bool,
    pub author: Author,
    /// The store before the last claim (only held while `Unsent` is possible).
    pub pre: Option<Pre>,
    /// Bitmask of violated safety properties (`props::bad::*`).
    pub bad: u16,
    /// Transient bitmask of witnesses triggered on this step (`props::witness::*`).
    pub seen: u16,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Author {
    #[default]
    Absent,
    /// The words the user last wrote.
    Active(posthaste_port::Content),
    Discarded,
    Retired,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pre {
    pub attempts: BTreeMap<MessageRef, u32>,
    pub send_attempt: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub store: Store,
    pub prov: Provider,
    pub driver: Driver,
    pub online: bool,
    pub now: u64,
    pub left: Counts,
    pub ghost: Ghost,
}

/// Fingerprints `State`: hashes native `Hash` fields directly, skips formatting
/// the shared constant mailbox table when untouched, and formats the remaining
/// ordered maps canonically via `Debug` (sparing the pure crates a `Hash` derive).
impl Hash for State {
    fn hash<H: Hasher>(&self, state: &mut H) {
        struct Sink<'a, H: Hasher>(&'a mut H);
        impl<H: Hasher> std::fmt::Write for Sink<'_, H> {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                self.0.write(s.as_bytes());
                Ok(())
            }
        }
        self.online.hash(state);
        self.now.hash(state);
        self.left.hash(state);
        self.store.notices.hash(state);
        self.store.order.hash(state);
        self.store.next_request.hash(state);
        self.ghost.submissions.hash(state);
        self.ghost.send_unknown.hash(state);
        self.ghost.bad.hash(state);
        self.ghost.seen.hash(state);
        self.ghost.tainted.hash(state);
        self.prov.hist.hash(state);
        self.prov.born.hash(state);
        self.prov.died.hash(state);
        self.prov.counter.hash(state);
        let default_boxes = Arc::ptr_eq(&self.store.boxes, shared_initial_mailboxes());
        default_boxes.hash(state);
        let mut sink = Sink(state);
        if !default_boxes {
            let _ = write!(sink, "{:?}", self.store.boxes);
        }
        let _ = write!(
            sink,
            "{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}",
            self.store.base,
            self.store.metas,
            self.store.patches,
            self.store.requests,
            self.store.authored,
            self.store.journal,
            self.store.checkpoint,
            self.prov.lingering,
            self.driver,
            self.ghost.intent,
            self.ghost.last,
            self.ghost.author,
            self.ghost.pre,
        );
    }
}

pub struct KernelModel {
    pub bounds: Bounds,
    pub config: Config,
}

pub fn config(tier: Tier) -> Config {
    let backoff = Backoff {
        base: Duration::from_nanos(1),
        max: Duration::from_nanos(2),
    };
    Config {
        planner: posthaste_planner::Config {
            attempt_cap: 2,
            backoff,
            batch_limit: 8,
        },
        send: posthaste_send::Config {
            undo_window: Duration::from_nanos(2),
            attempt_cap: 2,
            backoff,
        },
        tier,
    }
}

fn messages_of(command: &Command) -> Vec<Msg> {
    match command {
        Command::Change { messages, .. } | Command::Destroy { messages } => {
            messages.iter().filter_map(Msg::of).collect()
        }
        _ => Vec::new(),
    }
}

impl KernelModel {
    pub fn new(bounds: Bounds) -> Self {
        Self {
            bounds,
            config: config(bounds.tier),
        }
    }

    pub fn initial(&self) -> State {
        let prov = Provider::initial();
        let store = Store::initial();
        let intent = Msg::MAIL.into_iter().map(|m| (m, store.view(m))).collect();
        State {
            store,
            prov,
            driver: Driver::Idle,
            online: true,
            now: 0,
            left: self.bounds.counts,
            ghost: Ghost {
                intent,
                ..Ghost::default()
            },
        }
    }

    pub fn clocks(now: u64) -> Clocks {
        Clocks {
            mono: Instant::from_nanos(now),
            wall: Timestamp::from_unix_timestamp(0).expect("the epoch"),
        }
    }

    pub fn promises(&self) -> Promises {
        Promises {
            tier: self.bounds.tier,
            max_batch: 8,
        }
    }

    // ---- steps ----

    /// Applies `action` to `s`; `None` if it is not a transition.
    pub fn step(&self, s: &mut State, action: &Action) -> Option<()> {
        match action {
            Action::Delta(m, kind) => self.change(s, *m, *kind),
            Action::Undo => self.undo(s),
            Action::Destroy(m) => self.destroy(s, *m),
            Action::Compose
            | Action::Edit
            | Action::Send(_)
            | Action::Cancel
            | Action::Retry
            | Action::Discard => self.authored(s, action),
            Action::Pull { picks, listing } => self.pull(s, picks, *listing),
            Action::Claim => self.claim(s),
            Action::Reach(reach) => self.reach(s, *reach),
            Action::Answer { known } => self.answer(s, *known),
            Action::Settle => self.settle(s),
            Action::Unsent => self.unsent(s),
            Action::Offline | Action::Online => {
                Self::connectivity(s, matches!(action, Action::Online))
            }
            Action::Crash => Self::crash(s),
            Action::Restart => self.restart(s),
            Action::Land(index) => self.land(s, *index),
            Action::Foreign(m, what) => Self::foreign(s, *m, *what),
            Action::Advance => self.advance(s),
        }
    }

    fn event(&self, s: &State, event: UserEvent) -> Option<Writes> {
        let input = s.store.user_input(&event);
        user(&input, event, &self.config, &Self::clocks(s.now)).ok()
    }

    /// Applies a transaction's writes and records what the ghost learns from
    /// its notices.
    fn commit(s: &mut State, writes: Writes) {
        for notice in &writes.notices {
            if let Some(m) = noticed(notice) {
                s.ghost.tainted.insert(m);
            }
        }
        for write in &writes.patches {
            let PatchWrite::Delete(_, why) = write else {
                continue;
            };
            s.ghost.seen |= match why {
                Retirement::Applied => witness::RETIRED_APPLIED,
                Retirement::Satisfied => witness::RETIRED_SATISFIED,
                Retirement::Exhausted => witness::RETIRED_EXHAUSTED,
                _ => continue,
            };
        }
        s.store.apply(writes);
        if s.store.patches.is_empty() {
            s.store.order = 1;
        }
    }

    fn user_change(&self, s: &mut State, change: UserChange) -> Option<()> {
        let touched = match &change {
            UserChange::Change { targets, .. } | UserChange::Destroy { targets } => targets.clone(),
        };
        let writes = self.event(s, UserEvent::Change(change))?;
        Self::commit(s, writes);
        // A new user decision starts a row's attempts afresh, so a claim made
        // before it no longer says what the count should be.
        if let Some(pre) = &mut s.ghost.pre {
            for target in &touched {
                pre.attempts.remove(target);
            }
        }
        if self.bounds.msgs.len() > 1 {
            s.store.order += 1;
        }
        Some(())
    }

    fn change(&self, s: &mut State, m: Msg, kind: Kind) -> Option<()> {
        take(&mut s.left.deltas)?;
        let before = s.store.view(m)?;
        let delta = kind.delta();
        let target = MessageRef::Remote(m.id());
        self.user_change(
            s,
            UserChange::Change {
                targets: vec![target],
                delta: delta.clone(),
            },
        )?;
        s.ghost.intent.insert(m, Some(apply(&before, &delta)));
        s.ghost.last = (s.left.undos > 0).then_some((m, before));
        Some(())
    }

    fn undo(&self, s: &mut State) -> Option<()> {
        take(&mut s.left.undos)?;
        let (m, before) = s.ghost.last.clone()?;
        let delta = diff(&s.store.view(m)?, &before);
        if delta.is_empty() {
            return None;
        }
        let target = MessageRef::Remote(m.id());
        self.user_change(
            s,
            UserChange::Change {
                targets: vec![target],
                delta,
            },
        )?;
        s.ghost.intent.insert(m, Some(before));
        s.ghost.last = None;
        Some(())
    }

    fn destroy(&self, s: &mut State, m: Msg) -> Option<()> {
        take(&mut s.left.destroys)?;
        s.store.view(m)?;
        self.user_change(
            s,
            UserChange::Destroy {
                targets: vec![MessageRef::Remote(m.id())],
            },
        )?;
        s.ghost.intent.insert(m, None);
        s.ghost.last = None;
        Some(())
    }

    fn authored(&self, s: &mut State, action: &Action) -> Option<()> {
        let rev = s.store.authored.get(&local()).map_or(0, |a| a.rev.0);
        let edited = content(u8::try_from(rev + 1).unwrap_or(u8::MAX));
        let (event, budget) = match action {
            Action::Compose => (
                UserEvent::Compose {
                    local: local(),
                    content: content(1),
                },
                &mut s.left.composes,
            ),
            Action::Edit => (
                UserEvent::Send {
                    local: local(),
                    event: Event::Edit {
                        content: edited.clone(),
                        rev: posthaste_send::Rev(rev),
                    },
                },
                &mut s.left.edits,
            ),
            Action::Send(when) => (
                UserEvent::Send {
                    local: local(),
                    event: Event::Send { when: *when },
                },
                &mut s.left.sends,
            ),
            Action::Cancel => (
                UserEvent::Send {
                    local: local(),
                    event: Event::CancelSend,
                },
                &mut s.left.cancels,
            ),
            Action::Retry => (
                UserEvent::Send {
                    local: local(),
                    event: Event::RetrySend,
                },
                &mut s.left.retries,
            ),
            _ => (
                UserEvent::Send {
                    local: local(),
                    event: Event::Discard,
                },
                &mut s.left.discards,
            ),
        };
        take(budget)?;
        let writes = self.event(s, event)?;
        Self::commit(s, writes);
        match action {
            Action::Compose => s.ghost.author = Author::Active(content(1)),
            Action::Edit => s.ghost.author = Author::Active(edited),
            Action::Retry => s.ghost.send_unknown = false,
            Action::Discard => s.ghost.author = Author::Discarded,
            _ => {}
        }
        Some(())
    }

    fn pull(&self, s: &mut State, picks: &[(Msg, usize)], listing: ListingKind) -> Option<()> {
        (matches!(s.driver, Driver::Idle) && s.online).then_some(())?;
        take(&mut s.left.pulls)?;
        if picks.iter().any(|(m, i)| i + 1 < s.prov.hist[m].len()) {
            s.ghost.seen |= witness::STALE_FACT;
        }
        if listing == ListingKind::Stale {
            s.ghost.seen |= witness::STALE_LISTING;
        }
        let chunk = s.prov.pull(picks, listing);
        let input = s.store.ingest_input(&chunk);
        let writes = ingest(&input, &chunk, &self.promises());
        Self::commit(s, writes);
        Some(())
    }

    fn claim(&self, s: &mut State) -> Option<()> {
        (matches!(s.driver, Driver::Idle) && s.online).then_some(())?;
        let writes = claim(
            &s.store.claim_input(true),
            &self.config,
            &Self::clocks(s.now),
        );
        if let JournalWrite::Claim(ref command) = writes.journal {
            s.driver = Driver::Claimed;
            if s.left.unsents > 0 {
                s.ghost.pre = Some(Pre {
                    attempts: s
                        .store
                        .patches
                        .iter()
                        .map(|(t, r)| (t.clone(), r.attempts))
                        .collect(),
                    send_attempt: matches!(command, Command::Send { .. })
                        .then(|| {
                            s.store.authored.get(&local()).and_then(|a| match a.send {
                                posthaste_send::SendState::Held { attempt, .. } => Some(attempt),
                                _ => None,
                            })
                        })
                        .flatten(),
                });
            }
        }
        Self::commit(s, writes);
        Some(())
    }

    fn reach(&self, s: &mut State, reach: Reach) -> Option<()> {
        let Driver::Claimed = s.driver else {
            return None;
        };
        let command = s.store.journal.first()?.clone();
        let lingers = matches!(reach, Reach::InTransit);
        if lingers {
            take(&mut s.left.lates)?;
        }
        let outcome = s
            .prov
            .reach(&command, reach, self.bounds.tier, &mut s.ghost.submissions);
        if lingers {
            s.prov.lingering.push(command);
        }
        s.ghost.pre = None;
        s.driver = Driver::Reached {
            outcome,
            known: matches!(reach, Reach::Applied | Reach::Refused(_)),
        };
        Some(())
    }

    fn answer(&self, s: &mut State, known: bool) -> Option<()> {
        let Driver::Reached {
            outcome,
            known: honest,
        } = s.driver.clone()
        else {
            return None;
        };
        let command = s.store.journal.first()?;
        let given = if known {
            honest.then_some(outcome)?
        } else {
            unknown_outcome(command)
        };
        s.driver = Driver::Answered(Ok(given));
        Some(())
    }

    fn unsent(&self, s: &mut State) -> Option<()> {
        let Driver::Claimed = s.driver else {
            return None;
        };
        take(&mut s.left.unsents)?;
        s.driver = Driver::Answered(Err(Unsent));
        s.online = false;
        Some(())
    }

    fn settle(&self, s: &mut State) -> Option<()> {
        let Driver::Answered(result) = s.driver.clone() else {
            return None;
        };
        let command = s.store.journal.first()?.clone();
        match &result {
            Ok(outcome) => Self::note_unknown(&mut s.ghost, &command, outcome),
            Err(Unsent) => {
                s.ghost.seen |= witness::UNSENT_REVERTED;
            }
        }
        let writes = settle(
            &s.store.settle_input(&command),
            &command,
            result,
            &self.config,
            &Self::clocks(s.now),
            s.store.arrival(),
        );
        Self::commit(s, writes);
        s.ghost.pre = None;
        s.driver = Driver::Idle;
        Some(())
    }

    /// An unknown send outcome, for `unknown-is-uncertain`.
    fn note_unknown(ghost: &mut Ghost, command: &Command, outcome: &Outcome) {
        if matches!(outcome, Outcome::Send(SendOutcome::Unknown)) {
            ghost.send_unknown = true;
        }
        let _ = command;
    }

    fn connectivity(s: &mut State, online: bool) -> Option<()> {
        if online {
            (!s.online).then_some(())?;
        } else {
            (s.online && matches!(s.driver, Driver::Idle)).then_some(())?;
            take(&mut s.left.offlines)?;
        }
        s.online = online;
        Some(())
    }

    fn crash(s: &mut State) -> Option<()> {
        take(&mut s.left.crashes)?;
        if matches!(s.driver, Driver::Down) {
            return None;
        }
        if matches!(s.driver, Driver::Claimed) && s.left.lates > 0 {
            s.left.lates -= 1;
            s.prov.lingering.extend(s.store.journal.first().cloned());
        }
        s.ghost.pre = None;
        s.driver = Driver::Down;
        Some(())
    }

    fn restart(&self, s: &mut State) -> Option<()> {
        let Driver::Down = s.driver else { return None };
        s.now = 0;
        if let Some(command) = s.store.journal.first() {
            Self::note_unknown(&mut s.ghost, &command.clone(), &unknown_outcome(command));
            s.ghost.seen |= witness::RESTART_JOURNAL;
        }
        let writes = restart(&s.store.restart_input(), &self.config, &Self::clocks(0));
        Self::commit(s, writes);
        s.ghost.pre = None;
        s.driver = Driver::Idle;
        Some(())
    }

    fn land(&self, s: &mut State, index: usize) -> Option<()> {
        (index < s.prov.lingering.len()).then_some(())?;
        let command = s
            .prov
            .land(index, self.bounds.tier, &mut s.ghost.submissions);
        s.ghost.tainted.extend(messages_of(&command));
        s.ghost.seen |= witness::LANDED;
        Some(())
    }

    fn foreign(s: &mut State, m: Msg, what: Foreign) -> Option<()> {
        take(&mut s.left.foreign)?;
        s.prov.foreign(m, what).then_some(())?;
        s.ghost.tainted.insert(m);
        Some(())
    }

    fn advance(&self, s: &mut State) -> Option<()> {
        let deadline = claim(
            &s.store.claim_input(false),
            &self.config,
            &Self::clocks(s.now),
        )
        .deadline?;
        let at = deadline.as_nanos();
        (at > s.now).then_some(())?;
        s.now = at;
        Some(())
    }

    // ---- enumeration ----

    fn pull_actions(&self, s: &State, out: &mut Vec<Action>) {
        let choices = s.prov.pick_choices(self.bounds.tier);
        let mut picks: Vec<Vec<(Msg, usize)>> = vec![Vec::new()];
        for (m, indices) in choices {
            picks = picks
                .into_iter()
                .flat_map(|prefix| {
                    indices.iter().map(move |i| {
                        let mut next = prefix.clone();
                        next.push((m, *i));
                        next
                    })
                })
                .collect();
        }
        for picks in picks {
            for listing in s.prov.listing_choices(self.bounds.tier) {
                out.push(Action::Pull {
                    picks: picks.clone(),
                    listing,
                });
            }
        }
    }

    fn user_actions(&self, s: &State, out: &mut Vec<Action>) {
        let c = &s.left;
        for m in self.bounds.msgs.iter().copied() {
            for kind in [Kind::Archive, Kind::Unarchive, Kind::MarkSeen] {
                if c.deltas > 0 {
                    out.push(Action::Delta(m, kind));
                }
            }
            if c.destroys > 0 {
                out.push(Action::Destroy(m));
            }
        }
        let flags = [
            (c.undos, Action::Undo),
            (c.composes, Action::Compose),
            (c.edits, Action::Edit),
            (c.sends, Action::Send(When::UndoWindow)),
            (c.sends, Action::Send(When::Now)),
            (c.cancels, Action::Cancel),
            (c.retries, Action::Retry),
            (c.discards, Action::Discard),
        ];
        out.extend(flags.into_iter().filter(|(n, _)| *n > 0).map(|(_, a)| a));
    }
}

fn take(count: &mut u8) -> Option<()> {
    *count = count.checked_sub(1)?;
    Some(())
}

/// The message a notice is about, if it is about one.
fn noticed(notice: &Notice) -> Option<Msg> {
    match notice {
        Notice::ChangeRejected {
            target: MessageRef::Remote(id),
            ..
        }
        | Notice::ChangeExhausted {
            target: MessageRef::Remote(id),
        } => Msg::of(id),
        _ => None,
    }
}

impl Model for KernelModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![self.initial()]
    }

    fn actions(&self, s: &State, out: &mut Vec<Action>) {
        // A violation is a terminal state: the properties see it, and
        // exploration does not continue past it.
        if s.ghost.bad != 0 {
            return;
        }
        if matches!(s.driver, Driver::Down) {
            out.push(Action::Restart);
        } else {
            self.user_actions(s, out);
            match s.driver {
                Driver::Idle if s.online => {
                    if s.left.pulls > 0 {
                        self.pull_actions(s, out);
                    }
                    out.push(Action::Claim);
                    if s.left.offlines > 0 {
                        out.push(Action::Offline);
                    }
                }
                Driver::Claimed => {
                    if let Some(command) = s.store.journal.first() {
                        let options =
                            s.prov
                                .reach_options(command, s.left.lates > 0, self.bounds.rejections);
                        out.extend(options.into_iter().map(Action::Reach));
                    }
                    if s.left.unsents > 0 {
                        out.push(Action::Unsent);
                    }
                }
                Driver::Reached { known, .. } => {
                    out.push(Action::Answer { known: false });
                    if known {
                        out.push(Action::Answer { known: true });
                    }
                }
                Driver::Answered(_) => out.push(Action::Settle),
                _ => {}
            }
            if !s.online {
                out.push(Action::Online);
            }
            if s.left.crashes > 0 {
                out.push(Action::Crash);
            }
            out.push(Action::Advance);
        }
        out.extend((0..s.prov.lingering.len()).map(Action::Land));
        if s.left.foreign > 0 {
            for m in self.bounds.msgs.iter().copied() {
                for what in [Foreign::FlipSeen, Foreign::Move, Foreign::Delete] {
                    out.push(Action::Foreign(m, what));
                }
            }
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut next = last.clone();
        next.ghost.seen = 0;
        self.step(&mut next, &action)?;
        props::check(self, last, &action, &mut next);
        let changed = next.ghost.seen != 0
            || next.store != last.store
            || next.prov != last.prov
            || next.driver != last.driver
            || next.online != last.online
            || next.now != last.now
            || next.left != last.left
            || next.ghost.bad != last.ghost.bad
            || next.ghost.author != last.ghost.author
            || next.ghost.tainted != last.ghost.tainted
            || next.ghost.intent != last.ghost.intent
            || next.ghost.last != last.ghost.last
            || next.ghost.submissions != last.ghost.submissions
            || next.ghost.send_unknown != last.ghost.send_unknown
            || next.ghost.pre != last.ghost.pre;
        changed.then_some(next)
    }

    fn within_boundary(&self, s: &State) -> bool {
        s.now <= self.bounds.max_clock
    }

    fn properties(&self) -> Vec<Property<Self>> {
        props::properties(self.bounds.liveness)
    }
}
