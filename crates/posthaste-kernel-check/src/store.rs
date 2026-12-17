//! The in-memory store: one map per table, a writer that applies a transaction's
//! [`Writes`], and the loaders that build each transaction's input by the
//! contract documented on its input struct. The SQLite store loads the same
//! rows in step 5.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use posthaste_algebra::{apply, Entry, MessageState, Origin, Version};
use posthaste_kernel::{
    ClaimInput, IngestInput, JournalWrite, RestartInput, SettleInput, UserEvent, UserInput, Writes,
};
use posthaste_planner::mailbox::{MailboxRequest, MailboxWrite};
use posthaste_planner::{PatchRow, PatchWrite, UserChange};
use posthaste_port::{Checkpoint, Chunk, Command, MailboxMeta, MailboxRequestId, Opaque};
use posthaste_send::{Authored, Entity, SendState, Write};
use posthaste_vocab::{LocalId, MailboxId, MailboxRole, MessageRef, ProviderId};

use crate::ids::{Msg, ARCH, INBOX};
use crate::provider::initial_mailboxes;
use posthaste_algebra::Patch;
use posthaste_vocab::{Keyword, SystemKeyword};

pub fn shared_initial_mailboxes() -> &'static Arc<BTreeMap<MailboxId, Entry<MailboxMeta>>> {
    static BOXES: OnceLock<Arc<BTreeMap<MailboxId, Entry<MailboxMeta>>>> = OnceLock::new();
    BOXES.get_or_init(|| Arc::new(initial_mailboxes()))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Store {
    pub base: BTreeMap<ProviderId, Entry<MessageState>>,
    pub boxes: Arc<BTreeMap<MailboxId, Entry<MailboxMeta>>>,
    /// Each stored meta's `Message-ID`.
    pub metas: BTreeMap<ProviderId, Option<String>>,
    pub patches: BTreeMap<MessageRef, PatchRow>,
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
    pub authored: BTreeMap<LocalId, Authored>,
    pub journal: Vec<Command>,
    /// Number of notices recorded; the model checks only presence and stability.
    pub notices: u8,
    pub checkpoint: Option<Checkpoint>,
    /// The next patch sequence number and mailbox request id.
    pub order: u64,
    pub next_request: u64,
}

impl Store {
    /// An account after its first full pull: both foreign messages are in base.
    pub fn initial() -> Self {
        let present = |mb, id: Msg| {
            let value = crate::ids::Mess { mb, kw: 0 }.state();
            (
                id.id(),
                Entry::Present {
                    value,
                    version: Version(1),
                    origin: Origin::Fact,
                },
            )
        };
        Self {
            base: BTreeMap::from([present(INBOX, Msg::M1), present(ARCH, Msg::M2)]),
            boxes: Arc::clone(shared_initial_mailboxes()),
            metas: BTreeMap::from([
                (Msg::M1.id(), Some(Msg::M1.message_id())),
                (Msg::M2.id(), Some(Msg::M2.message_id())),
            ]),
            patches: BTreeMap::new(),
            requests: BTreeMap::new(),
            authored: BTreeMap::new(),
            journal: Vec::new(),
            notices: 0,
            checkpoint: Some(Checkpoint {
                provider: Opaque("c".to_owned()),
                seq: 1,
            }),
            order: 1,
            next_request: 1,
        }
    }

