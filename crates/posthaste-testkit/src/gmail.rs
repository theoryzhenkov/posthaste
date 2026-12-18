//! A managed mock Gmail IMAP + SMTP server fixture for end-to-end
//! provider-wire tests.
//!
//! [`GmailImapFixture`] spawns a stateful, multi-connection mock Gmail IMAP
//! server (plus a permissive SMTP submission endpoint) on loopback ports. It
//! answers the full command set the mail kernel's Gmail adapter
//! (`posthaste-gmail`) drives, so an account-against-the-fixture -> driver ->
//! kernel store -> view test exercises the Gmail path end to end with no real
//! server.
//!
//! The server holds a shared [`MailModel`] (behind a mutex) modeling Gmail's
//! **label** semantics: one message store where each message carries a label
//! set and a flag set, and mailboxes are views over labels — `INBOX` is the
//! `\Inbox` label, `[Gmail]/Starred` is `\Starred`, a custom label is the
//! mailbox of the same name, and `[Gmail]/All Mail` is every live message not
//! in Trash/Spam (drafts included, as on real Gmail). Commands are modeled
//! Gmail-faithfully:
//!
//! - `UID SEARCH` honors `UNDELETED`, `X-GM-MSGID <n>` (including `OR`
//!   chains), and `X-GM-RAW "rfc822msgid:<id>"` — the adapter's locate and
//!   sent-ensure probes.
//! - `UID FETCH` returns exactly the requested data items (`UID`, `FLAGS`,
//!   `MODSEQ`, `RFC822.SIZE`, `RFC822.HEADER`, `X-GM-MSGID`, `X-GM-THRID`,
//!   `X-GM-LABELS`; `BODYSTRUCTURE` is not modeled and is omitted), and a
//!   `(CHANGEDSINCE <modseq>)` modifier narrows it to the CONDSTORE delta.
//! - `UID STORE ±X-GM-LABELS (...)` adds/removes labels (removing `\Inbox`
//!   == archive) and `UID STORE ±FLAGS (...)` adds/removes flags; both
//!   advance the MODSEQ of the messages they change and answer with an
//!   untagged `FETCH (UID <n> MODSEQ (<m>))` per message (RFC 7162).
//!   `\Deleted` is tracked per selected mailbox and has no visible effect
//!   on its own — exactly real Gmail.
//! - `UID EXPUNGE` of a `\Deleted`-marked message removes the selected
//!   mailbox's label (expunge-from-INBOX == archive); expunging from All Mail,
//!   Trash, Spam, or Drafts deletes the message permanently.
//! - `UID COPY`/`UID MOVE` add the target mailbox's label; copying or moving
//!   into Trash/Spam **strips every other label** (real Gmail does this), so a
//!   trashed message leaves INBOX/All Mail/Starred immediately.
//! - SMTP submissions are recorded and, with Gmail semantics, auto-placed in
//!   Sent (real Gmail SMTP does this; a client `APPEND` would be the classic
//!   duplicate).
//!
//! Every label or flag change advances the account-global MODSEQ, so the next
//! pull observes mutations through the real CONDSTORE delta path
//! (`EXAMINE ... (CONDSTORE)` -> `UID FETCH 1:* (...) (CHANGEDSINCE <modseq>)`),
//! and tests can assert the exact wire commands the adapter issued via
//! [`GmailImapFixture::commands`].
//!
//! Scope: [`GmailImapFixture::start_condstore_only`] is Gmail-faithful — real
//! Gmail advertises `CONDSTORE` but never `QRESYNC`.
//! [`GmailImapFixture::start`] additionally advertises `QRESYNC` and answers
//! the RFC 7162 `VANISHED` fetch modifier (only when the client uses it; the
//! modifier is rejected with `BAD` when QRESYNC is not advertised).
//! [`GmailImapFixture::start_generic_uidplus`] and
//! [`GmailImapFixture::start_generic_without_uidplus`] are plain-IMAP
//! personalities (no Gmail extensions, no label stripping): the Gmail adapter
//! must refuse them at connect time. No variant advertises `IDLE`. Plain
//! `EXPUNGE` and `CLOSE` are answered with `BAD` on purpose: an adapter must
//! never issue the RFC 4315 mailbox-wide expunge, and a regression fails
//! loudly here. Mailbox management (`CREATE`/`RENAME`/`DELETE`) is not
//! modeled and is likewise answered with `BAD`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use posthaste_domain_model::{
    AccountTransportSettings, ImapTransportSettings, ProviderAuthKind, ProviderHint, SecretKind,
    SecretRef, SmtpTransportSettings, TransportSecurity,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Capabilities the QRESYNC-capable Gmail mock advertises. Deliberately omits
/// `IDLE` (see module docs): with no IDLE the gateway skips the background push
/// stream and syncs only on the explicit trigger.
const GMAIL_QRESYNC_CAPS: &str = "IMAP4rev1 CONDSTORE QRESYNC X-GM-EXT-1 UIDPLUS MOVE ENABLE";

/// Gmail-faithful capabilities: real Gmail advertises `CONDSTORE` (never
/// QRESYNC), `UIDPLUS`, and `MOVE`.
const GMAIL_CONDSTORE_ONLY_CAPS: &str = "IMAP4rev1 CONDSTORE X-GM-EXT-1 UIDPLUS MOVE ENABLE";

/// A plain IMAP server with UIDPLUS but no MOVE and no Gmail extensions — the
/// copy+`UID EXPUNGE` move path.
const GENERIC_UIDPLUS_CAPS: &str = "IMAP4rev1 UIDPLUS ENABLE";

/// A minimal IMAP server without UIDPLUS — pins the mark-`\Deleted`-only
/// removal fallback (no `UID EXPUNGE` available, plain EXPUNGE forbidden).
const GENERIC_BASIC_CAPS: &str = "IMAP4rev1 ENABLE";

/// Which server personality a fixture models.
#[derive(Clone, Copy)]
struct ServerFlavor {
    caps: &'static str,
    /// Gmail label semantics: X-GM-LABELS served on FETCH, Trash/Spam strips
    /// other labels on COPY/MOVE.
    gmail: bool,
}

impl ServerFlavor {
    fn qresync(&self) -> bool {
        self.caps.contains("QRESYNC")
    }
}

/// The mailbox's stable UIDVALIDITY (never changes within a fixture's life).
const UID_VALIDITY: u32 = 7;

/// The baseline (sync 1) INBOX message's observable fields. Kept as constants so
/// tests can assert against the same values the mock serves.
pub const SEEDED_SUBJECT: &str = "Quarterly numbers";
pub const SEEDED_FROM_EMAIL: &str = "alice@example.test";
/// The seeded message's `X-GM-MSGID` — its stable provider id in the kernel.
pub const SEEDED_GMAIL_MSGID: u64 = 1278455344230334865;
/// The Gmail labels served on the seeded message (system + one custom).
pub const SEEDED_LABELS: &[&str] = &["\\Inbox", "\\Starred", "Project Alpha"];

/// The mailbox names the mock LISTs and models membership for.
pub const MAILBOX_INBOX: &str = "INBOX";
pub const MAILBOX_ALL_MAIL: &str = "[Gmail]/All Mail";
pub const MAILBOX_STARRED: &str = "[Gmail]/Starred";
pub const MAILBOX_TRASH: &str = "[Gmail]/Trash";
pub const MAILBOX_SPAM: &str = "[Gmail]/Spam";
pub const MAILBOX_DRAFTS: &str = "[Gmail]/Drafts";
pub const MAILBOX_SENT: &str = "[Gmail]/Sent Mail";
/// The custom-label mailbox the seeded message carries (see [`SEEDED_LABELS`]).
pub const MAILBOX_PROJECT_ALPHA: &str = "Project Alpha";

/// Mailboxes whose membership the model tracks (the rest are always empty).
const MODELED_MAILBOXES: &[&str] = &[
    MAILBOX_INBOX,
    MAILBOX_ALL_MAIL,
    MAILBOX_STARRED,
    MAILBOX_TRASH,
    MAILBOX_SPAM,
    MAILBOX_DRAFTS,
    MAILBOX_SENT,
    MAILBOX_PROJECT_ALPHA,
];

/// The Gmail label whose presence puts a message in a mailbox view (a custom
/// label is the mailbox of the same name). All Mail has no label — membership
/// there is implicit (every live non-Trash/Spam message).
fn label_for_mailbox(mailbox: &str) -> Option<&'static str> {
    if mailbox.eq_ignore_ascii_case(MAILBOX_INBOX) {
        return Some("\\Inbox");
    }
    match mailbox {
        MAILBOX_STARRED => Some("\\Starred"),
        MAILBOX_TRASH => Some("\\Trash"),
        MAILBOX_SPAM => Some("\\Spam"),
        MAILBOX_DRAFTS => Some("\\Draft"),
        MAILBOX_SENT => Some("\\Sent"),
        MAILBOX_PROJECT_ALPHA => Some(MAILBOX_PROJECT_ALPHA),
        _ => None,
    }
}

