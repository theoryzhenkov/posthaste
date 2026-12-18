use std::collections::{BTreeMap, BTreeSet};

use imap_codec::imap_types::body::{BodyStructure, SpecificFields};
use imap_codec::imap_types::fetch::MessageDataItem;
use imap_codec::imap_types::flag::{Flag, FlagFetch, FlagNameAttribute};
use imap_codec::imap_types::mailbox::Mailbox;
use imap_codec::imap_types::response::Data;
use mail_parser::{Address, MessageParser};
use posthaste_algebra::{Fact, MessageState, Version};
use posthaste_port::{MailboxMeta, MessageMeta};
use posthaste_vocab::{
    BlobId, Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId, SystemKeyword,
    ThreadId, Timestamp,
};

use crate::imap::CommandReply;

const DEFAULT_ALL_MAIL: &str = "[Gmail]/All Mail";
const DEFAULT_TRASH: &str = "[Gmail]/Trash";
const DEFAULT_SPAM: &str = "[Gmail]/Spam";

/// Discovered Gmail folder layout from `LIST "" "*"`.
#[derive(Clone, Debug)]
pub(crate) struct FolderLayout {
    pub delimiter: String,
    pub all_mail: String,
    pub trash: String,
    pub spam: String,
    pub sent: Option<String>,
    pub drafts: Option<String>,
    pub starred: Option<String>,
    pub important: Option<String>,
    pub mailboxes: Vec<(MailboxId, MailboxMeta)>,
}

struct ListedFolder {
    name: String,
    attrs: Vec<String>,
    selectable: bool,
}

impl FolderLayout {
    pub(crate) fn from_list_reply(reply: &CommandReply) -> Self {
        let mut delimiter = "/".to_string();
        let mut raw_folders = Vec::new();
        for data in &reply.data {
            if let Data::List {
                items,
                delimiter: delim,
                mailbox,
            } = data
            {
                if let Some(d) = delim {
                    delimiter = d.inner().to_string();
                }
                let name = mailbox_name(mailbox);
                let attrs: Vec<String> = items.iter().map(attr_name).collect();
                let selectable = !attrs.iter().any(|a| a.eq_ignore_ascii_case("\\Noselect"));
                raw_folders.push(ListedFolder {
                    name,
                    attrs,
                    selectable,
                });
            }
        }

        let find_attr = |target: &str| {
            raw_folders
                .iter()
                .find(|f| f.attrs.iter().any(|a| a.eq_ignore_ascii_case(target)))
                .map(|f| f.name.clone())
        };

        let all_mail = find_attr("\\All").unwrap_or_else(|| DEFAULT_ALL_MAIL.to_string());
        let trash = find_attr("\\Trash").unwrap_or_else(|| DEFAULT_TRASH.to_string());
        let spam = find_attr("\\Junk").unwrap_or_else(|| DEFAULT_SPAM.to_string());
        let sent = find_attr("\\Sent");
        let drafts = find_attr("\\Drafts");
        let starred = find_attr("\\Flagged");
        let important = find_attr("\\Important");

        let selectable_names: BTreeSet<&str> = raw_folders
            .iter()
            .filter(|f| f.selectable && f.name != all_mail)
            .map(|f| f.name.as_str())
            .collect();

        let mut mailboxes = Vec::new();
        for folder in &raw_folders {
            if !folder.selectable || folder.name == all_mail {
                continue;
            }
            let Ok(id) = MailboxId::new(folder.name.clone()) else {
                continue;
            };
            let role = mailbox_role(&folder.name, &folder.attrs);
            let (parent, display_name) = split_parent(&folder.name, &delimiter, &selectable_names);
            mailboxes.push((
                id,
                MailboxMeta {
                    name: display_name,
                    parent,
                    role,
                },
            ));
        }

        Self {
            delimiter,
            all_mail,
            trash,
            spam,
            sent,
            drafts,
            starred,
            important,
            mailboxes,
        }
    }

    pub(crate) fn trash_id(&self) -> Option<MailboxId> {
        MailboxId::new(self.trash.clone()).ok()
    }

    pub(crate) fn spam_id(&self) -> Option<MailboxId> {
        MailboxId::new(self.spam.clone()).ok()
    }