    /// Applies one transaction's writes, in the order the kernel documents.
    pub fn apply(&mut self, writes: Writes) {
        self.base.extend(writes.messages);
        if !writes.mailboxes.is_empty() {
            Arc::make_mut(&mut self.boxes).extend(writes.mailboxes);
        }
        for (id, meta) in writes.metas {
            self.metas.insert(id, meta.message_id);
        }
        for write in writes.patches {
            match write {
                PatchWrite::Upsert(row) => {
                    self.patches.insert(row.target.clone(), row);
                }
                PatchWrite::Delete(target, _) => {
                    self.patches.remove(&target);
                }
            }
        }
        for write in writes.requests {
            match write {
                MailboxWrite::Upsert(request) => {
                    self.requests.insert(request.request, request);
                }
                MailboxWrite::Delete(id) => {
                    self.requests.remove(&id);
                }
            }
        }
        for write in writes.authored {
            match write {
                Write::Upsert(authored) => {
                    self.authored.insert(authored.local.clone(), authored);
                }
                Write::Remove { local, .. } => {
                    self.authored.remove(&local);
                }
            }
        }
        match writes.journal {
            JournalWrite::Keep => {}
            JournalWrite::Claim(command) => self.journal.push(command),
            JournalWrite::Clear => self.journal.clear(),
        }
        self.notices = self
            .notices
            .saturating_add(u8::try_from(writes.notices.len()).unwrap_or(u8::MAX));
        if let Some(checkpoint) = writes.checkpoint {
            self.checkpoint = Some(checkpoint);
        }
    }

    pub fn arrival(&self) -> Version {
        Version(self.checkpoint.as_ref().map_or(0, |c| c.seq) + 1)
    }

    fn present(&self, id: &ProviderId) -> Option<&MessageState> {
        match self.base.get(id)? {
            Entry::Present { value, .. } => Some(value),
            Entry::Gone { .. } => None,
        }
    }

    /// What the user sees: base with the patch applied; `None` if the message is
    /// gone or destroyed.
    pub fn view(&self, m: Msg) -> Option<MessageState> {
        let state = self.present(&m.id())?;
        match self
            .patches
            .get(&MessageRef::Remote(m.id()))
            .map(|row| &row.patch)
        {
            Some(Patch::Destroy) => None,
            Some(Patch::Change(delta)) => Some(apply(state, delta)),
            None => Some(state.clone()),
        }
    }