/// The modeled mailbox view a label puts a message in, if any.
fn mailbox_for_label(label: &str) -> Option<&'static str> {
    MODELED_MAILBOXES
        .iter()
        .copied()
        .find(|mailbox| label_for_mailbox(mailbox) == Some(label))
}

/// One message in the mock server's single (Gmail-style) message store.
#[derive(Clone)]
struct MockMessage {
    uid: u32,
    gmail_msgid: u64,
    gmail_thrid: u64,
    subject: String,
    /// The MODSEQ at which this message last changed (delivered or relabeled).
    modseq: u64,
    /// The Gmail label set (drives mailbox-view membership).
    labels: BTreeSet<String>,
    /// The IMAP flags/keywords set on the message (`\Seen`, `\Flagged`,
    /// `\Draft`, ...), account-global like real Gmail. `\Deleted` is not
    /// held here: it is folder-scoped, see `deleted_in`.
    flags: BTreeSet<String>,
    /// Mailboxes in which `\Deleted` is currently set (per-mailbox, like real
    /// IMAP: the flag is folder-scoped on Gmail).
    deleted_in: BTreeSet<String>,
    /// The RFC822 header block served on header FETCHes. Synthesized for
    /// seeded/delivered messages; the literal client bytes for APPENDed and
    /// SMTP-submitted messages (so e.g. `X-Posthaste-Draft-Id` round-trips).
    header: String,
}

impl MockMessage {
    fn in_mailbox(&self, mailbox: &str) -> bool {
        if mailbox == MAILBOX_ALL_MAIL {
            // Gmail's All Mail: every live message except Trash/Spam
            // (drafts included).
            return !self.labels.contains("\\Trash") && !self.labels.contains("\\Spam");
        }
        label_for_mailbox(mailbox)
            .map(|label| self.labels.contains(label))
            .unwrap_or(false)
    }

    /// Apply a flag `STORE`. `\Deleted` is folder-scoped (tracked for
    /// `mailbox` only) and never counts as a change; returns whether any
    /// other flag changed.
    fn store_flags(&mut self, mailbox: &str, store: &StoreCommand) -> bool {
        let (deleted, values): (Vec<String>, Vec<String>) = store
            .values
            .iter()
            .cloned()
            .partition(|flag| flag.eq_ignore_ascii_case("\\Deleted"));
        match (store.op, deleted.is_empty()) {
            (StoreOp::Remove, false) | (StoreOp::Replace, true) => {
                self.deleted_in.remove(mailbox);
            }
            (StoreOp::Add | StoreOp::Replace, false) => {
                self.deleted_in.insert(mailbox.to_string());
            }
            (StoreOp::Add | StoreOp::Remove, true) => {}
        }
        let before = self.flags.clone();
        store.op.apply(&mut self.flags, &values);
        before != self.flags
    }
}

/// How a `UID STORE` combines its values with the current set.
#[derive(Clone, Copy)]
enum StoreOp {
    Add,
    Remove,
    Replace,
}

impl StoreOp {
    fn apply(self, set: &mut BTreeSet<String>, values: &[String]) {
        match self {
            Self::Add => set.extend(values.iter().cloned()),
            Self::Remove => {
                for value in values {
                    set.remove(value);
                }
            }
            Self::Replace => *set = values.iter().cloned().collect(),
        }
    }
}

/// Which message attribute a `UID STORE` addresses.
#[derive(Clone, Copy)]
enum StoreItem {
    Flags,
    Labels,
}

/// A parsed `UID STORE <set> [+-]<FLAGS|X-GM-LABELS>[.SILENT] (<values>)`.
struct StoreCommand {
    op: StoreOp,
    item: StoreItem,
    values: Vec<String>,
}

impl StoreCommand {
    /// Parses the data item and value list of a `UID STORE` command line;
    /// `None` for an item the mock does not model.
    fn parse(cmd: &str) -> Option<Self> {
        let item = cmd.split_whitespace().nth(4)?.to_ascii_uppercase();
        let (op, name) = match item.as_bytes().first()? {
            b'+' => (StoreOp::Add, &item[1..]),
            b'-' => (StoreOp::Remove, &item[1..]),
            _ => (StoreOp::Replace, item.as_str()),
        };
        let item = match name.trim_end_matches(".SILENT") {
            "FLAGS" => StoreItem::Flags,
            "X-GM-LABELS" => StoreItem::Labels,
            _ => return None,
        };
        // The value list follows the data item: everything after its token.
        let values = cmd
            .splitn(6, ' ')
            .nth(5)
            .map(parse_value_list)
            .unwrap_or_default();
        Some(Self { op, item, values })
    }
}

/// Splits an IMAP value list (`(\Inbox "Project Alpha")`, or one bare value)
/// into its atoms and unescaped quoted strings.
fn parse_value_list(raw: &str) -> Vec<String> {
    let inner = raw.trim();
    let inner = inner.strip_prefix('(').unwrap_or(inner);
    let inner = inner.strip_suffix(')').unwrap_or(inner);
    let mut values = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(&next) = chars.peek() {
        if next.is_whitespace() {
            chars.next();
            continue;
        }
        let mut value = String::new();
        if next == '"' {
            chars.next();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' => break,
                    '\\' => value.extend(chars.next()),
                    other => value.push(other),
                }
            }
        } else {
            while let Some(ch) = chars.next_if(|ch| !ch.is_whitespace()) {
                value.push(ch);
            }
        }
        values.push(value);
    }
    values
}

/// The synthesized header block for seeded/delivered messages (the shape the
/// fixture always served before APPEND support carried real client bytes).
fn synthesized_header(subject: &str, uid: u32) -> String {
    format!(
        "From: Alice <{SEEDED_FROM_EMAIL}>\r\nSubject: {subject}\r\nMessage-ID: <uid{uid}@example.test>\r\n\r\n"
    )
}

