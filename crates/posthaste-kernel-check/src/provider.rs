//! The provider model: what a server does with commands, foreign writers, and
//! pulls, obeying exactly the promises of docs/kernel/L2-port §2.
//!
//! - A1/A2: ids are stable, and a message's history is a list of
//!   `(version, state)` pairs with increasing versions; a version names one
//!   state. The version counter is account-wide (as an IMAP `MODSEQ` is), so a
//!   complete listing can be taken as of one value of it.
//! - A3: a refusal changes nothing the server keeps.
//! - A4: `Applied` carries the version of the change in the versioned tier.
//! - A5: a listing's `keep` set is the account's ids as of its `as_of`.
//! - A6/A7: a message carrying the send's `Message-ID` is in Sent only after a
//!   submission was accepted, and accepting files it there. The JMAP email
//!   created for a send sits in Drafts with `$draft` until then.
//! - A8: ensure checks read the current state, in the same step as the change.
//! - Stale reads (versioned tier): a pull may return, for any message, any
//!   history entry at or above the last one it returned. The history below the
//!   entry returned is dropped, so `hist[m][0]` is the last version shown.
//!   In the linearizable tier a pull returns only the latest entry.

use std::collections::BTreeMap;

use posthaste_algebra::{apply, CompleteIdSet, Delta, Fact, RemoveAbsent, Version};
use posthaste_port::{
    Checkpoint, Chunk, Command, ItemOutcome, Listing, MessageMeta, Opaque, Outcome, Reason,
    SendOutcome, Tier,
};
use posthaste_vocab::{BlobId, ThreadId, Timestamp};

use crate::ids::{
    mailbox_id, mailbox_meta, Mess, Msg, ARCH, BOXES, DRAFT, DRAFTS, INBOX, SEEN, SENT,
};

/// What happens to a command at the provider.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Reach {
    /// The command takes effect.
    Applied,
    /// The provider refuses; nothing changes.
    Refused(Refusal),
    /// The request is delayed in the network: nothing yet, and it may land
    /// later. The answer is unknown.
    InTransit,
    /// A send's email was created in Drafts but not submitted. The answer is
    /// unknown.
    Interrupted,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Refusal {
    Transient,
    Permanent,
}

/// What a foreign writer does to a message.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Foreign {
    FlipSeen,
    Move,
    Delete,
}

/// How a pull's listing is taken.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ListingKind {
    None,
    /// As of the latest version.
    Latest,
    /// As of one change ago (versioned tier): messages the last change created
    /// are not in it, and must survive it.
    Stale,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Provider {
    /// Per message, history entries by ascending version; `None` is a tombstone.
    pub hist: BTreeMap<Msg, Vec<(u64, Option<Mess>)>>,
    pub born: BTreeMap<Msg, u64>,
    pub died: BTreeMap<Msg, u64>,
    pub counter: u64,
    /// Requests that reached the network, were not answered, and may still land.
    pub lingering: Vec<Command>,
}

fn reason() -> Reason {
    Reason("model".to_owned())
}

/// The outcome of a command nobody saw an answer to.
pub fn unknown_outcome(command: &Command) -> Outcome {
    match command {
        Command::Change { messages, .. } | Command::Destroy { messages } => Outcome::Items(
            messages
                .iter()
                .map(|id| (id.clone(), ItemOutcome::Unknown))
                .collect(),
        ),
        _ => Outcome::Send(SendOutcome::Unknown),
    }
}

impl Provider {
    pub fn initial() -> Self {
        let mut hist = BTreeMap::new();
        hist.insert(Msg::M1, vec![(1, Some(Mess { mb: INBOX, kw: 0 }))]);
        hist.insert(Msg::M2, vec![(1, Some(Mess { mb: ARCH, kw: 0 }))]);
        Self {
            hist,
            born: BTreeMap::from([(Msg::M1, 1), (Msg::M2, 1)]),
            died: BTreeMap::new(),
            counter: 1,
            lingering: Vec::new(),
        }
    }

    /// The message's present state on the server now.
    pub fn current(&self, m: Msg) -> Option<Mess> {
        self.hist.get(&m)?.last()?.1
    }

    fn version(&self, m: Msg) -> u64 {
        self.hist.get(&m).and_then(|h| h.last()).map_or(0, |e| e.0)
    }

    fn push(&mut self, m: Msg, state: Option<Mess>) -> u64 {
        self.counter += 1;
        self.hist.entry(m).or_default().push((self.counter, state));
        self.born.entry(m).or_insert(self.counter);
        if state.is_none() {
            self.died.insert(m, self.counter);
        }
        self.counter
    }