    /// Maps one `X-GM-LABELS` entry to its `MailboxId`.
    pub(crate) fn label_to_mailbox(&self, label: &str) -> Option<MailboxId> {
        let lower = label.to_ascii_lowercase();
        match lower.as_str() {
            "\\inbox" => MailboxId::new("INBOX").ok(),
            "\\sent" => self.sent.as_deref().and_then(|s| MailboxId::new(s).ok()),
            "\\draft" | "\\drafts" => self.drafts.as_deref().and_then(|s| MailboxId::new(s).ok()),
            "\\trash" => self.trash_id(),
            "\\spam" | "\\junk" => self.spam_id(),
            "\\starred" | "\\flagged" => {
                self.starred.as_deref().and_then(|s| MailboxId::new(s).ok())
            }
            "\\important" => self
                .important
                .as_deref()
                .and_then(|s| MailboxId::new(s).ok()),
            _ if label.starts_with('\\') => None,
            _ => MailboxId::new(label).ok(),
        }
    }

    /// Maps a `MailboxId` to the `X-GM-LABELS` token used in `UID STORE ±X-GM-LABELS`.
    /// Returns `None` for Trash/Spam/All Mail (which are handled by `UID MOVE`).
    pub(crate) fn mailbox_to_label(&self, id: &MailboxId) -> Option<String> {
        let s = id.as_str();
        if s == self.trash || s == self.spam || s == self.all_mail {
            return None;
        }
        if s.eq_ignore_ascii_case("INBOX") {
            return Some("\\Inbox".to_string());
        }
        if self.sent.as_deref() == Some(s) {
            return Some("\\Sent".to_string());
        }
        if self.drafts.as_deref() == Some(s) {
            return Some("\\Draft".to_string());
        }
        if self.starred.as_deref() == Some(s) {
            return Some("\\Starred".to_string());
        }
        if self.important.as_deref() == Some(s) {
            return Some("\\Important".to_string());
        }
        Some(s.to_string())
    }
}

fn mailbox_name(mailbox: &Mailbox<'_>) -> String {
    match mailbox {
        Mailbox::Inbox => "INBOX".to_string(),
        Mailbox::Other(other) => String::from_utf8_lossy(other.as_ref()).into_owned(),
    }
}

fn attr_name(attr: &FlagNameAttribute<'_>) -> String {
    attr.to_string()
}

fn mailbox_role(name: &str, attrs: &[String]) -> Option<MailboxRole> {
    if name.eq_ignore_ascii_case("INBOX") {
        return Some(MailboxRole::Inbox);
    }
    for attr in attrs {
        match attr.to_ascii_lowercase().as_str() {
            "\\sent" => return Some(MailboxRole::Sent),
            "\\drafts" => return Some(MailboxRole::Drafts),
            "\\trash" => return Some(MailboxRole::Trash),
            "\\junk" => return Some(MailboxRole::Junk),
            "\\archive" => return Some(MailboxRole::Archive),
            _ => {}
        }
    }
    None
}

fn split_parent(
    full: &str,
    delimiter: &str,
    selectable: &BTreeSet<&str>,
) -> (Option<MailboxId>, String) {
    if !delimiter.is_empty() {
        if let Some((prefix, leaf)) = full.rsplit_once(delimiter) {
            if selectable.contains(prefix) {
                if let Ok(parent) = MailboxId::new(prefix) {
                    return (Some(parent), leaf.to_string());
                }
            }
            if !leaf.is_empty() {
                return (None, leaf.to_string());
            }
        }
    }
    (None, full.to_string())
}