/// The header block (up to and including the blank line) of raw RFC822 bytes.
fn raw_header_block(raw: &[u8]) -> String {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// The (unfolded, single-line) value of `name:` in a raw header block.
fn header_value(header: &str, name: &str) -> Option<String> {
    header.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// The mock server's mutable state, shared across all connection handlers.
struct MailModel {
    highest_modseq: u64,
    next_uid: u32,
    /// Messages currently present anywhere on the server.
    live: Vec<MockMessage>,
    /// Per-mailbox (mailbox name, modseq, uid) removals since the baseline, so
    /// a `CHANGEDSINCE` delta returns only the relevant removals per mailbox.
    vanished: Vec<(String, u64, u32)>,
    /// How many `UID FETCH ... (CHANGEDSINCE ...)` commands the server has
    /// answered — lets a test prove the CONDSTORE/QRESYNC delta path was taken
    /// rather than a full re-snapshot.
    changedsince_fetches: usize,
    /// How many header-bearing FETCH responses the server has served (one per
    /// message per mailbox) — lets a test prove a delta sync fetched exactly
    /// the changed messages' headers and nothing else.
    header_fetches: usize,
    /// Every command line received, prefixed with the connection's selected
    /// mailbox (`-` before any SELECT) — the wire-assertion log.
    commands: Vec<String>,
    /// Raw RFC5322 payloads accepted over the mock SMTP endpoint, in order.
    smtp_submissions: Vec<Vec<u8>>,
}

impl MailModel {
    /// The baseline: one message (UID 1, MODSEQ 100), HIGHESTMODSEQ 100. The
    /// Gmail flavor seeds it with [`SEEDED_LABELS`] (INBOX + Starred + a custom
    /// label — so it also lives in All Mail and [Gmail]/Starred); the generic
    /// flavor seeds `\Inbox` only.
    fn baseline(gmail: bool) -> Self {
        let labels: BTreeSet<String> = if gmail {
            SEEDED_LABELS
                .iter()
                .map(|label| label.to_string())
                .collect()
        } else {
            BTreeSet::from(["\\Inbox".to_string()])
        };
        Self {
            highest_modseq: 100,
            next_uid: 2,
            live: vec![MockMessage {
                uid: 1,
                gmail_msgid: SEEDED_GMAIL_MSGID,
                gmail_thrid: 1266894439832287888,
                subject: SEEDED_SUBJECT.to_string(),
                modseq: 100,
                labels,
                flags: BTreeSet::new(),
                deleted_in: BTreeSet::new(),
                header: synthesized_header(SEEDED_SUBJECT, 1),
            }],
            vanished: Vec::new(),
            changedsince_fetches: 0,
            header_fetches: 0,
            commands: Vec::new(),
            smtp_submissions: Vec::new(),
        }
    }

    fn members(&self, mailbox: &str) -> Vec<&MockMessage> {
        self.live
            .iter()
            .filter(|message| message.in_mailbox(mailbox))
            .collect()
    }

    /// Record per-mailbox vanished entries for every modeled mailbox `message`
    /// currently belongs to (used when a message leaves the server entirely).
    fn record_vanished_everywhere(&mut self, index: usize, modseq: u64) {
        let uid = self.live[index].uid;
        let mailboxes: Vec<String> = MODELED_MAILBOXES
            .iter()
            .filter(|mailbox| self.live[index].in_mailbox(mailbox))
            .map(|mailbox| mailbox.to_string())
            .collect();
        for mailbox in mailboxes {
            self.vanished.push((mailbox, modseq, uid));
        }
    }

    /// Expunge every live message and deliver one new message (labels
    /// `\Inbox`), advancing the mailbox MODSEQ. Returns the new message's UID.
    fn vanish_all_and_deliver(&mut self, subject: &str) -> u32 {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        for index in 0..self.live.len() {
            self.record_vanished_everywhere(index, modseq);
        }
        self.live.clear();
        self.push_message(subject, modseq)
    }

    /// Deliver one new message (advancing MODSEQ) without expunging anything —
    /// the "a sibling arrived during sync" case. Returns the new UID.
    fn deliver(&mut self, subject: &str) -> u32 {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        self.push_message(subject, modseq)
    }

    fn push_message(&mut self, subject: &str, modseq: u64) -> u32 {
        self.push_labeled(subject, modseq, &["\\Inbox"], &[])
    }

    /// Deliver one new draft (labels `\Draft`, flag `\Draft`), advancing
    /// MODSEQ — a draft another client saved on the provider. Returns its UID.
    fn deliver_draft(&mut self, subject: &str) -> u32 {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        self.push_labeled(subject, modseq, &["\\Draft"], &["\\Draft"])
    }

    fn push_labeled(&mut self, subject: &str, modseq: u64, labels: &[&str], flags: &[&str]) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.live.push(MockMessage {
            uid,
            gmail_msgid: 1278455344230330000 + u64::from(uid),
            gmail_thrid: 1266894439832280000 + u64::from(uid),
            subject: subject.to_string(),
            modseq,
            labels: labels.iter().map(|label| (*label).to_string()).collect(),
            flags: flags.iter().map(|flag| (*flag).to_string()).collect(),
            deleted_in: BTreeSet::new(),
            header: synthesized_header(subject, uid),
        });
        uid
    }

    /// Store raw client-supplied RFC5322 bytes as a new message labeled into
    /// `mailbox` (IMAP `APPEND`, and the Gmail-SMTP auto-placed Sent copy),
    /// advancing the MODSEQ. Returns the new UID.
    fn append_raw(&mut self, mailbox: &str, raw: &[u8]) -> u32 {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        let uid = self.next_uid;
        self.next_uid += 1;
        let header = raw_header_block(raw);
        let subject = header_value(&header, "Subject").unwrap_or_default();
        let labels: BTreeSet<String> = label_for_mailbox(mailbox)
            .into_iter()
            .map(|label| label.to_string())
            .collect();
        // A message APPENDed into Drafts is a draft: Gmail sets `\Draft`.
        let flags: BTreeSet<String> = (mailbox == MAILBOX_DRAFTS)
            .then(|| "\\Draft".to_string())
            .into_iter()
            .collect();
        self.live.push(MockMessage {
            uid,
            gmail_msgid: 1278455344230330000 + u64::from(uid),
            gmail_thrid: 1266894439832280000 + u64::from(uid),
            subject,
            modseq,
            labels,
            flags,
            deleted_in: BTreeSet::new(),
            header,
        });
        uid
    }

    /// Expunge every live message (advancing the mailbox MODSEQ) without
    /// delivering anything — the pure-removal case a CONDSTORE-only delta must
    /// detect through UID reconciliation (zero header bytes).
    fn expunge_all(&mut self) {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        for index in 0..self.live.len() {
            self.record_vanished_everywhere(index, modseq);
        }
        self.live.clear();
    }

    /// The UIDs that left `mailbox` strictly after `since_modseq` (the
    /// `VANISHED (EARLIER)` set of a QRESYNC delta).
    fn vanished_since(&self, mailbox: &str, since_modseq: u64) -> Vec<u32> {
        self.vanished
            .iter()
            .filter(|(name, modseq, _)| name == mailbox && *modseq > since_modseq)
            .map(|(_, _, uid)| *uid)
            .collect()
    }

    /// `UID STORE <uids> <op><item> (<values>)` in `mailbox`: add, remove, or
    /// replace flags or Gmail labels on the selected mailbox's members.
    ///
    /// A message whose flags or labels actually change takes the next MODSEQ
    /// (one bump per command); a removed label also records the message as
    /// vanished from that label's mailbox view. `\Deleted` is the exception:
    /// it is tracked per selected mailbox and does not advance MODSEQ (it has
    /// no visible effect until `UID EXPUNGE`). Returns `(sequence, uid,
    /// modseq)` for every addressed member, changed or not, for the untagged
    /// `FETCH` responses.
    fn store(&mut self, mailbox: &str, uids: &[u32], store: &StoreCommand) -> Vec<(u32, u32, u64)> {
        let next_modseq = self.highest_modseq + 1;
        let targets: Vec<(u32, u32)> = self
            .members(mailbox)
            .iter()
            .enumerate()
            .filter(|(_, message)| uids.contains(&message.uid))
            .map(|(index, message)| ((index + 1) as u32, message.uid))
            .collect();
        let mut vanished = Vec::new();
        let mut answers = Vec::with_capacity(targets.len());
        for (seq, uid) in targets {
            let Some(message) = self.live.iter_mut().find(|message| message.uid == uid) else {
                continue;
            };
            let changed = match store.item {
                StoreItem::Flags => message.store_flags(mailbox, store),
                StoreItem::Labels => {
                    let before = message.labels.clone();
                    store.op.apply(&mut message.labels, &store.values);
                    for label in before.difference(&message.labels) {
                        if let Some(view) = mailbox_for_label(label) {
                            vanished.push((view.to_string(), next_modseq, uid));
                        }
                    }
                    before != message.labels
                }
            };
            if changed {
                message.modseq = next_modseq;
            }
            answers.push((seq, uid, message.modseq));
        }
        if answers.iter().any(|(_, _, modseq)| *modseq == next_modseq) {
            self.highest_modseq = next_modseq;
        }
        self.vanished.extend(vanished);
        answers
    }

    /// `UID EXPUNGE <uids>` in `mailbox`, Gmail-faithfully: expunging a
    /// `\Deleted`-marked message from a label mailbox removes that label only
    /// (expunge-from-INBOX == archive; the message stays in All Mail);
    /// expunging from All Mail, Trash, Spam, or Drafts deletes it permanently
    /// (a Gmail draft exists only as a draft — discarding it removes the
    /// message everywhere). Returns the (sequence, uid) pairs expunged.
    fn uid_expunge(&mut self, mailbox: &str, uids: &[u32]) -> Vec<(u32, u32)> {
        let targets: Vec<u32> = self
            .members(mailbox)
            .into_iter()
            .filter(|m| uids.contains(&m.uid) && m.deleted_in.contains(mailbox))
            .map(|m| m.uid)
            .collect();
        if targets.is_empty() {
            return Vec::new();
        }
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        let mut expunged = Vec::new();
        for uid in targets {
            let seq = self
                .members(mailbox)
                .iter()
                .position(|m| m.uid == uid)
                .map(|index| (index + 1) as u32)
                .unwrap_or(1);
            let index = self
                .live
                .iter()
                .position(|m| m.uid == uid)
                .expect("expunge target is live");
            let permanent = matches!(
                mailbox,
                MAILBOX_ALL_MAIL | MAILBOX_TRASH | MAILBOX_SPAM | MAILBOX_DRAFTS
            );
            if permanent {
                self.record_vanished_everywhere(index, modseq);
                self.live.remove(index);
            } else {
                let message = &mut self.live[index];
                if let Some(label) = label_for_mailbox(mailbox) {
                    message.labels.remove(label);
                }
                message.deleted_in.remove(mailbox);
                message.modseq = modseq;
                self.vanished.push((mailbox.to_string(), modseq, uid));
            }
            expunged.push((seq, uid));
        }
        expunged
    }

    /// `UID COPY`-into semantics: add the target mailbox's label. With Gmail
    /// semantics, copying into Trash or Spam strips every other label (real
    /// Gmail removes a trashed message from INBOX/All Mail/Starred itself).
    fn add_to_mailbox(&mut self, uids: &[u32], target: &str, gmail: bool) {
        self.highest_modseq += 1;
        let modseq = self.highest_modseq;
        let strip = gmail && matches!(target, MAILBOX_TRASH | MAILBOX_SPAM);
        for index in 0..self.live.len() {
            if !uids.contains(&self.live[index].uid) {
                continue;
            }
            if strip {
                let uid = self.live[index].uid;
                let left: Vec<String> = MODELED_MAILBOXES
                    .iter()
                    .filter(|mailbox| **mailbox != target && self.live[index].in_mailbox(mailbox))
                    .map(|mailbox| mailbox.to_string())
                    .collect();
                for mailbox in left {
                    self.vanished.push((mailbox, modseq, uid));
                }
                self.live[index].labels.clear();
                self.live[index].deleted_in.clear();
            }
            if let Some(label) = label_for_mailbox(target) {
                self.live[index].labels.insert(label.to_string());
            }
            self.live[index].modseq = modseq;
        }
    }

    /// `UID MOVE` semantics: [`MailModel::add_to_mailbox`] plus removal from
    /// the source mailbox (already implied when Gmail stripping applied).
    fn move_to_mailbox(&mut self, source: &str, uids: &[u32], target: &str, gmail: bool) {
        self.add_to_mailbox(uids, target, gmail);
        let modseq = self.highest_modseq;
        for message in &mut self.live {
            if uids.contains(&message.uid) && message.in_mailbox(source) {
                if let Some(label) = label_for_mailbox(source) {
                    message.labels.remove(label);
                    message.modseq = modseq;
                    self.vanished
                        .push((source.to_string(), modseq, message.uid));
                }
            }
        }
    }
}

/// A disposable mock Gmail IMAP server bound to a loopback port.
///
/// The server task is aborted on drop. Use [`GmailImapFixture::imap_transport`]
/// to wire an `ImapSmtp` account against it.
pub struct GmailImapFixture {
    port: u16,
    smtp_port: u16,
    server: JoinHandle<()>,
    smtp_server: JoinHandle<()>,
    state: Arc<Mutex<MailModel>>,
    provider: ProviderHint,
}

impl GmailImapFixture {
    /// Bind a loopback port and start the mock server's accept loop with the
    /// baseline mailboxes (one Gmail-labeled message), advertising CONDSTORE +
    /// QRESYNC (the QRESYNC-delta coverage variant).
    pub async fn start() -> Self {
        Self::start_with_flavor(
            ServerFlavor {
                caps: GMAIL_QRESYNC_CAPS,
                gmail: true,
            },
            ProviderHint::Gmail,
        )
        .await
    }

    /// Like [`GmailImapFixture::start`], but Gmail-faithful: advertises
    /// CONDSTORE **without** QRESYNC (real Gmail never advertises QRESYNC), so
    /// re-syncs must take the executor's CONDSTORE-only delta path.
    pub async fn start_condstore_only() -> Self {
        Self::start_with_flavor(
            ServerFlavor {
                caps: GMAIL_CONDSTORE_ONLY_CAPS,
                gmail: true,
            },
            ProviderHint::Gmail,
        )
        .await
    }

    /// A plain IMAP server (no Gmail extensions, no label stripping) with
    /// UIDPLUS but without MOVE — drives the generic copy + `UID EXPUNGE`
    /// non-simple move path.
    pub async fn start_generic_uidplus() -> Self {
        Self::start_with_flavor(
            ServerFlavor {
                caps: GENERIC_UIDPLUS_CAPS,
                gmail: false,
            },
            ProviderHint::Generic,
        )
        .await
    }

    /// A plain IMAP server without UIDPLUS — pins the removal fallback
    /// (mark `\Deleted` only; no `UID EXPUNGE`, and never plain EXPUNGE).
    pub async fn start_generic_without_uidplus() -> Self {
        Self::start_with_flavor(
            ServerFlavor {
                caps: GENERIC_BASIC_CAPS,
                gmail: false,
            },
            ProviderHint::Generic,
        )
        .await
    }

    async fn start_with_flavor(flavor: ServerFlavor, provider: ProviderHint) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock gmail imap");
        let port = listener.local_addr().expect("mock gmail addr").port();
        let smtp_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock gmail smtp");
        let smtp_port = smtp_listener.local_addr().expect("mock smtp addr").port();
        let state = Arc::new(Mutex::new(MailModel::baseline(flavor.gmail)));
        let server = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(handle_connection(stream, Arc::clone(&state), flavor));
                }
            })
        };
        let smtp_server = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                while let Ok((stream, _)) = smtp_listener.accept().await {
                    tokio::spawn(handle_smtp_connection(stream, Arc::clone(&state), flavor));
                }
            })
        };
        Self {
            port,
            smtp_port,
            server,
            smtp_server,
            state,
            provider,
        }
    }

    /// The loopback port the mock IMAP server is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The loopback port the mock SMTP submission endpoint is listening on.
    pub fn smtp_port(&self) -> u16 {
        self.smtp_port
    }

    /// How many messages `mailbox` currently holds on the mock server
    /// (label-model membership) — e.g. the exactly-one-Sent-copy assertion.
    pub fn mailbox_message_count(&self, mailbox: &str) -> usize {
        self.state
            .lock()
            .expect("mail model mutex")
            .members(mailbox)
            .len()
    }

    /// The subjects of the messages `mailbox` currently holds, in UID order —
    /// e.g. asserting the single Sent copy is the message that was sent.
    pub fn mailbox_subjects(&self, mailbox: &str) -> Vec<String> {
        self.state
            .lock()
            .expect("mail model mutex")
            .members(mailbox)
            .iter()
            .map(|message| message.subject.clone())
            .collect()
    }

    /// How many raw messages the mock SMTP endpoint has accepted.
    pub fn smtp_submission_count(&self) -> usize {
        self.state
            .lock()
            .expect("mail model mutex")
            .smtp_submissions
            .len()
    }

    /// Expunge the current message(s) and deliver a new one with `subject`,
    /// advancing the mailbox MODSEQ. The next pull observes the delivery as a
    /// `CHANGEDSINCE` delta and the expunge at its next complete listing.
    /// Returns the new message's UID.
    pub fn vanish_inbox_and_deliver(&self, subject: &str) -> u32 {
        self.state
            .lock()
            .expect("mail model mutex")
            .vanish_all_and_deliver(subject)
    }

    /// Deliver one new message into INBOX (advancing MODSEQ) without expunging
    /// anything — the next pull observes it as a `CHANGEDSINCE`-delta sibling
    /// arrival. Returns the new message's UID.
    pub fn deliver_additional(&self, subject: &str) -> u32 {
        self.state
            .lock()
            .expect("mail model mutex")
            .deliver(subject)
    }

    /// Deliver one new draft into Drafts (label and flag `\Draft`, advancing
    /// MODSEQ) — a draft some other client saved on the provider. Returns its
    /// UID.
    pub fn deliver_draft(&self, subject: &str) -> u32 {
        self.state
            .lock()
            .expect("mail model mutex")
            .deliver_draft(subject)
    }

    /// The UID of the live message with `subject`, if exactly one exists.
    pub fn uid_of_subject(&self, subject: &str) -> Option<u32> {
        let model = self.state.lock().expect("mail model mutex");
        let mut matches = model.live.iter().filter(|m| m.subject == subject);
        let first = matches.next()?;
        matches.next().is_none().then_some(first.uid)
    }

    /// The `X-GM-MSGID` of the live message with `uid` — its provider id in
    /// the kernel.
    pub fn gmail_msgid(&self, uid: u32) -> Option<u64> {
        self.with_message(uid, |message| message.gmail_msgid)
    }

    /// The Gmail labels currently on the message with `uid` (empty if it is
    /// gone).
    pub fn message_labels(&self, uid: u32) -> BTreeSet<String> {
        self.with_message(uid, |message| message.labels.clone())
            .unwrap_or_default()
    }

    /// The IMAP flags currently on the message with `uid`, `\Deleted`
    /// excluded (empty if it is gone).
    pub fn message_flags(&self, uid: u32) -> BTreeSet<String> {
        self.with_message(uid, |message| message.flags.clone())
            .unwrap_or_default()
    }

    fn with_message<T>(&self, uid: u32, read: impl FnOnce(&MockMessage) -> T) -> Option<T> {
        let model = self.state.lock().expect("mail model mutex");
        model.live.iter().find(|m| m.uid == uid).map(read)
    }

    /// Expunge every live message (advancing MODSEQ) without delivering
    /// anything — the next listing pull must observe the removal while
    /// fetching zero headers.
    pub fn expunge_inbox(&self) {
        self.state.lock().expect("mail model mutex").expunge_all();
    }

    /// How many `CHANGEDSINCE` (CONDSTORE-delta) fetches the server has
    /// answered. A test asserts this advanced to prove the delta path — not a
    /// full re-snapshot — drove a re-pull.
    pub fn changedsince_fetch_count(&self) -> usize {
        self.state
            .lock()
            .expect("mail model mutex")
            .changedsince_fetches
    }

    /// How many header-bearing FETCH responses (one per message per fetch)
    /// the server has served across all pulls. The zero-refetch gate: a
    /// no-change re-pull must leave this untouched, and a delta must advance it
    /// by exactly the number of changed messages.
    pub fn header_fetch_count(&self) -> usize {
        self.state.lock().expect("mail model mutex").header_fetches
    }

    /// Every command line the server received, prefixed with the connection's
    /// selected mailbox at the time (`-` before any SELECT), e.g.
    /// `INBOX: a5 UID EXPUNGE 1`. The wire-assertion log for mutation tests.
    pub fn commands(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mail model mutex")
            .commands
            .clone()
    }

    /// Whether the message with `uid` is currently a member of `mailbox` on
    /// the mock server (label-model membership).
    pub fn mailbox_contains_uid(&self, mailbox: &str, uid: u32) -> bool {
        self.state
            .lock()
            .expect("mail model mutex")
            .members(mailbox)
            .iter()
            .any(|message| message.uid == uid)
    }

    /// Whether the message with `uid` is marked `\Deleted` in `mailbox` (the
    /// unexpunged-residual observation for the non-UIDPLUS fallback).
    pub fn is_marked_deleted_in(&self, mailbox: &str, uid: u32) -> bool {
        self.state
            .lock()
            .expect("mail model mutex")
            .live
            .iter()
            .any(|message| message.uid == uid && message.deleted_in.contains(mailbox))
    }

    /// The provider personality this fixture models (`Gmail` for the Gmail
    /// flavors, `Generic` for the plain-IMAP flavors) — the hint an account
    /// config built against this fixture should carry.
    pub fn provider(&self) -> ProviderHint {
        self.provider.clone()
    }

    /// The account username the mock authenticates (any password accepted;
    /// tests conventionally use [`GmailImapFixture::password`]).
    pub fn username(&self) -> String {
        "dev@gmail.example".to_string()
    }

    /// The password tests use against this mock (it accepts any).
    pub fn password(&self) -> String {
        "app-password".to_string()
    }

    /// The `ImapSmtp` account transport pointed at this mock (IMAP + SMTP
    /// submission, both plain loopback).
    pub fn imap_transport(&self) -> AccountTransportSettings {
        AccountTransportSettings {
            provider: self.provider.clone(),
            auth: ProviderAuthKind::Password,
            base_url: None,
            username: Some(self.username()),
            secret_ref: Some(SecretRef {
                kind: SecretKind::Env,
                key: "POSTHASTE_UNUSED".to_string(),
            }),
            imap: Some(ImapTransportSettings {
                host: "127.0.0.1".to_string(),
                port: self.port,
                security: TransportSecurity::Plain,
            }),
            smtp: Some(SmtpTransportSettings {
                host: "127.0.0.1".to_string(),
                port: self.smtp_port,
                security: TransportSecurity::Plain,
            }),
        }
    }
}

