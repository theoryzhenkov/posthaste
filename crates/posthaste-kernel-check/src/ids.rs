//! The model's small world: three messages, four mailboxes, two keywords, one
//! authored message. Compact bitmask forms keep the provider cheap to clone and
//! hash; the real types appear only at the kernel's boundary.

use std::collections::BTreeSet;

use posthaste_algebra::MessageState;
use posthaste_port::{Content, MailboxMeta};
use posthaste_vocab::{
    Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId, SystemKeyword,
};

/// The messages the model knows: two foreign ones, and the server's copy of the
/// authored message, which exists once a send has reached the provider.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Msg {
    M1,
    M2,
    S1,
}

impl Msg {
    pub const ALL: [Msg; 3] = [Msg::M1, Msg::M2, Msg::S1];
    /// The messages the user changes and a foreign writer touches.
    pub const MAIL: [Msg; 2] = [Msg::M1, Msg::M2];

    pub fn id(self) -> ProviderId {
        ProviderId::new(match self {
            Msg::M1 => "m1",
            Msg::M2 => "m2",
            Msg::S1 => "s1",
        })
        .expect("non-empty")
    }

    pub fn of(id: &ProviderId) -> Option<Msg> {
        Msg::ALL.into_iter().find(|m| m.id() == *id)
    }

    /// The normalized `Message-ID` the message carries.
    pub fn message_id(self) -> String {
        match self {
            Msg::S1 => MessageIdHeader::from_local(&local())
                .normalized()
                .to_owned(),
            Msg::M1 => "m1@x".to_owned(),
            Msg::M2 => "m2@x".to_owned(),
        }
    }
}

/// The one authored message.
pub fn local() -> LocalId {
    LocalId::new("l1").expect("non-empty")
}

pub fn content(version: u8) -> Content {
    Content {
        subject: "s".to_owned(),
        body: format!("v{version}"),
        ..Content::default()
    }
}

pub const INBOX: u8 = 1;
pub const ARCH: u8 = 2;
pub const SENT: u8 = 4;
pub const DRAFTS: u8 = 8;
pub const SEEN: u8 = 1;
pub const DRAFT: u8 = 2;

pub const BOXES: [(u8, &str, MailboxRole); 4] = [
    (INBOX, "inbox", MailboxRole::Inbox),
    (ARCH, "arch", MailboxRole::Archive),
    (SENT, "sent", MailboxRole::Sent),
    (DRAFTS, "drafts", MailboxRole::Drafts),
];

pub fn mailbox_id(bit: u8) -> MailboxId {
    let (_, name, _) = BOXES
        .iter()
        .find(|(b, _, _)| *b == bit)
        .expect("a mailbox bit");
    MailboxId::new(*name).expect("non-empty")
}

pub fn mailbox_meta(bit: u8) -> MailboxMeta {
    let (_, name, role) = BOXES
        .iter()
        .find(|(b, _, _)| *b == bit)
        .expect("a mailbox bit");
    MailboxMeta {
        name: (*name).to_owned(),
        parent: None,
        role: Some(*role),
    }
}

fn keyword(bit: u8) -> Keyword {
    Keyword::System(if bit == SEEN {
        SystemKeyword::Seen
    } else {
        SystemKeyword::Draft
    })
}

/// A message's mailboxes and keywords as bitmasks.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Mess {
    pub mb: u8,
    pub kw: u8,
}

impl Mess {
    pub fn state(self) -> MessageState {
        MessageState {
            mailboxes: BOXES
                .iter()
                .filter(|(bit, _, _)| self.mb & bit != 0)
                .map(|(bit, _, _)| mailbox_id(*bit))
                .collect(),
            keywords: [SEEN, DRAFT]
                .into_iter()
                .filter(|bit| self.kw & bit != 0)
                .map(keyword)
                .collect(),
        }
    }

    pub fn of(state: &MessageState) -> Mess {
        let mb = BOXES
            .iter()
            .filter(|(bit, _, _)| state.mailboxes.contains(&mailbox_id(*bit)))
            .fold(0, |acc, (bit, _, _)| acc | bit);
        let kw = [SEEN, DRAFT]
            .into_iter()
            .filter(|bit| state.keywords.contains(&keyword(*bit)))
            .fold(0, |acc, bit| acc | bit);
        Mess { mb, kw }
    }
}

/// A state with just these mailbox and keyword bits, for building deltas.
pub fn bits(mb: u8, kw: u8) -> MessageState {
    Mess { mb, kw }.state()
}

pub fn mailbox_ids(mask: u8) -> BTreeSet<MailboxId> {
    bits(mask, 0).mailboxes
}