    fn present_mailboxes(&self) -> BTreeSet<MailboxId> {
        self.boxes
            .iter()
            .filter(|(_, e)| matches!(e, Entry::Present { .. }))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn sent_box(&self) -> Option<&MailboxId> {
        self.boxes.iter().find_map(|(id, entry)| match entry {
            Entry::Present { value, .. } if value.role == Some(MailboxRole::Sent) => Some(id),
            _ => None,
        })
    }

    /// The lowest Sent copy base shows for `local`: in the Sent mailbox, no
    /// `$draft`, carrying its `Message-ID`.
    pub fn sent_copy(&self, local: &LocalId) -> Option<ProviderId> {
        let sent = self.sent_box()?;
        let wanted = posthaste_vocab::MessageIdHeader::from_local(local)
            .normalized()
            .to_owned();
        let draft = Keyword::System(SystemKeyword::Draft);
        self.base.iter().find_map(|(id, entry)| match entry {
            Entry::Present { value, .. }
                if value.mailboxes.contains(sent)
                    && !value.keywords.contains(&draft)
                    && self.metas.get(id) == Some(&Some(wanted.clone())) =>
            {
                Some(id.clone())
            }
            _ => None,
        })
    }

    // ---- loaders: one per transaction, by the contract on its input ----

    pub fn user_input(&self, event: &UserEvent) -> UserInput {
        let mut input = UserInput {
            messages: BTreeMap::new(),
            delivered: BTreeSet::new(),
            mailboxes: self.present_mailboxes(),
            requests: self.requests.clone(),
            rows: BTreeMap::new(),
            authored: None,
            next_order: self.order,
            next_request: MailboxRequestId(self.next_request),
        };
        match event {
            UserEvent::Change(change) => {
                let targets = match change {
                    UserChange::Change { targets, .. } | UserChange::Destroy { targets } => targets,
                };
                for target in targets {
                    match target {
                        MessageRef::Remote(id) => {
                            if let Some(state) = self.present(id) {
                                input.messages.insert(id.clone(), state.clone());
                            }
                        }
                        MessageRef::Authored(l) => {
                            if self.is_delivered_without_copy(l) {
                                input.delivered.insert(l.clone());
                            }
                        }
                    }
                    if let Some(row) = self.patches.get(target) {
                        input.rows.insert(target.clone(), row.clone());
                    }
                }
            }
            UserEvent::Compose { local, .. } | UserEvent::Send { local, .. } => {
                input.authored = self.authored.get(local).cloned();
            }
            UserEvent::Mailbox(_) => {}
        }
        input
    }

    fn is_delivered_without_copy(&self, l: &LocalId) -> bool {
        self.authored
            .get(l)
            .is_some_and(|a| a.send == SendState::Delivered)
            && self.sent_copy(l).is_none()
    }

    pub fn ingest_input(&self, chunk: &Chunk) -> IngestInput {
        let all = chunk.listing.is_some();
        let named: BTreeSet<&ProviderId> = chunk
            .messages
            .iter()
            .map(|fact| match fact {
                posthaste_algebra::Fact::Present { id, .. }
                | posthaste_algebra::Fact::Gone { id, .. } => id,
            })
            .collect();
        IngestInput {
            messages: self
                .base
                .iter()
                .filter(|(id, _)| all || named.contains(id))
                .map(|(id, e)| (id.clone(), e.clone()))
                .collect(),
            mailboxes: if all {
                (*self.boxes).clone()
            } else {
                BTreeMap::new()
            },
            stored_metas: chunk
                .metas
                .iter()
                .filter(|(id, _)| self.metas.contains_key(id))
                .map(|(id, _)| id.clone())
                .collect(),
            checkpoint: self.checkpoint.clone(),
        }
    }

    pub fn claim_input(&self, with_journal: bool) -> ClaimInput {
        let entities: Vec<Entity> = self
            .authored
            .values()
            .map(|a| Entity {
                authored: a.clone(),
                sent_copy: self.sent_copy(&a.local),
            })
            .collect();
        let mut wanted: BTreeSet<ProviderId> = entities
            .iter()
            .filter_map(|e| e.sent_copy.clone())
            .collect();
        wanted.extend(self.patches.keys().filter_map(|t| match t {
            MessageRef::Remote(id) => Some(id.clone()),
            MessageRef::Authored(_) => None,
        }));
        ClaimInput {
            journal: if with_journal {
                self.journal.first().cloned()
            } else {
                None
            },
            entities,
            requests: self.requests.clone(),
            rows: self.patches.clone(),
            messages: wanted
                .into_iter()
                .filter_map(|id| self.present(&id).map(|s| (id.clone(), s.clone())))
                .collect(),
        }
    }

    pub fn settle_input(&self, command: &Command) -> SettleInput {
        let mut input = SettleInput {
            checkpoint: self.checkpoint.clone(),
            ..SettleInput::default()
        };
        match command {
            Command::Change { messages, .. } | Command::Destroy { messages } => {
                for id in messages {
                    if let Some(entry) = self.base.get(id) {
                        input.messages.insert(id.clone(), entry.clone());
                    }
                    let target = MessageRef::Remote(id.clone());
                    if let Some(row) = self.patches.get(&target) {
                        input.rows.insert(target, row.clone());
                    }
                }
            }
            Command::Send { local, .. } => input.authored = self.authored.get(local).cloned(),
            Command::CreateMailbox { request, .. }
            | Command::RenameMailbox { request, .. }
            | Command::DeleteMailbox { request, .. } => {
                if let Some(row) = self.requests.get(request) {
                    input.requests.insert(*request, row.clone());
                }
                input.mailboxes = (*self.boxes).clone();
            }
        }
        input
    }

    pub fn restart_input(&self) -> RestartInput {
        let journal = self.journal.first().cloned();
        let settle = journal.as_ref().map(|c| self.settle_input(c));
        RestartInput {
            journal,
            authored: self.authored.values().cloned().collect(),
            requests: self.requests.clone(),
            rows: self.patches.clone(),
            messages: settle.map(|s| s.messages).unwrap_or_default(),
            checkpoint: self.checkpoint.clone(),
        }
    }
}