impl Drop for GmailImapFixture {
    fn drop(&mut self) {
        self.server.abort();
        self.smtp_server.abort();
    }
}

/// Run the mock Gmail IMAP server on fixed ports indefinitely — the
/// long-running dev-provider counterpart to [`GmailImapFixture::start`]. Serves
/// IMAP on `imap_port` and a tiny HTTP control surface on `control_port`:
///
/// ```text
/// curl -XPOST 'http://127.0.0.1:<control_port>/deliver?subject=Hello'
/// curl -XPOST 'http://127.0.0.1:<control_port>/vanish?subject=Replaced'
/// ```
///
/// so a developer can drive deliveries/expunges against a live account and watch
/// the next sync take the QRESYNC delta path (`VANISHED` + a changed `FETCH`).
pub async fn serve(imap_port: u16, control_port: u16) -> std::io::Result<()> {
    let flavor = ServerFlavor {
        caps: GMAIL_QRESYNC_CAPS,
        gmail: true,
    };
    let state = Arc::new(Mutex::new(MailModel::baseline(true)));
    let imap = TcpListener::bind(("127.0.0.1", imap_port)).await?;
    let control = TcpListener::bind(("127.0.0.1", control_port)).await?;
    eprintln!(
        "mock-gmail: IMAP 127.0.0.1:{imap_port}  control http://127.0.0.1:{control_port} (POST /deliver?subject= , /vanish?subject=)"
    );
    let imap_state = Arc::clone(&state);
    let imap_loop = tokio::spawn(async move {
        while let Ok((stream, _)) = imap.accept().await {
            tokio::spawn(handle_connection(stream, Arc::clone(&imap_state), flavor));
        }
    });
    let control_loop = tokio::spawn(async move {
        while let Ok((stream, _)) = control.accept().await {
            tokio::spawn(handle_control(stream, Arc::clone(&state)));
        }
    });
    let _ = tokio::join!(imap_loop, control_loop);
    Ok(())
}