/// Maps IMAP `FLAGS` to Posthaste [`Keyword`]s, ignoring `\Deleted` and `\Recent`.
pub(crate) fn imap_flags_to_keywords(flags: &[FlagFetch<'_>]) -> (BTreeSet<Keyword>, bool) {
    let mut keywords = BTreeSet::new();
    let mut deleted = false;
    for flag in flags {
        let FlagFetch::Flag(inner) = flag else {
            continue;
        };
        match inner {
            Flag::Seen => {
                keywords.insert(Keyword::SEEN);
            }
            Flag::Flagged => {
                keywords.insert(Keyword::FLAGGED);
            }
            Flag::Answered => {
                keywords.insert(Keyword::ANSWERED);
            }
            Flag::Draft => {
                keywords.insert(Keyword::DRAFT);
            }
            Flag::Deleted => {
                deleted = true;
            }
            other => {
                let raw = other.to_string();
                if raw.eq_ignore_ascii_case("\\Forwarded") {
                    keywords.insert(Keyword::FORWARDED);
                } else if !raw.starts_with('\\') {
                    if let Ok(kw) = Keyword::new(&raw) {
                        keywords.insert(kw);
                    }
                }
            }
        }
    }
    (keywords, deleted)
}

/// Maps a Posthaste [`Keyword`] to the IMAP flag token sent in `UID STORE ±FLAGS`.
pub(crate) fn keyword_to_imap_flag(keyword: &Keyword) -> &str {
    match keyword {
        Keyword::System(SystemKeyword::Seen) => "\\Seen",
        Keyword::System(SystemKeyword::Flagged) => "\\Flagged",
        Keyword::System(SystemKeyword::Answered) => "\\Answered",
        Keyword::System(SystemKeyword::Draft) => "\\Draft",
        Keyword::System(SystemKeyword::Forwarded) => "$Forwarded",
        Keyword::Other(other) => other.as_str(),
    }
}

/// Parsed fields of one Gmail `FETCH` item list.
pub(crate) struct ParsedMessage {
    pub id: ProviderId,
    pub fact: Fact<ProviderId, MessageState>,
    pub meta: MessageMeta,
    pub version: Version,
}

/// Parses one untagged `FETCH` item list into a versioned `Fact` and `MessageMeta`.
/// Returns `None` if the message is marked `\Deleted` or lacks `X-GM-MSGID`.
pub(crate) fn parse_fetched_message(
    items: &[MessageDataItem<'_>],
    folder_mailbox: Option<&MailboxId>,
    fallback_modseq: u64,
    layout: &FolderLayout,
) -> Option<ParsedMessage> {
    let mut gmail_msgid: Option<u64> = None;
    let mut gmail_thrid: Option<u64> = None;
    let mut modseq: Option<u64> = None;
    let mut labels: Vec<String> = Vec::new();
    let mut flags: Vec<FlagFetch<'_>> = Vec::new();
    let mut size: u64 = 0;
    let mut has_attachment = false;
    let mut raw_headers: Option<&[u8]> = None;

    for item in items {
        match item {
            MessageDataItem::GmailMessageId(id) => gmail_msgid = Some(*id),
            MessageDataItem::GmailThreadId(id) => gmail_thrid = Some(*id),
            MessageDataItem::ModSeq(m) => modseq = Some(m.get()),
            MessageDataItem::GmailLabels(list) => {
                labels = list.iter().map(|l| l.as_ref().to_string()).collect();
            }
            MessageDataItem::Flags(list) => flags.clone_from(list),
            MessageDataItem::Rfc822Size(s) => size = u64::from(*s),
            MessageDataItem::BodyStructure(bs) => {
                has_attachment = body_structure_has_attachment(bs);
            }
            MessageDataItem::Rfc822Header(nstr) => {
                raw_headers = nstr.0.as_ref().map(|s| s.as_ref());
            }
            _ => {}
        }
    }

    let (keywords, deleted) = imap_flags_to_keywords(&flags);
    if deleted {
        return None;
    }

    let msgid = gmail_msgid?;
    let id = ProviderId::new(msgid.to_string()).ok()?;
    let thread_id = ThreadId::new(gmail_thrid.unwrap_or(msgid).to_string()).ok()?;
    let blob_id = BlobId::new(format!("gm:{msgid}")).ok()?;
    let version = Version(modseq.unwrap_or(fallback_modseq).max(1));

    let mut mailboxes = BTreeSet::new();
    for label in &labels {
        if let Some(mb_id) = layout.label_to_mailbox(label) {
            mailboxes.insert(mb_id);
        }
    }
    if let Some(extra) = folder_mailbox {
        mailboxes.insert(extra.clone());
    }

    let meta = parse_message_meta(
        raw_headers.unwrap_or(&[]),
        size,
        has_attachment,
        thread_id,
        blob_id,
    );
    let fact = Fact::Present {
        id: id.clone(),
        value: MessageState {
            mailboxes,
            keywords,
        },
        version,
    };

    Some(ParsedMessage {
        id,
        fact,
        meta,
        version,
    })
}

fn parse_message_meta(
    raw_headers: &[u8],
    size: u64,
    has_attachment: bool,
    thread_id: ThreadId,
    blob_id: BlobId,
) -> MessageMeta {
    let parsed = MessageParser::default().parse(raw_headers);
    let Some(msg) = parsed else {
        return MessageMeta {
            subject: String::new(),
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            date: Timestamp::UNIX_EPOCH,
            preview: String::new(),
            size,
            has_attachment,
            thread_id,
            blob_id,
            message_id: None,
            in_reply_to: None,
            authored_local_id: None,
        };
    };

    let date = msg
        .date()
        .and_then(|d| Timestamp::from_unix_timestamp(d.to_timestamp()).ok())
        .unwrap_or(Timestamp::UNIX_EPOCH);
    let message_id = msg
        .message_id()
        .map(MessageIdHeader::normalize)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let in_reply_to = msg
        .in_reply_to()
        .as_text()
        .map(MessageIdHeader::normalize)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let authored_local_id = msg
        .header_raw("X-Posthaste-Draft-Id")
        .map(str::trim)
        .and_then(|s| LocalId::new(s).ok());

    MessageMeta {
        subject: msg.subject().unwrap_or_default().to_string(),
        from: format_addr_list(msg.from()),
        to: format_addr_list(msg.to()),
        cc: format_addr_list(msg.cc()),
        bcc: format_addr_list(msg.bcc()),
        reply_to: format_addr_list(msg.reply_to()),
        date,
        preview: String::new(),
        size,
        has_attachment,
        thread_id,
        blob_id,
        message_id,
        in_reply_to,
        authored_local_id,
    }
}

fn format_addr_list(address: Option<&Address<'_>>) -> Vec<String> {
    let Some(address) = address else {
        return Vec::new();
    };
    address
        .iter()
        .filter_map(|addr| {
            let email = addr.address.as_deref().map(str::trim).unwrap_or("");
            let name = addr.name.as_deref().map(str::trim).unwrap_or("");
            match (name.is_empty(), email.is_empty()) {
                (true, true) => None,
                (true, false) => Some(email.to_string()),
                (false, true) => Some(name.to_string()),
                (false, false) => Some(format!("{name} <{email}>")),
            }
        })
        .collect()
}

fn body_structure_has_attachment(bs: &BodyStructure<'_>) -> bool {
    match bs {
        BodyStructure::Single {
            body,
            extension_data,
        } => {
            let is_attachment = extension_data
                .as_ref()
                .and_then(|ext| ext.tail.as_ref())
                .and_then(|disp| disp.disposition.as_ref())
                .is_some_and(|(kind, _)| kind.as_ref().eq_ignore_ascii_case(b"attachment"));
            let has_name = body
                .basic
                .parameter_list
                .iter()
                .any(|(k, _)| k.as_ref().eq_ignore_ascii_case(b"name"));
            let non_text = matches!(
                &body.specific,
                SpecificFields::Basic { r#type, .. } if !r#type.as_ref().eq_ignore_ascii_case(b"text")
            );
            is_attachment || has_name || non_text
        }
        BodyStructure::Multi { bodies, .. } => {
            bodies.as_ref().iter().any(body_structure_has_attachment)
        }
    }
}

/// Inserts a parsed message into the dedup map, keeping the highest version if
/// a message appeared in more than one folder during a concurrent move.
pub(crate) fn merge_pulled_message(
    out: &mut BTreeMap<ProviderId, (Fact<ProviderId, MessageState>, MessageMeta, Version)>,
    parsed: ParsedMessage,
) {
    match out.get(&parsed.id) {
        Some((_, _, existing)) if *existing > parsed.version => {}
        _ => {
            out.insert(parsed.id, (parsed.fact, parsed.meta, parsed.version));
        }
    }
}