    /// The server holds the send's Sent copy.
    pub fn has_sent_copy(&self) -> bool {
        self.current(Msg::S1)
            .is_some_and(|s| s.mb & SENT != 0 && s.kw & DRAFT == 0)
    }

    fn has_draft_email(&self) -> bool {
        self.current(Msg::S1).is_some_and(|s| s.kw & DRAFT != 0)
    }

    /// What the provider can do with `command` right now.
    pub fn reach_options(&self, command: &Command, lates: bool, permanent: bool) -> Vec<Reach> {
        let mut options = vec![Reach::Applied];
        let ensured = matches!(command, Command::Send { .. }) && self.has_sent_copy();
        if !ensured {
            options.push(Reach::Refused(Refusal::Transient));
            if permanent {
                options.push(Reach::Refused(Refusal::Permanent));
            }
        }
        if lates {
            options.push(Reach::InTransit);
        }
        if matches!(command, Command::Send { .. }) && !ensured {
            options.push(Reach::Interrupted);
        }
        options
    }

    /// Runs `command` at the provider and returns the honest answer. `InTransit`
    /// leaves the command lingering and answers unknown; the caller decides
    /// whether the lingering request is kept. `submissions` counts accepted
    /// submissions.
    pub fn reach(
        &mut self,
        command: &Command,
        reach: Reach,
        tier: Tier,
        submissions: &mut u8,
    ) -> Outcome {
        match (command, reach) {
            (_, Reach::InTransit) => unknown_outcome(command),
            (Command::Send { .. }, Reach::Applied) => Outcome::Send(self.accept(submissions)),
            (Command::Send { .. }, Reach::Refused(how)) => Outcome::Send(match how {
                Refusal::Transient => SendOutcome::NotDispatched(reason()),
                Refusal::Permanent => SendOutcome::Rejected(reason()),
            }),
            (Command::Send { .. }, Reach::Interrupted) => {
                if !self.has_draft_email() && self.current(Msg::S1).is_none() {
                    self.push(
                        Msg::S1,
                        Some(Mess {
                            mb: DRAFTS,
                            kw: DRAFT,
                        }),
                    );
                }
                Outcome::Send(SendOutcome::Unknown)
            }
            (Command::Change { messages, delta }, Reach::Applied) => Outcome::Items(
                messages
                    .iter()
                    .map(|id| (id.clone(), self.change(id, Some(delta), tier)))
                    .collect(),
            ),
            (Command::Destroy { messages }, Reach::Applied) => Outcome::Items(
                messages
                    .iter()
                    .map(|id| (id.clone(), self.change(id, None, tier)))
                    .collect(),
            ),
            (
                Command::Change { messages, .. } | Command::Destroy { messages },
                Reach::Refused(how),
            ) => Outcome::Items(
                messages
                    .iter()
                    .map(|id| {
                        let item = match how {
                            Refusal::Transient => ItemOutcome::NotApplied(reason()),
                            Refusal::Permanent => ItemOutcome::Rejected(reason()),
                        };
                        (id.clone(), item)
                    })
                    .collect(),
            ),
            _ => unknown_outcome(command),
        }
    }

    /// Accepts the send, or finds it already in Sent (the ensure check).
    fn accept(&mut self, submissions: &mut u8) -> SendOutcome {
        if !self.has_sent_copy() {
            self.push(Msg::S1, Some(Mess { mb: SENT, kw: 0 }));
            *submissions += 1;
        }
        SendOutcome::Accepted
    }

    /// One item of a `Change` (`Some(delta)`) or `Destroy` (`None`).
    fn change(
        &mut self,
        id: &posthaste_vocab::ProviderId,
        delta: Option<&Delta>,
        tier: Tier,
    ) -> ItemOutcome {
        let Some(m) = Msg::of(id) else {
            return ItemOutcome::NotApplied(reason());
        };
        let version = match (delta, self.current(m)) {
            (None, None) if self.died.contains_key(&m) => self.version(m),
            (_, None) => return ItemOutcome::NotApplied(reason()),
            (Some(delta), Some(state)) => {
                let next = Mess::of(&apply(&state.state(), delta));
                if next == state {
                    self.version(m)
                } else {
                    self.push(m, Some(next))
                }
            }
            (None, Some(_)) => self.push(m, None),
        };
        ItemOutcome::Applied {
            version: (tier == Tier::Versioned).then_some(Version(version)),
        }
    }

    /// Lands a lingering command: it takes effect, and nobody hears.
    pub fn land(&mut self, index: usize, tier: Tier, submissions: &mut u8) -> Command {
        let command = self.lingering.remove(index);
        self.reach(&command, Reach::Applied, tier, submissions);
        command
    }