/// Minimal HTTP control surface: parse the request line, drive the mail model,
/// reply 200. Just enough for `curl` to trigger a delivery or an expunge.
async fn handle_control(stream: tokio::net::TcpStream, state: Arc<Mutex<MailModel>>) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    // e.g. "POST /deliver?subject=Hello HTTP/1.1"
    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let subject = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("subject="))
        .map(|value| value.replace('+', " "))
        .unwrap_or_else(|| "Dev message".to_string());
    let body = {
        let mut model = state.lock().expect("mail model mutex");
        match route {
            "/deliver" => format!("delivered uid {}\n", model.deliver(&subject)),
            "/vanish" => format!(
                "vanished + delivered uid {}\n",
                model.vanish_all_and_deliver(&subject)
            ),
            _ => "routes: POST /deliver?subject= , POST /vanish?subject=\n".to_string(),
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = writer.write_all(response.as_bytes()).await;
}

/// Handle one client connection for the full discovery + sync + mutation
/// command set, reading the shared [`MailModel`] so SEARCH / FETCH / STATUS /
/// STORE / EXPUNGE / COPY / MOVE answer the model's current state, and tracking
/// the selected mailbox per connection.
async fn handle_connection(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<MailModel>>,
    flavor: ServerFlavor,
) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut selected: Option<String> = None;
    let caps = flavor.caps;

    if !send(
        &mut writer,
        &format!("* OK [CAPABILITY {caps}] mock-gmail ready\r\n"),
    )
    .await
    {
        return;
    }

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let cmd = line.trim_end_matches(['\r', '\n']).to_string();
        {
            let mut model = state.lock().expect("mail model mutex");
            model
                .commands
                .push(format!("{}: {}", selected.as_deref().unwrap_or("-"), cmd));
        }
        let upper = cmd.to_ascii_uppercase();
        let mut parts = cmd.split_whitespace();
        let tag = parts.next().unwrap_or("A1").to_string();
        let verb = parts.next().unwrap_or("").to_ascii_uppercase();

        let ok = match verb.as_str() {
            "CAPABILITY" => {
                send(&mut writer, &format!("* CAPABILITY {caps}\r\n")).await
                    && send(&mut writer, &format!("{tag} OK CAPABILITY completed\r\n")).await
            }
            "AUTHENTICATE" => {
                // SASL: accept any mechanism. Issue a continuation if no inline
                // initial response, then read+discard the client's response.
                let _mechanism = parts.next();
                let inline = parts.next().is_some();
                if !inline {
                    if !send(&mut writer, "+ \r\n").await {
                        break;
                    }
                    let mut resp = String::new();
                    if reader.read_line(&mut resp).await.is_err() {
                        break;
                    }
                }
                send(&mut writer, &format!("{tag} OK AUTHENTICATE completed\r\n")).await
            }
            "LOGIN" => send(&mut writer, &format!("{tag} OK LOGIN completed\r\n")).await,
            "ENABLE" => {
                // RFC 7162/5161: acknowledge QRESYNC (so the gateway uses the
                // VANISHED delta path) only when this server variant supports
                // it; an unsupported capability is silently absent from the
                // ENABLED response.
                let mut ok = true;
                if flavor.qresync() && upper.contains("QRESYNC") {
                    ok = send(&mut writer, "* ENABLED QRESYNC\r\n").await;
                }
                ok && send(&mut writer, &format!("{tag} OK ENABLE completed\r\n")).await
            }
            "NOOP" | "ID" => send(&mut writer, &format!("{tag} OK {verb} completed\r\n")).await,
            "LIST" => send_list(&mut writer, &tag).await,
            "STATUS" => {
                // Preflight the gateway issues on a re-sync to decide
                // skip-unchanged. Report the current MODSEQ/count so a mailbox
                // that changed since the last sync is correctly re-fetched.
                let name = normalized_mailbox(mailbox_arg(&cmd));
                let (messages, highest_modseq, next_uid) = {
                    let model = state.lock().expect("mail model mutex");
                    mailbox_status(&model, &name)
                };
                send(
                    &mut writer,
                    &format!(
                        "* STATUS \"{name}\" (MESSAGES {messages} UIDNEXT {next_uid} UIDVALIDITY {UID_VALIDITY} HIGHESTMODSEQ {highest_modseq})\r\n"
                    ),
                )
                .await
                    && send(&mut writer, &format!("{tag} OK STATUS completed\r\n")).await
            }
            "SELECT" | "EXAMINE" => {
                let name = normalized_mailbox(mailbox_arg(&cmd));
                let (exists, highest_modseq, next_uid) = {
                    let model = state.lock().expect("mail model mutex");
                    mailbox_status(&model, &name)
                };
                selected = Some(name);
                send_select(&mut writer, &tag, &verb, exists, highest_modseq, next_uid).await
            }
            "UID" => {
                let sub = parts.next().unwrap_or("").to_ascii_uppercase();
                let mailbox = selected.clone().unwrap_or_default();
                match sub.as_str() {
                    "SEARCH" => {
                        let hits = {
                            let model = state.lock().expect("mail model mutex");
                            search_hits(&model, &mailbox, &cmd)
                        };
                        let line = if hits.is_empty() {
                            "* SEARCH\r\n".to_string()
                        } else {
                            format!("* SEARCH {}\r\n", hits.join(" "))
                        };
                        send(&mut writer, &line).await
                            && send(&mut writer, &format!("{tag} OK SEARCH completed\r\n")).await
                    }
                    "FETCH" => send_fetch(&mut writer, &tag, &cmd, &mailbox, &state, flavor).await,
                    "STORE" => {
                        let uids = uid_set_arg(&cmd, &state);
                        let answers = StoreCommand::parse(&cmd).map(|store| {
                            state
                                .lock()
                                .expect("mail model mutex")
                                .store(&mailbox, &uids, &store)
                        });
                        let condstore = caps.contains("CONDSTORE");
                        send_store_answers(&mut writer, &tag, answers, condstore).await
                    }
                    "EXPUNGE" => {
                        let uids = uid_set_arg(&cmd, &state);
                        let expunged = state
                            .lock()
                            .expect("mail model mutex")
                            .uid_expunge(&mailbox, &uids);
                        let mut ok = true;
                        for (seq, _uid) in expunged {
                            ok = ok && send(&mut writer, &format!("* {seq} EXPUNGE\r\n")).await;
                        }
                        ok && send(&mut writer, &format!("{tag} OK EXPUNGE completed\r\n")).await
                    }
                    "COPY" | "MOVE" => {
                        let uids = uid_set_arg(&cmd, &state);
                        let target = normalized_mailbox(trailing_mailbox_arg(&cmd));
                        {
                            let mut model = state.lock().expect("mail model mutex");
                            if sub == "MOVE" {
                                model.move_to_mailbox(&mailbox, &uids, &target, flavor.gmail);
                            } else {
                                model.add_to_mailbox(&uids, &target, flavor.gmail);
                            }
                        }
                        send(&mut writer, &format!("{tag} OK {sub} completed\r\n")).await
                    }
                    other => {
                        send(
                            &mut writer,
                            &format!("{tag} BAD unsupported UID {other}\r\n"),
                        )
                        .await
                    }
                }
            }
            "APPEND" => {
                // `tag APPEND <mailbox> (<flags>) {N}` — reply with the literal
                // continuation, read exactly N raw bytes (+ the trailing CRLF),
                // store the message, and (under UIDPLUS) report APPENDUID. Both
                // the draft-save path and the generic-provider Sent copy land
                // here.
                let mailbox = normalized_mailbox(mailbox_arg(&cmd));
                let Some(size) = literal_size_arg(&cmd) else {
                    let _ = send(
                        &mut writer,
                        &format!("{tag} BAD APPEND without a literal\r\n"),
                    )
                    .await;
                    continue;
                };
                // The caps never advertise LITERAL+, so the literal is always
                // synchronizing: issue the continuation before reading.
                if !send(&mut writer, "+ Ready for literal data\r\n").await {
                    break;
                }
                let mut raw = vec![0_u8; size];
                if reader.read_exact(&mut raw).await.is_err() {
                    break;
                }
                let mut trailer = String::new();
                if reader.read_line(&mut trailer).await.is_err() {
                    break;
                }
                let uid = state
                    .lock()
                    .expect("mail model mutex")
                    .append_raw(&mailbox, &raw);
                let status = if caps.contains("UIDPLUS") {
                    format!("{tag} OK [APPENDUID {UID_VALIDITY} {uid}] APPEND completed\r\n")
                } else {
                    format!("{tag} OK APPEND completed\r\n")
                };
                send(&mut writer, &status).await
            }
            "LOGOUT" => {
                let _ = send(&mut writer, "* BYE mock-gmail signing off\r\n").await;
                let _ = send(&mut writer, &format!("{tag} OK LOGOUT completed\r\n")).await;
                break;
            }
            // Deliberately BAD: the adapter must never issue the RFC 4315
            // mailbox-wide expunge (plain EXPUNGE / CLOSE) — it would sweep
            // other clients' `\Deleted` messages. A regression fails loudly.
            other => send(&mut writer, &format!("{tag} BAD unsupported {other}\r\n")).await,
        };
        if !ok {
            break;
        }
    }
}

