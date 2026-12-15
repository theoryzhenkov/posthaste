//! The port's types are the journal's and the adapters' wire: they round-trip
//! through serde, and the `Port` trait is implementable without a runtime.

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ItemOutcome, MailboxMeta, MailboxOutcome,
    MailboxRequestId, Opaque, Outcome, Port, Promises, PullError, Reason, SendOutcome, Tier,
    Unsent,
};
use posthaste_vocab::{Keyword, LocalId, MailboxId, MessageIdHeader, ProviderId};

fn round_trip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "{json}");
}

#[test]
fn commands_round_trip() {
    let local = LocalId::new("l1").unwrap();
    let delta = Delta::adding(MessageState {
        mailboxes: [MailboxId::new("a").unwrap()].into(),
        keywords: [Keyword::SEEN].into(),
    });
    for command in [
        Command::Change {
            messages: vec![ProviderId::new("p1").unwrap()],
            delta,
        },
        Command::Destroy {
            messages: vec![ProviderId::new("p1").unwrap()],
        },
        Command::Send {
            message_id: MessageIdHeader::from_local(&local),
            local,
            content: Content::default(),
        },
        Command::CreateMailbox {
            request: MailboxRequestId(3),
            parent: None,
            name: "x".into(),
        },
        Command::RenameMailbox {
            request: MailboxRequestId(4),
            id: MailboxId::new("a").unwrap(),
            name: "y".into(),
        },
        Command::DeleteMailbox {
            request: MailboxRequestId(5),
            id: MailboxId::new("a").unwrap(),
        },
    ] {
        round_trip(&command);
    }
}

#[test]
fn outcomes_round_trip() {
    let id = MailboxId::new("a").unwrap();
    for outcome in [
        Outcome::Items(vec![
            (
                ProviderId::new("p1").unwrap(),
                ItemOutcome::Applied {
                    version: Some(Version(4)),
                },
            ),
            (ProviderId::new("p2").unwrap(), ItemOutcome::Unknown),
        ]),
        Outcome::Send(SendOutcome::NotDispatched(Reason("offline".into()))),
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
            id: id.clone(),
            value: MailboxMeta {
                name: "n".into(),
                parent: None,
                role: None,
            },
            version: Version(1),
        })),
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
            id,
            version: Version(2),
        })),
    ] {
        round_trip(&outcome);
    }
}

struct Fake;

impl Port for Fake {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        match from {
            Some(_) => Err(PullError::Reset),
            None => Err(PullError::Unreachable),
        }
    }

    async fn execute(&mut self, _command: Command) -> Result<Outcome, Unsent> {
        Err(Unsent)
    }

    fn promises(&self) -> Promises {
        Promises {
            tier: Tier::Linearizable,
            max_batch: 50,
        }
    }
}

#[test]
fn the_port_trait_is_implementable() {
    let promises = Fake.promises();

    assert_eq!(promises.tier, Tier::Linearizable);
    round_trip(&Checkpoint {
        provider: Opaque("s1".into()),
        seq: 7,
    });
}