    /// A foreign writer; false if it changes nothing.
    pub fn foreign(&mut self, m: Msg, what: Foreign) -> bool {
        let Some(state) = self.current(m) else {
            return false;
        };
        let next = match what {
            Foreign::FlipSeen => Some(Mess {
                kw: state.kw ^ SEEN,
                ..state
            }),
            Foreign::Move if state.mb & INBOX != 0 => Some(Mess {
                mb: (state.mb & !INBOX) | ARCH,
                ..state
            }),
            Foreign::Move if state.mb & ARCH != 0 => Some(Mess {
                mb: (state.mb & !ARCH) | INBOX,
                ..state
            }),
            Foreign::Move => return false,
            Foreign::Delete => None,
        };
        self.push(m, next);
        true
    }

    /// For each message with history, the indices a pull may return.
    pub fn pick_choices(&self, tier: Tier) -> Vec<(Msg, Vec<usize>)> {
        Msg::ALL
            .into_iter()
            .filter_map(|m| {
                let len = self.hist.get(&m)?.len();
                let indices = match tier {
                    Tier::Versioned => (0..len).collect(),
                    Tier::Linearizable => vec![len - 1],
                };
                Some((m, indices))
            })
            .collect()
    }

    /// The listing choices a pull may take.
    pub fn listing_choices(&self, tier: Tier) -> Vec<ListingKind> {
        let mut kinds = vec![ListingKind::None, ListingKind::Latest];
        if tier == Tier::Versioned && self.counter >= 2 {
            kinds.push(ListingKind::Stale);
        }
        kinds
    }

    fn present_at(&self, m: Msg, at: u64) -> bool {
        self.born.get(&m).is_some_and(|b| *b <= at) && self.died.get(&m).is_none_or(|d| *d > at)
    }

    /// Builds the chunk of a pull and forgets the history below what it shows.
    pub fn pull(&mut self, picks: &[(Msg, usize)], listing: ListingKind) -> Chunk {
        let mut messages = Vec::new();
        let mut metas = Vec::new();
        for (m, index) in picks {
            let hist = self
                .hist
                .get_mut(m)
                .expect("a pick names a message with history");
            let (version, state) = hist[*index];
            hist.drain(..*index);
            let (id, version) = (m.id(), Version(version));
            messages.push(match state {
                Some(state) => Fact::Present {
                    id: id.clone(),
                    value: state.state(),
                    version,
                },
                None => Fact::Gone {
                    id: id.clone(),
                    version,
                },
            });
            metas.push((id, meta(*m)));
        }
        let as_of = match listing {
            ListingKind::None => None,
            ListingKind::Latest => Some(self.counter),
            ListingKind::Stale => Some(self.counter - 1),
        };
        Chunk {
            messages,
            mailboxes: Vec::new(),
            metas,
            listing: as_of.map(|as_of| Listing {
                messages: RemoveAbsent {
                    keep: CompleteIdSet::new(
                        Msg::ALL
                            .into_iter()
                            .filter(|m| self.present_at(*m, as_of))
                            .map(Msg::id)
                            .collect(),
                    ),
                    as_of: Version(as_of),
                },
                mailboxes: RemoveAbsent {
                    keep: CompleteIdSet::new(
                        BOXES.iter().map(|(bit, _, _)| mailbox_id(*bit)).collect(),
                    ),
                    as_of: Version(as_of),
                },
            }),
            checkpoint: Checkpoint {
                provider: Opaque("c".to_owned()),
                seq: self.counter,
            },
            more: false,
        }
    }
}

fn meta(m: Msg) -> MessageMeta {
    MessageMeta {
        subject: String::new(),
        from: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        date: Timestamp::from_unix_timestamp(0).expect("the epoch"),
        preview: String::new(),
        size: 0,
        has_attachment: false,
        thread_id: ThreadId::new("t").expect("non-empty"),
        blob_id: BlobId::new("b").expect("non-empty"),
        message_id: Some(m.message_id()),
        in_reply_to: None,
        authored_local_id: None,
    }
}

/// The initial mailbox entries every account starts with.
pub fn initial_mailboxes(
) -> BTreeMap<posthaste_vocab::MailboxId, posthaste_algebra::Entry<posthaste_port::MailboxMeta>> {
    BOXES
        .iter()
        .map(|(bit, _, _)| {
            (
                mailbox_id(*bit),
                posthaste_algebra::Entry::Present {
                    value: mailbox_meta(*bit),
                    version: Version(1),
                    origin: posthaste_algebra::Origin::Fact,
                },
            )
        })
        .collect()
}