/// Handle one mock SMTP submission session: a permissive ESMTP endpoint that
/// accepts any AUTH and one or more MAIL/RCPT/DATA transactions. Accepted
/// payloads are recorded on the model; with Gmail semantics the message is
/// additionally auto-placed into the Sent mailbox (real Gmail SMTP does this —
/// the client APPENDing its own copy is exactly the classic duplicate the
/// per-provider Sent-copy gate must prevent). Generic flavors record only, so
/// the Sent copy exists solely if the client APPENDs it.
async fn handle_smtp_connection(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<MailModel>>,
    flavor: ServerFlavor,
) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    if !send(&mut writer, "220 mock-gmail-smtp ESMTP ready\r\n").await {
        return;
    }
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let cmd = line.trim_end_matches(['\r', '\n']);
        let upper = cmd.to_ascii_uppercase();
        let ok = if upper.starts_with("EHLO") || upper.starts_with("HELO") {
            send(
                &mut writer,
                "250-mock-gmail-smtp\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n",
            )
            .await
        } else if upper.starts_with("AUTH") {
            // Accept anything. A mechanism without an inline initial response
            // gets one continuation whose reply is read and discarded.
            if cmd.split_whitespace().nth(2).is_none() {
                if !send(&mut writer, "334 \r\n").await {
                    break;
                }
                let mut response = String::new();
                if reader.read_line(&mut response).await.is_err() {
                    break;
                }
            }
            send(&mut writer, "235 2.7.0 Authentication successful\r\n").await
        } else if upper.starts_with("MAIL") || upper.starts_with("RCPT") {
            send(&mut writer, "250 2.1.0 Ok\r\n").await
        } else if upper.starts_with("DATA") {
            if !send(&mut writer, "354 End data with <CR><LF>.<CR><LF>\r\n").await {
                break;
            }
            let mut raw: Vec<u8> = Vec::new();
            loop {
                let mut data_line = String::new();
                match reader.read_line(&mut data_line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let trimmed = data_line.trim_end_matches(['\r', '\n']);
                if trimmed == "." {
                    break;
                }
                // Undo SMTP dot-stuffing (RFC 5321 §4.5.2).
                let unstuffed = trimmed
                    .strip_prefix('.')
                    .filter(|_| trimmed.starts_with(".."));
                raw.extend_from_slice(unstuffed.unwrap_or(trimmed).as_bytes());
                raw.extend_from_slice(b"\r\n");
            }
            {
                let mut model = state.lock().expect("mail model mutex");
                if flavor.gmail {
                    // Real Gmail auto-places SMTP-submitted mail in Sent.
                    model.append_raw(MAILBOX_SENT, &raw);
                }
                model.smtp_submissions.push(raw);
            }
            send(&mut writer, "250 2.0.0 Ok: accepted\r\n").await
        } else if upper.starts_with("QUIT") {
            let _ = send(&mut writer, "221 2.0.0 Bye\r\n").await;
            break;
        } else if upper.starts_with("RSET") || upper.starts_with("NOOP") {
            send(&mut writer, "250 2.0.0 Ok\r\n").await
        } else {
            send(&mut writer, "502 5.5.2 Command not implemented\r\n").await
        };
        if !ok {
            break;
        }
    }
}

/// The mock's per-mailbox STATUS/SELECT numbers. Modeled mailboxes share the
/// server-wide HIGHESTMODSEQ (Gmail's modseq is account-global); unmodeled
/// mailboxes are permanently empty at MODSEQ 1 so skip-unchanged applies.
fn mailbox_status(model: &MailModel, mailbox: &str) -> (u32, u64, u32) {
    if MODELED_MAILBOXES
        .iter()
        .any(|name| name.eq_ignore_ascii_case(mailbox))
    {
        (
            model.members(mailbox).len() as u32,
            model.highest_modseq,
            model.next_uid,
        )
    } else {
        (0, 1, 1)
    }
}

/// The UIDs `UID SEARCH` answers for the selected mailbox. Criteria the
/// kernel's Gmail adapter uses are honored (and ANDed): `UNDELETED` excludes
/// `\Deleted`-marked members, `X-GM-MSGID <n>` (any number of them, as in an
/// `OR` chain) keeps only those Gmail message ids, and `X-GM-RAW
/// "rfc822msgid:<id>"` keeps only messages with that `Message-ID`. Any other
/// criterion is ignored.
fn search_hits(model: &MailModel, mailbox: &str, cmd: &str) -> Vec<String> {
    let upper = cmd.to_ascii_uppercase();
    let tokens: Vec<&str> = upper.split_whitespace().collect();
    let undeleted = tokens.contains(&"UNDELETED");
    let by_msgid = tokens.contains(&"X-GM-MSGID");
    let msgids: Vec<u64> = tokens
        .windows(2)
        .filter(|pair| pair[0] == "X-GM-MSGID")
        .filter_map(|pair| pair[1].trim_matches(['(', ')']).parse().ok())
        .collect();
    let message_id = rfc822msgid_criterion(cmd);
    model
        .members(mailbox)
        .iter()
        .filter(|m| !(undeleted && m.deleted_in.contains(mailbox)))
        .filter(|m| !by_msgid || msgids.contains(&m.gmail_msgid))
        .filter(|m| {
            message_id.as_deref().is_none_or(|wanted| {
                header_value(&m.header, "Message-ID")
                    .is_some_and(|value| value.trim_matches(['<', '>']) == wanted)
            })
        })
        .map(|m| m.uid.to_string())
        .collect()
}

/// The `<id>` of an `X-GM-RAW "rfc822msgid:<id>"` search criterion, without
/// angle brackets.
fn rfc822msgid_criterion(cmd: &str) -> Option<String> {
    const KEY: &str = "rfc822msgid:";
    let start = cmd.to_ascii_lowercase().find(KEY)? + KEY.len();
    let value: String = cmd[start..]
        .chars()
        .take_while(|ch| *ch != '"' && !ch.is_whitespace())
        .collect();
    Some(value.trim_matches(['<', '>']).to_string())
}

/// The data items one `UID FETCH` asked for (UID is always returned).
#[derive(Clone, Copy)]
struct FetchItems {
    flags: bool,
    modseq: bool,
    size: bool,
    header: bool,
    body: bool,
    gmail_msgid: bool,
    gmail_thrid: bool,
    gmail_labels: bool,
}

impl FetchItems {
    /// Parses the data-item list of `<tag> UID FETCH <set> <items> [(modifiers)]`.
    /// `MODSEQ` is implied by a `CHANGEDSINCE` modifier (RFC 7162); the Gmail
    /// items are served only by the Gmail flavor. Items the mock does not
    /// model (`BODYSTRUCTURE`, ...) are omitted from the response.
    fn parse(upper_cmd: &str, gmail: bool) -> Self {
        let items = upper_cmd.splitn(5, ' ').nth(4).unwrap_or("");
        let items = match items.strip_prefix('(') {
            Some(list) => list.split(')').next().unwrap_or(list),
            None => items.split_whitespace().next().unwrap_or(""),
        };
        let has = |name: &str| items.split_whitespace().any(|item| item == name);
        Self {
            flags: has("FLAGS"),
            modseq: has("MODSEQ") || upper_cmd.contains("CHANGEDSINCE"),
            size: has("RFC822.SIZE"),
            header: has("RFC822.HEADER"),
            body: has("BODY.PEEK[]") || has("BODY[]"),
            gmail_msgid: gmail && has("X-GM-MSGID"),
            gmail_thrid: gmail && has("X-GM-THRID"),
            gmail_labels: gmail && has("X-GM-LABELS"),
        }
    }
}

/// Answer a `UID FETCH` with exactly the requested data items for the
/// selected mailbox's members in the UID set. A `CHANGEDSINCE` modifier
/// (CONDSTORE delta) narrows the answer to the messages changed after that
/// MODSEQ. Every header-bearing response (`RFC822.HEADER` requested) is
/// counted, so tests can prove a pull fetched only what changed.
///
/// VANISHED fidelity (RFC 7162): `* VANISHED (EARLIER)` responses are emitted
/// ONLY when the client used the `VANISHED` fetch modifier — a plain
/// CONDSTORE `CHANGEDSINCE` fetch never carries unsolicited VANISHED data —
/// and the modifier itself is rejected with `BAD` when the server variant does
/// not advertise QRESYNC.
async fn send_fetch(
    writer: &mut (impl AsyncWriteExt + Unpin),
    tag: &str,
    cmd: &str,
    mailbox: &str,
    state: &Arc<Mutex<MailModel>>,
    flavor: ServerFlavor,
) -> bool {
    let upper_cmd = cmd.to_ascii_uppercase();
    let wants_vanished = upper_cmd.contains("VANISHED");
    if wants_vanished && !flavor.qresync() {
        // RFC 7162: the VANISHED fetch modifier requires QRESYNC to be
        // enabled; a CONDSTORE-only server rejects it.
        return send(writer, &format!("{tag} BAD VANISHED requires QRESYNC\r\n")).await;
    }
    let items = FetchItems::parse(&upper_cmd, flavor.gmail);
    let requested = uid_set_arg(cmd, state);
    let since = parse_changedsince(&upper_cmd);

    let (messages, vanished): (Vec<(u32, MockMessage)>, Vec<u32>) = {
        let mut model = state.lock().expect("mail model mutex");
        let messages: Vec<(u32, MockMessage)> = model
            .members(mailbox)
            .into_iter()
            .enumerate()
            .filter(|(_, m)| requested.contains(&m.uid))
            .filter(|(_, m)| since.is_none_or(|since| m.modseq > since))
            .map(|(index, m)| ((index + 1) as u32, m.clone()))
            .collect();
        let vanished = match since {
            Some(since) => {
                model.changedsince_fetches += 1;
                model.vanished_since(mailbox, since)
            }
            None => Vec::new(),
        };
        if items.header {
            model.header_fetches += messages.len();
        }
        (messages, vanished)
    };

    if wants_vanished && !vanished.is_empty() {
        let uids = vanished
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        // Real Gmail (RFC 7162) sends VANISHED with NO leading sequence
        // number; the forked imap-codec decodes this standard form.
        if !send(writer, &format!("* VANISHED (EARLIER) {uids}\r\n")).await {
            return false;
        }
    }
    for (seq, message) in &messages {
        if !write_bytes(writer, &encode_fetch(*seq, message, mailbox, items)).await {
            return false;
        }
    }
    send(writer, &format!("{tag} OK FETCH completed\r\n")).await
}

/// Extract the `CHANGEDSINCE <n>` value from an uppercased FETCH command, if any.
fn parse_changedsince(upper_cmd: &str) -> Option<u64> {
    let after = upper_cmd.split("CHANGEDSINCE").nth(1)?;
    after
        .split_whitespace()
        .next()?
        .trim_matches([')', '('])
        .parse()
        .ok()
}

/// Answer a `UID STORE`: `BAD` for a data item the mock does not model
/// (`answers` is `None`), otherwise `OK` — preceded, on a CONDSTORE server, by
/// one untagged `FETCH (UID <n> MODSEQ (<m>))` per stored message, which RFC
/// 7162 requires even for `.SILENT`.
async fn send_store_answers(
    writer: &mut (impl AsyncWriteExt + Unpin),
    tag: &str,
    answers: Option<Vec<(u32, u32, u64)>>,
    condstore: bool,
) -> bool {
    let Some(answers) = answers else {
        return send(
            writer,
            &format!("{tag} BAD unsupported STORE data item\r\n"),
        )
        .await;
    };
    if condstore {
        for (seq, uid, modseq) in answers {
            let line = format!("* {seq} FETCH (UID {uid} MODSEQ ({modseq}))\r\n");
            if !send(writer, &line).await {
                return false;
            }
        }
    }
    send(writer, &format!("{tag} OK STORE completed\r\n")).await
}

async fn send(writer: &mut (impl AsyncWriteExt + Unpin), line: &str) -> bool {
    writer.write_all(line.as_bytes()).await.is_ok()
}

async fn write_bytes(writer: &mut (impl AsyncWriteExt + Unpin), bytes: &[u8]) -> bool {
    writer.write_all(bytes).await.is_ok()
}

/// Extract the mailbox argument from a `STATUS "<name>" (...)` / `SELECT
/// <name>` command, falling back to the first bare token after the verb.
fn mailbox_arg(cmd: &str) -> &str {
    if let Some(start) = cmd.find('"') {
        if let Some(end) = cmd[start + 1..].find('"') {
            return &cmd[start + 1..start + 1 + end];
        }
    }
    cmd.split_whitespace().nth(2).unwrap_or("INBOX")
}

/// Extract the trailing mailbox argument of `UID COPY <set> <mailbox>` /
/// `UID MOVE <set> <mailbox>` (quoted or bare).
fn trailing_mailbox_arg(cmd: &str) -> &str {
    if let Some(start) = cmd.find('"') {
        if let Some(end) = cmd[start + 1..].find('"') {
            return &cmd[start + 1..start + 1 + end];
        }
    }
    cmd.split_whitespace().nth(4).unwrap_or("INBOX")
}

/// Extract the trailing literal size of an `APPEND ... {N}` / `{N+}` command.
fn literal_size_arg(cmd: &str) -> Option<usize> {
    cmd.rsplit('{')
        .next()?
        .trim_end()
        .trim_end_matches('}')
        .trim_end_matches('+')
        .parse()
        .ok()
}

/// Fold mailbox-name case for INBOX (case-insensitive per RFC 3501); other
/// names are matched verbatim as LISTed.
fn normalized_mailbox(name: &str) -> String {
    if name.eq_ignore_ascii_case("INBOX") {
        MAILBOX_INBOX.to_string()
    } else {
        name.to_string()
    }
}

/// Parse a UID sequence set (`1`, `1:3`, `1,4:*`, `1:*`) against the model's
/// current UID space.
fn uid_set_arg(cmd: &str, state: &Arc<Mutex<MailModel>>) -> Vec<u32> {
    let max_uid = {
        let model = state.lock().expect("mail model mutex");
        model.next_uid.saturating_sub(1)
    };
    let Some(spec) = cmd.split_whitespace().nth(3) else {
        return Vec::new();
    };
    let mut uids = Vec::new();
    for part in spec.split(',') {
        let (from, to) = match part.split_once(':') {
            Some((from, to)) => (from, to),
            None => (part, part),
        };
        let from: u32 = if from == "*" {
            max_uid
        } else {
            from.parse().unwrap_or(0)
        };
        let to: u32 = if to == "*" {
            max_uid
        } else {
            to.parse().unwrap_or(0)
        };
        for uid in from.min(to)..=from.max(to) {
            if uid > 0 && !uids.contains(&uid) {
                uids.push(uid);
            }
        }
    }
    uids
}

async fn send_list(writer: &mut (impl AsyncWriteExt + Unpin), tag: &str) -> bool {
    for (attrs, name) in [
        ("\\Inbox", "INBOX"),
        // Real Gmail's `[Gmail]` is a non-selectable hierarchy node.
        ("\\Noselect \\HasChildren", "[Gmail]"),
        ("\\All \\HasNoChildren", MAILBOX_ALL_MAIL),
        ("\\Drafts \\HasNoChildren", MAILBOX_DRAFTS),
        ("\\Flagged \\HasNoChildren", MAILBOX_STARRED),
        ("\\Junk \\HasNoChildren", MAILBOX_SPAM),
        ("\\Trash \\HasNoChildren", MAILBOX_TRASH),
        ("\\Sent \\HasNoChildren", MAILBOX_SENT),
        ("\\HasNoChildren", MAILBOX_PROJECT_ALPHA),
    ] {
        if !send(writer, &format!("* LIST ({attrs}) \"/\" \"{name}\"\r\n")).await {
            return false;
        }
    }
    send(writer, &format!("{tag} OK LIST completed\r\n")).await
}

async fn send_select(
    writer: &mut (impl AsyncWriteExt + Unpin),
    tag: &str,
    verb: &str,
    exists: u32,
    highest_modseq: u64,
    next_uid: u32,
) -> bool {
    send(writer, "* FLAGS (\\Seen \\Flagged \\Deleted)\r\n").await
        && send(
            writer,
            "* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Deleted \\*)]\r\n",
        )
        .await
        && send(writer, &format!("* {exists} EXISTS\r\n")).await
        && send(writer, "* 0 RECENT\r\n").await
        && send(writer, &format!("* OK [UIDVALIDITY {UID_VALIDITY}]\r\n")).await
        && send(writer, &format!("* OK [UIDNEXT {next_uid}]\r\n")).await
        && send(
            writer,
            &format!("* OK [HIGHESTMODSEQ {highest_modseq}]\r\n"),
        )
        .await
        && send(
            writer,
            &format!("{tag} OK [READ-WRITE] {verb} completed\r\n"),
        )
        .await
}

/// Encode one message's FETCH response with the requested data items.
///
/// The error-prone parts — the `RFC822.HEADER` literal and `X-GM-LABELS` —
/// go through the forked `imap-codec` encoder, which quotes multi-word
/// labels itself. `FLAGS` and `MODSEQ` are **spliced in** by hand before the item
/// list's closing paren: the fork's encoder emits `MODSEQ <v>` but its own
/// decoder requires `MODSEQ (<v>)` (RFC 7162), so `MessageDataItem::ModSeq`
/// does not round-trip, and the variant only exists behind a codec feature
/// this crate does not enable. `FLAGS` reports the message's flags plus
/// `\Deleted` when it is marked in the selected `mailbox`.
fn encode_fetch(seq: u32, message: &MockMessage, mailbox: &str, wanted: FetchItems) -> Vec<u8> {
    use imap_codec::encode::Encoder;
    use imap_codec::imap_types::core::{IString, Literal, NString, Vec1};
    use imap_codec::imap_types::fetch::MessageDataItem;
    use imap_codec::imap_types::response::{Data, Response};
    use imap_codec::ResponseCodec;
    use std::num::NonZeroU32;

    let mut items = vec![MessageDataItem::Uid(
        NonZeroU32::new(message.uid).expect("nonzero uid"),
    )];
    if wanted.size {
        items.push(MessageDataItem::Rfc822Size(512));
    }
    if wanted.header {
        items.push(MessageDataItem::Rfc822Header(NString(Some(
            IString::Literal(
                Literal::try_from(message.header.clone().into_bytes()).expect("header literal"),
            ),
        ))));
    }
    if wanted.gmail_msgid {
        items.push(MessageDataItem::GmailMessageId(message.gmail_msgid));
    }
    if wanted.gmail_thrid {
        items.push(MessageDataItem::GmailThreadId(message.gmail_thrid));
    }
    if wanted.gmail_labels {
        items.push(MessageDataItem::GmailLabels(
            message
                .labels
                .iter()
                .map(|label| std::borrow::Cow::from(label.clone()))
                .collect(),
        ));
    }
    let items = Vec1::try_from(items).expect("at least one fetch item");
    let response = Response::Data(Data::Fetch {
        seq: NonZeroU32::new(seq).expect("nonzero seq"),
        items,
    });
    let mut bytes = ResponseCodec::default().encode(&response).dump();
    // The encoded line ends with `)\r\n`: reopen the item list, append the
    // hand-written items, and close it again.
    debug_assert!(bytes.ends_with(b")\r\n"));
    bytes.truncate(bytes.len() - 3);
    if wanted.flags {
        let mut flags: Vec<&str> = message.flags.iter().map(String::as_str).collect();
        if message.deleted_in.contains(mailbox) {
            flags.push("\\Deleted");
        }
        bytes.extend_from_slice(format!(" FLAGS ({})", flags.join(" ")).as_bytes());
    }
    if wanted.modseq {
        bytes.extend_from_slice(format!(" MODSEQ ({})", message.modseq).as_bytes());
    }
    if wanted.body {
        let mut raw = message.header.as_bytes().to_vec();
        if !raw.ends_with(b"\r\n\r\n") {
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(format!("Body for {}\r\n", message.subject).as_bytes());
        bytes.extend_from_slice(format!(" BODY[] {{{}}}\r\n", raw.len()).as_bytes());
        bytes.extend_from_slice(&raw);
    }
    bytes.extend_from_slice(b")\r\n");
    bytes
}
