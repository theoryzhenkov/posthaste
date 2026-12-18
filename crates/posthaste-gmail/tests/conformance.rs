use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthaste_algebra::{Delta, Entry, Fact, MessageState, Version};
use posthaste_gmail::{
    GmailAdapter, GmailAuth, GmailConfig, GmailError, GmailIdleSignal, GmailReader,
    TransportSecurity,
};
use posthaste_kernel::{ingest, IngestInput};
use posthaste_port::{
    Command, Content, ItemOutcome, MailboxOutcome, MailboxRequestId, Outcome, Port, PullError,
    SendOutcome, Tier, Unsent,
};
use posthaste_vocab::{Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const ALL_MAIL: &str = "[Gmail]/All Mail";
const SENT_MAIL: &str = "[Gmail]/Sent Mail";
const DRAFTS: &str = "[Gmail]/Drafts";
const STARRED: &str = "[Gmail]/Starred";
const TRASH: &str = "[Gmail]/Trash";
const SPAM: &str = "[Gmail]/Spam";

#[derive(Clone)]
struct MockMessage {
    uid: u32,
    gm_msgid: u64,
    gm_thrid: u64,
    modseq: u64,
    folder: String, // ALL_MAIL, TRASH, or SPAM
    labels: BTreeSet<String>,
    flags: BTreeSet<String>,
    header: String,
    body: String,
}

#[derive(Clone, Copy)]
enum SmtpFault {
    Reject550,
    Temp451,
    DropAfterData,
}

struct MockGmailState {
    caps: String,
    uid_validity: u32,
    highest_modseq: u64,
    next_uid: u32,
    next_gm_id: u64,
    custom_labels: BTreeSet<String>,
    messages: Vec<MockMessage>,
    imap_commands: Vec<String>,
    smtp_messages: Vec<String>,
    drop_next_store: bool,
    /// Announce `* N EXISTS` right after the `IDLE` continuation.
    idle_push: bool,
    smtp_fault: Option<SmtpFault>,
}

impl MockGmailState {
    fn seeded() -> Self {
        let m1 = MockMessage {
            uid: 1,
            gm_msgid: 100001,
            gm_thrid: 900001,
            modseq: 10,
            folder: ALL_MAIL.to_string(),
            labels: BTreeSet::from(["\\Inbox".to_string(), "Project Alpha".to_string()]),
            flags: BTreeSet::from(["\\Seen".to_string()]),
            header: "From: Alice <alice@example.test>\r\nTo: Bob <bob@example.test>\r\nSubject: Hello Gmail\r\nMessage-ID: <seed-1@example.test>\r\nX-Posthaste-Draft-Id: draft-loc-1\r\nDate: Tue, 01 Dec 2026 10:00:00 +0000\r\n\r\n".to_string(),
            body: String::new(),
        };
        let m2 = MockMessage {
            uid: 2,
            gm_msgid: 100002,
            gm_thrid: 900002,
            modseq: 12,
            folder: TRASH.to_string(),
            labels: BTreeSet::from(["\\Trash".to_string()]),
            flags: BTreeSet::new(),
            header: "From: Carol <carol@example.test>\r\nSubject: Trashed note\r\nMessage-ID: <seed-2@example.test>\r\n\r\n".to_string(),
            body: "Trashed body text\r\n".to_string(),
        };
        Self {
            caps: "IMAP4rev1 CONDSTORE X-GM-EXT-1 UIDPLUS MOVE".to_string(),
            uid_validity: 7,
            highest_modseq: 12,
            next_uid: 3,
            next_gm_id: 200000,
            custom_labels: BTreeSet::from(["Project Alpha".to_string()]),
            messages: vec![m1, m2],
            imap_commands: Vec::new(),
            smtp_messages: Vec::new(),
            drop_next_store: false,
            idle_push: false,
            smtp_fault: None,
        }
    }

    fn bump_modseq(&mut self) -> u64 {
        self.highest_modseq += 1;
        self.highest_modseq
    }
}

struct MockGmailServer {
    imap_port: u16,
    smtp_port: u16,
    state: Arc<Mutex<MockGmailState>>,
}

impl MockGmailServer {
    async fn start() -> Self {
        Self::start_with_state(MockGmailState::seeded()).await
    }

    async fn start_with_state(initial: MockGmailState) -> Self {
        let state = Arc::new(Mutex::new(initial));

        let imap_listener = TcpListener::bind("127.0.0.1:0").await.expect("imap bind");
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_state = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = imap_listener.accept().await {
                let st = imap_state.clone();
                tokio::spawn(async move {
                    let _ = serve_imap(stream, st).await;
                });
            }
        });

        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.expect("smtp bind");
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let smtp_state = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = smtp_listener.accept().await {
                let st = smtp_state.clone();
                tokio::spawn(async move {
                    let _ = serve_smtp(stream, st).await;
                });
            }
        });

        Self {
            imap_port,
            smtp_port,
            state,
        }
    }

    fn config(&self) -> GmailConfig {
        GmailConfig {
            imap_host: "127.0.0.1".to_string(),
            imap_port: self.imap_port,
            imap_security: TransportSecurity::Plain,
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: self.smtp_port,
            smtp_security: TransportSecurity::Plain,
            username: "alice@gmail.test".to_string(),
            secret: "app-password".to_string(),
            auth: GmailAuth::Password,
            sender_email: "alice@gmail.test".to_string(),
            sender_name: Some("Alice".to_string()),
            timeout: Duration::from_secs(5),
            send_timeout: Duration::from_secs(10),
            max_response_bytes: 1024 * 1024,
            max_blob_bytes: 1024 * 1024,
            max_batch: 32,
            pull_page_size: 50,
            listing_interval: 2,
        }
    }
}

async fn serve_imap(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<MockGmailState>>,
) -> Result<(), std::io::Error> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    writer
        .write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN AUTH=XOAUTH2] Mock Gmail Ready\r\n")
        .await?;

    let mut selected_folder: Option<String> = None;

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((tag, rest)) = trimmed.split_once(' ') else {
            continue;
        };
        let rest_upper = rest.to_ascii_uppercase();
        state.lock().unwrap().imap_commands.push(rest.to_string());

        if rest_upper.starts_with("AUTHENTICATE ") {
            writer.write_all(b"+ \r\n").await?;
            let _payload = lines.next_line().await?;
            writer
                .write_all(format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes())
                .await?;
            continue;
        }
        if rest_upper == "CAPABILITY" {
            let caps = state.lock().unwrap().caps.clone();
            writer
                .write_all(
                    format!("* CAPABILITY {caps}\r\n{tag} OK CAPABILITY completed\r\n").as_bytes(),
                )
                .await?;
            continue;
        }
        if rest_upper.starts_with("LIST ") {
            let reply = build_list_response(&state.lock().unwrap(), tag);
            writer.write_all(reply.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("EXAMINE ") || rest_upper.starts_with("SELECT ") {
            let folder = extract_first_quoted(rest).unwrap_or_else(|| "INBOX".to_string());
            selected_folder = Some(folder.clone());
            let (exists, uidv, hms) = {
                let s = state.lock().unwrap();
                let count = s.messages.iter().filter(|m| m.folder == folder).count();
                (count, s.uid_validity, s.highest_modseq)
            };
            let resp = format!(
                "* {exists} EXISTS\r\n* OK [UIDVALIDITY {uidv}] UIDs valid\r\n* OK [HIGHESTMODSEQ {hms}] Highest\r\n{tag} OK [READ-WRITE] Selected\r\n"
            );
            writer.write_all(resp.as_bytes()).await?;
            continue;
        }
        if rest_upper == "IDLE" {
            writer.write_all(b"+ idling\r\n").await?;
            let push = state.lock().unwrap().idle_push;
            if push {
                let exists = state.lock().unwrap().messages.len() + 1;
                writer
                    .write_all(format!("* {exists} EXISTS\r\n").as_bytes())
                    .await?;
            }
            let done = lines.next_line().await?.unwrap_or_default();
            state
                .lock()
                .unwrap()
                .imap_commands
                .push(done.trim().to_string());
            let reply = if done.trim().eq_ignore_ascii_case("DONE") {
                format!("{tag} OK IDLE terminated\r\n")
            } else {
                format!("{tag} BAD expected DONE\r\n")
            };
            writer.write_all(reply.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("UID SEARCH ") {
            let folder = selected_folder.clone().unwrap_or_default();
            let uids = eval_uid_search(
                &state.lock().unwrap(),
                &folder,
                &rest["UID SEARCH ".len()..],
            );
            let list = uids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let line = if list.is_empty() {
                format!("* SEARCH\r\n{tag} OK SEARCH completed\r\n")
            } else {
                format!("* SEARCH {list}\r\n{tag} OK SEARCH completed\r\n")
            };
            writer.write_all(line.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("UID FETCH ") {
            let folder = selected_folder.clone().unwrap_or_default();
            let resp = eval_uid_fetch(
                &state.lock().unwrap(),
                &folder,
                &rest["UID FETCH ".len()..],
                tag,
            );
            writer.write_all(resp.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("UID STORE ") {
            if state.lock().unwrap().drop_next_store {
                state.lock().unwrap().drop_next_store = false;
                return Ok(());
            }
            let folder = selected_folder.clone().unwrap_or_default();
            let resp = eval_uid_store(
                &mut state.lock().unwrap(),
                &folder,
                &rest["UID STORE ".len()..],
                tag,
            );
            writer.write_all(resp.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("UID MOVE ") {
            let folder = selected_folder.clone().unwrap_or_default();
            let resp = eval_uid_move(
                &mut state.lock().unwrap(),
                &folder,
                &rest["UID MOVE ".len()..],
                tag,
            );
            writer.write_all(resp.as_bytes()).await?;
            continue;
        }
        if rest_upper.starts_with("UID EXPUNGE ") {
            let folder = selected_folder.clone().unwrap_or_default();
            let set_str = rest["UID EXPUNGE ".len()..].trim();
            let uids = parse_uid_set(set_str);
            {
                let mut s = state.lock().unwrap();
                s.messages.retain(|m| {
                    !(m.folder == folder && uids.contains(&m.uid) && m.flags.contains("\\Deleted"))
                });
                s.bump_modseq();
            }
            writer
                .write_all(format!("{tag} OK UID EXPUNGE completed\r\n").as_bytes())
                .await?;
            continue;
        }
        if rest_upper == "EXPUNGE" {
            // Plain EXPUNGE is forbidden (RFC 4315): fail loudly.
            writer
                .write_all(format!("{tag} BAD plain EXPUNGE forbidden\r\n").as_bytes())
                .await?;
            continue;
        }
        if rest_upper.starts_with("CREATE ") {
            if let Some(name) = extract_first_quoted(rest) {
                {
                    let mut s = state.lock().unwrap();
                    s.custom_labels.insert(name);
                    s.bump_modseq();
                }
                writer
                    .write_all(format!("{tag} OK CREATE completed\r\n").as_bytes())
                    .await?;
            } else {
                writer
                    .write_all(format!("{tag} BAD syntax\r\n").as_bytes())
                    .await?;
            }
            continue;
        }
        if rest_upper.starts_with("RENAME ") {
            let quoted = extract_all_quoted(rest);
            if quoted.len() == 2 {
                let renamed = {
                    let mut s = state.lock().unwrap();
                    if s.custom_labels.remove(&quoted[0]) {
                        s.custom_labels.insert(quoted[1].clone());
                        s.bump_modseq();
                        true
                    } else {
                        false
                    }
                };
                if renamed {
                    writer
                        .write_all(format!("{tag} OK RENAME completed\r\n").as_bytes())
                        .await?;
                } else {
                    writer
                        .write_all(format!("{tag} NO mailbox not found\r\n").as_bytes())
                        .await?;
                }
            } else {
                writer
                    .write_all(format!("{tag} BAD syntax\r\n").as_bytes())
                    .await?;
            }
            continue;
        }
        if rest_upper.starts_with("DELETE ") {
            if let Some(name) = extract_first_quoted(rest) {
                let deleted = {
                    let mut s = state.lock().unwrap();
                    if s.custom_labels.remove(&name) {
                        s.bump_modseq();
                        true
                    } else {
                        false
                    }
                };
                if deleted {
                    writer
                        .write_all(format!("{tag} OK DELETE completed\r\n").as_bytes())
                        .await?;
                } else {
                    writer
                        .write_all(format!("{tag} NO mailbox not found\r\n").as_bytes())
                        .await?;
                }
            } else {
                writer
                    .write_all(format!("{tag} BAD syntax\r\n").as_bytes())
                    .await?;
            }
            continue;
        }
        writer
            .write_all(format!("{tag} BAD unsupported command: {rest}\r\n").as_bytes())
            .await?;
    }
    Ok(())
}

fn build_list_response(state: &MockGmailState, tag: &str) -> String {
    let mut out = String::new();
    let builtins = [
        ("\\HasNoChildren", "INBOX"),
        ("\\Noselect \\HasChildren", "[Gmail]"),
        ("\\All \\HasNoChildren", ALL_MAIL),
        ("\\Sent \\HasNoChildren", SENT_MAIL),
        ("\\Drafts \\HasNoChildren", DRAFTS),
        ("\\Flagged \\HasNoChildren", STARRED),
        ("\\Trash \\HasNoChildren", TRASH),
        ("\\Junk \\HasNoChildren", SPAM),
    ];
    for (attrs, name) in builtins {
        out.push_str(&format!("* LIST ({attrs}) \"/\" \"{name}\"\r\n"));
    }
    for custom in &state.custom_labels {
        out.push_str(&format!("* LIST (\\HasNoChildren) \"/\" \"{custom}\"\r\n"));
    }
    out.push_str(&format!("{tag} OK LIST completed\r\n"));
    out
}

fn eval_uid_search(state: &MockGmailState, folder: &str, query: &str) -> Vec<u32> {
    let upper = query.to_ascii_uppercase();
    if upper.trim() == "UNDELETED" || upper.trim() == "ALL" {
        return state
            .messages
            .iter()
            .filter(|m| m.folder == folder && !m.flags.contains("\\Deleted"))
            .map(|m| m.uid)
            .collect();
    }
    if upper.contains("X-GM-MSGID") {
        let wanted: BTreeSet<u64> = query
            .split_whitespace()
            .filter_map(|tok| tok.parse::<u64>().ok())
            .collect();
        return state
            .messages
            .iter()
            .filter(|m| m.folder == folder && wanted.contains(&m.gm_msgid))
            .map(|m| m.uid)
            .collect();
    }
    if upper.contains("X-GM-RAW") {
        let needle = extract_first_quoted(query).unwrap_or_default();
        let mid_needle = needle.strip_prefix("rfc822msgid:").unwrap_or(&needle);
        return state
            .messages
            .iter()
            .filter(|m| m.folder == folder && m.header.contains(mid_needle))
            .map(|m| m.uid)
            .collect();
    }
    Vec::new()
}

fn eval_uid_fetch(state: &MockGmailState, folder: &str, args: &str, tag: &str) -> String {
    let (set_part, rest) = args.split_once(' ').unwrap_or((args, ""));
    let uids = if set_part == "1:*" {
        None
    } else {
        Some(parse_uid_set(set_part))
    };
    let since_modseq = rest.find("CHANGEDSINCE ").and_then(|pos| {
        let after = &rest[pos + "CHANGEDSINCE ".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    });
    let upper = rest.to_ascii_uppercase();
    let want_header = upper.contains("RFC822.HEADER");
    let want_full = upper.contains("BODYSTRUCTURE");
    let want_raw = upper.contains("BODY.PEEK[]");

    let mut out = String::new();
    for (idx, msg) in state
        .messages
        .iter()
        .filter(|m| m.folder == folder)
        .enumerate()
    {
        if let Some(set) = &uids {
            if !set.contains(&msg.uid) {
                continue;
            }
        }
        if let Some(since) = since_modseq {
            if msg.modseq <= since {
                continue;
            }
        }
        let seq = idx + 1;
        let flags = msg.flags.iter().cloned().collect::<Vec<_>>().join(" ");
        let labels = msg
            .labels
            .iter()
            .map(|l| {
                if l.starts_with('\\') {
                    l.clone()
                } else {
                    format!("\"{l}\"")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        if want_raw {
            let raw = format!("{}{}", msg.header, msg.body);
            out.push_str(&format!(
                "* {seq} FETCH (UID {} BODY[] {{{}}}\r\n{raw})\r\n",
                msg.uid,
                raw.len()
            ));
        } else if want_full {
            let hdr_len = msg.header.len();
            out.push_str(&format!(
                "* {seq} FETCH (UID {} FLAGS ({flags}) MODSEQ ({}) RFC822.SIZE 512 BODYSTRUCTURE (\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 10 1) X-GM-MSGID {} X-GM-THRID {} X-GM-LABELS ({labels}) RFC822.HEADER {{{hdr_len}}}\r\n{})\r\n",
                msg.uid, msg.modseq, msg.gm_msgid, msg.gm_thrid, msg.header
            ));
        } else if want_header {
            let hdr_len = msg.header.len();
            out.push_str(&format!(
                "* {seq} FETCH (UID {} FLAGS ({flags}) X-GM-LABELS ({labels}) RFC822.HEADER {{{hdr_len}}}\r\n{})\r\n",
                msg.uid, msg.header
            ));
        } else {
            out.push_str(&format!(
                "* {seq} FETCH (UID {} FLAGS ({flags}) MODSEQ ({}) X-GM-MSGID {})\r\n",
                msg.uid, msg.modseq, msg.gm_msgid
            ));
        }
    }
    out.push_str(&format!("{tag} OK FETCH completed\r\n"));
    out
}

fn eval_uid_store(state: &mut MockGmailState, folder: &str, args: &str, tag: &str) -> String {
    let (set_part, rest) = args.split_once(' ').unwrap_or((args, ""));
    let uids = parse_uid_set(set_part);
    let upper = rest.to_ascii_uppercase();
    let silent = upper.contains(".SILENT");
    let inner = rest
        .find('(')
        .and_then(|start| rest.rfind(')').map(|end| &rest[start + 1..end]))
        .unwrap_or("");
    let tokens = tokenize_imap_list(inner);
    let new_modseq = state.bump_modseq();

    let mut out = String::new();
    for (idx, msg) in state
        .messages
        .iter_mut()
        .filter(|m| m.folder == folder)
        .enumerate()
    {
        if !uids.contains(&msg.uid) {
            continue;
        }
        if upper.starts_with("+X-GM-LABELS") {
            for t in &tokens {
                msg.labels.insert(t.clone());
            }
        } else if upper.starts_with("-X-GM-LABELS") {
            for t in &tokens {
                msg.labels.remove(t);
            }
        } else if upper.starts_with("+FLAGS") {
            for t in &tokens {
                msg.flags.insert(t.clone());
            }
        } else if upper.starts_with("-FLAGS") {
            for t in &tokens {
                msg.flags.remove(t);
            }
        }
        msg.modseq = new_modseq;
        if !silent {
            let seq = idx + 1;
            let flags = msg.flags.iter().cloned().collect::<Vec<_>>().join(" ");
            out.push_str(&format!(
                "* {seq} FETCH (UID {} FLAGS ({flags}) MODSEQ ({new_modseq}))\r\n",
                msg.uid
            ));
        }
    }
    out.push_str(&format!("{tag} OK STORE completed\r\n"));
    out
}

fn eval_uid_move(state: &mut MockGmailState, folder: &str, args: &str, tag: &str) -> String {
    let (set_part, rest) = args.split_once(' ').unwrap_or((args, ""));
    let uids = parse_uid_set(set_part);
    let target = extract_first_quoted(rest).unwrap_or_else(|| rest.trim().to_string());
    let new_modseq = state.bump_modseq();

    let mut next_uid = state.next_uid;
    for msg in state
        .messages
        .iter_mut()
        .filter(|m| m.folder == folder && uids.contains(&m.uid))
    {
        msg.folder.clone_from(&target);
        msg.uid = next_uid;
        next_uid += 1;
        msg.modseq = new_modseq;
        if target == TRASH {
            msg.labels.clear();
            msg.labels.insert("\\Trash".to_string());
        } else if target == SPAM {
            msg.labels.clear();
            msg.labels.insert("\\Spam".to_string());
        } else if target == ALL_MAIL {
            msg.labels.remove("\\Trash");
            msg.labels.remove("\\Spam");
        }
    }
    state.next_uid = next_uid;
    format!("{tag} OK MOVE completed\r\n")
}

async fn serve_smtp(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<MockGmailState>>,
) -> Result<(), std::io::Error> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    writer.write_all(b"220 mock-gmail-smtp ESMTP\r\n").await?;

    while let Some(line) = lines.next_line().await? {
        let upper = line.trim().to_ascii_uppercase();
        if upper.starts_with("EHLO") || upper.starts_with("HELO") {
            writer
                .write_all(b"250-mock-gmail-smtp\r\n250 AUTH PLAIN LOGIN\r\n")
                .await?;
        } else if upper.starts_with("AUTH ") {
            writer
                .write_all(b"235 Authentication succeeded\r\n")
                .await?;
        } else if upper.starts_with("MAIL FROM:") {
            writer.write_all(b"250 OK\r\n").await?;
        } else if upper.starts_with("RCPT TO:") {
            let fault = state.lock().unwrap().smtp_fault;
            match fault {
                Some(SmtpFault::Reject550) => {
                    state.lock().unwrap().smtp_fault = None;
                    writer.write_all(b"550 5.1.1 User unknown\r\n").await?;
                }
                Some(SmtpFault::Temp451) => {
                    state.lock().unwrap().smtp_fault = None;
                    writer.write_all(b"451 4.3.0 Try again later\r\n").await?;
                }
                _ => {
                    writer.write_all(b"250 OK\r\n").await?;
                }
            }
        } else if upper == "DATA" {
            writer
                .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await?;
            let mut body = String::new();
            while let Some(data_line) = lines.next_line().await? {
                if data_line == "." {
                    break;
                }
                body.push_str(&data_line);
                body.push_str("\r\n");
            }
            let fault = state.lock().unwrap().smtp_fault;
            if matches!(fault, Some(SmtpFault::DropAfterData)) {
                state.lock().unwrap().smtp_fault = None;
                return Ok(());
            }
            // Gmail auto-files accepted SMTP sends into All Mail with \Sent (A7).
            {
                let mut s = state.lock().unwrap();
                s.smtp_messages.push(body.clone());
                let modseq = s.bump_modseq();
                let uid = s.next_uid;
                s.next_uid += 1;
                let gm_id = s.next_gm_id;
                s.next_gm_id += 1;
                let header_end = body.find("\r\n\r\n").map(|p| p + 4).unwrap_or(body.len());
                s.messages.push(MockMessage {
                    uid,
                    gm_msgid: gm_id,
                    gm_thrid: gm_id,
                    modseq,
                    folder: ALL_MAIL.to_string(),
                    labels: BTreeSet::from(["\\Sent".to_string()]),
                    flags: BTreeSet::from(["\\Seen".to_string()]),
                    header: body[..header_end].to_string(),
                    body: body[header_end..].to_string(),
                });
            }
            writer.write_all(b"250 2.0.0 OK accepted\r\n").await?;
        } else if upper == "QUIT" {
            writer.write_all(b"221 Bye\r\n").await?;
            break;
        } else {
            writer.write_all(b"250 OK\r\n").await?;
        }
    }
    Ok(())
}

fn extract_first_quoted(s: &str) -> Option<String> {
    extract_all_quoted(s).into_iter().next()
}

fn extract_all_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut val = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(esc) = chars.next() {
                        val.push(esc);
                    }
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            out.push(val);
        }
    }
    out
}

fn tokenize_imap_list(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut val = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(esc) = chars.next() {
                        val.push(esc);
                    }
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            out.push(val);
        } else {
            let mut val = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                val.push(c);
                chars.next();
            }
            out.push(val);
        }
    }
    out
}

fn parse_uid_set(set: &str) -> BTreeSet<u32> {
    set.split(',')
        .filter_map(|tok| tok.trim().parse::<u32>().ok())
        .collect()
}

#[tokio::test]
async fn connect_full_pull_delta_periodic_listing_and_uidvalidity_reset() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config())
        .await
        .expect("connect");

    assert_eq!(adapter.promises().tier, Tier::Versioned);
    assert_eq!(adapter.promises().max_batch, 32);

    // 1. Full pull collects All Mail + Trash + Spam with MODSEQ versions and Listing.
    let chunk = adapter.pull(None).await.expect("full pull");
    assert!(!chunk.more);
    assert_eq!(chunk.messages.len(), 2);
    let listing = chunk.listing.as_ref().expect("full pull emits Listing");
    assert_eq!(listing.messages.as_of, Version(12));
    assert!(listing.messages.keep.contains(&ProviderId::test("100001")));
    assert!(listing.messages.keep.contains(&ProviderId::test("100002")));

    // Check m1 metadata and state.
    let m1_meta = chunk
        .metas
        .iter()
        .find(|(id, _)| id.as_str() == "100001")
        .map(|(_, m)| m)
        .expect("m1 meta");
    assert_eq!(m1_meta.subject, "Hello Gmail");
    assert_eq!(m1_meta.message_id.as_deref(), Some("seed-1@example.test"));
    assert_eq!(
        m1_meta.authored_local_id,
        Some(LocalId::test("draft-loc-1"))
    );

    // Ingest into kernel applier (Versioned tier keeps server MODSEQ!).
    let writes = ingest(&IngestInput::default(), &chunk, &adapter.promises());
    assert!(matches!(
        writes.messages.get(&ProviderId::test("100001")),
        Some(Entry::Present { value, version: Version(10), .. })
        if value.mailboxes.contains(&MailboxId::test("INBOX"))
            && value.mailboxes.contains(&MailboxId::test("Project Alpha"))
            && value.keywords.contains(&Keyword::SEEN)
    ));
    assert!(matches!(
        writes.messages.get(&ProviderId::test("100002")),
        Some(Entry::Present { value, version: Version(12), .. })
        if value.mailboxes.contains(&MailboxId::test(TRASH))
    ));
    assert!(matches!(
        writes.mailboxes.get(&MailboxId::test("INBOX")),
        Some(Entry::Present { value, .. }) if value.role == Some(MailboxRole::Inbox)
    ));

    // 2. Stateless delta pull (fresh adapter resumes from checkpoint using CHANGEDSINCE).
    {
        let mut s = server.state.lock().unwrap();
        let next = s.bump_modseq();
        let m1 = s
            .messages
            .iter_mut()
            .find(|m| m.gm_msgid == 100001)
            .unwrap();
        m1.labels.remove("\\Inbox");
        m1.flags.insert("\\Flagged".to_string());
        m1.modseq = next;
    }
    let mut fresh = GmailAdapter::connect(server.config()).await.unwrap();
    let delta1 = fresh
        .pull(Some(chunk.checkpoint.clone()))
        .await
        .expect("delta 1");
    assert!(delta1.listing.is_none()); // listing_interval = 2
    assert_eq!(delta1.messages.len(), 1);
    match &delta1.messages[0] {
        Fact::Present { id, value, version } => {
            assert_eq!(id.as_str(), "100001");
            assert_eq!(*version, Version(13));
            assert!(!value.mailboxes.contains(&MailboxId::test("INBOX")));
            assert!(value.keywords.contains(&Keyword::FLAGGED));
        }
        other => panic!("expected Present fact, got {other:?}"),
    }
    assert!(server
        .state
        .lock()
        .unwrap()
        .imap_commands
        .iter()
        .any(|c| c.contains("CHANGEDSINCE 12")));

    // 3. Second delta pull hits listing_interval=2 and emits complete Listing catching expunge.
    {
        let mut s = server.state.lock().unwrap();
        s.messages.retain(|m| m.gm_msgid != 100002);
        s.bump_modseq();
    }
    let delta2 = fresh
        .pull(Some(delta1.checkpoint.clone()))
        .await
        .expect("delta 2");
    let listing2 = delta2
        .listing
        .as_ref()
        .expect("periodic listing emitted on 2nd delta pull");
    assert!(listing2.messages.keep.contains(&ProviderId::test("100001")));
    assert!(!listing2.messages.keep.contains(&ProviderId::test("100002")));

    // 4. UIDVALIDITY change -> PullError::Reset.
    server.state.lock().unwrap().uid_validity = 99;
    assert_eq!(
        fresh.pull(Some(delta2.checkpoint)).await,
        Err(PullError::Reset)
    );
}

#[tokio::test]
async fn change_labels_flags_and_trash_move_return_server_modseq() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();

    // Label + flag change on All Mail.
    let delta = Delta::new(
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test(STARRED)]),
            keywords: BTreeSet::from([Keyword::FLAGGED]),
        },
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test("INBOX")]),
            keywords: BTreeSet::from([Keyword::SEEN]),
        },
    )
    .unwrap();
    let res = adapter
        .execute(Command::Change {
            messages: vec![ProviderId::test("100001")],
            delta,
        })
        .await
        .expect("change");
    let Outcome::Items(items) = res else {
        panic!("expected Items");
    };
    let ver1 = match items[0].1 {
        ItemOutcome::Applied { version: Some(v) } => v,
        ref other => panic!("expected Applied with MODSEQ version, got {other:?}"),
    };
    assert!(ver1 > Version(12));

    // Verify wire commands used ±X-GM-LABELS and ±FLAGS.
    {
        let cmds = &server.state.lock().unwrap().imap_commands;
        assert!(cmds.iter().any(|c| c.contains("+X-GM-LABELS (\\Starred)")));
        assert!(cmds.iter().any(|c| c.contains("-X-GM-LABELS (\\Inbox)")));
        assert!(cmds.iter().any(|c| c.contains("+FLAGS (\\Flagged)")));
        assert!(cmds.iter().any(|c| c.contains("-FLAGS (\\Seen)")));
    }

    // Move to Trash uses UID MOVE and returns higher MODSEQ.
    let trash_delta = Delta::adding(MessageState {
        mailboxes: BTreeSet::from([MailboxId::test(TRASH)]),
        keywords: BTreeSet::new(),
    });
    let res2 = adapter
        .execute(Command::Change {
            messages: vec![ProviderId::test("100001")],
            delta: trash_delta,
        })
        .await
        .expect("move to trash");
    let Outcome::Items(items2) = res2 else {
        panic!("expected Items");
    };
    let ver2 = match items2[0].1 {
        ItemOutcome::Applied { version: Some(v) } => v,
        ref other => panic!("expected Applied with MODSEQ, got {other:?}"),
    };
    assert!(ver2 > ver1);
    assert!(server
        .state
        .lock()
        .unwrap()
        .imap_commands
        .iter()
        .any(|c| c.contains("UID MOVE") && c.contains(TRASH)));
}

#[tokio::test]
async fn destroy_uses_uid_expunge_never_plain_expunge_and_is_idempotent() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();

    let res = adapter
        .execute(Command::Destroy {
            messages: vec![ProviderId::test("100002"), ProviderId::test("999999")],
        })
        .await
        .expect("destroy");
    let Outcome::Items(items) = res else {
        panic!("expected Items");
    };
    assert!(matches!(
        items[0].1,
        ItemOutcome::Applied { version: Some(_) }
    ));
    assert!(matches!(
        items[1].1,
        ItemOutcome::Applied { version: Some(_) }
    ));

    {
        let s = server.state.lock().unwrap();
        assert!(s
            .imap_commands
            .iter()
            .any(|c| c.starts_with("UID EXPUNGE ")));
        assert!(
            !s.imap_commands
                .iter()
                .any(|c| c.eq_ignore_ascii_case("EXPUNGE")),
            "plain EXPUNGE is forbidden"
        );
        assert!(!s.messages.iter().any(|m| m.gm_msgid == 100002));
    }
}

#[tokio::test]
async fn send_smtp_ensure_check_and_error_classification() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();

    let local = LocalId::test("gmail-send-1");
    let mid = MessageIdHeader::from_local(&local);
    let content = Content {
        to: vec!["Bob <bob@example.test>".to_string()],
        subject: "SMTP Send".to_string(),
        body: "Hello **Gmail**".to_string(),
        ..Content::default()
    };

    // 1. Fresh send runs X-GM-RAW check, submits via SMTP, Gmail files Sent copy.
    let res1 = adapter
        .execute(Command::Send {
            local: local.clone(),
            message_id: mid.clone(),
            content: content.clone(),
        })
        .await
        .expect("send 1");
    assert_eq!(res1, Outcome::Send(SendOutcome::Accepted));
    assert_eq!(server.state.lock().unwrap().smtp_messages.len(), 1);
    assert!(server.state.lock().unwrap().smtp_messages[0].contains(mid.as_str()));

    // 2. Ensure check hits Sent copy in All Mail -> Accepted with ZERO second SMTP call!
    let res2 = adapter
        .execute(Command::Send {
            local,
            message_id: mid,
            content: content.clone(),
        })
        .await
        .expect("send 2 ensure");
    assert_eq!(res2, Outcome::Send(SendOutcome::Accepted));
    assert_eq!(
        server.state.lock().unwrap().smtp_messages.len(),
        1,
        "ensure check must prevent duplicate SMTP send"
    );

    // 3. SMTP 550 permanent refusal -> Rejected.
    server.state.lock().unwrap().smtp_fault = Some(SmtpFault::Reject550);
    let l3 = LocalId::test("gmail-send-550");
    let res3 = adapter
        .execute(Command::Send {
            local: l3.clone(),
            message_id: MessageIdHeader::from_local(&l3),
            content: content.clone(),
        })
        .await
        .expect("550");
    assert!(matches!(res3, Outcome::Send(SendOutcome::Rejected(_))));

    // 4. SMTP 451 transient refusal -> NotDispatched.
    server.state.lock().unwrap().smtp_fault = Some(SmtpFault::Temp451);
    let l4 = LocalId::test("gmail-send-451");
    let res4 = adapter
        .execute(Command::Send {
            local: l4.clone(),
            message_id: MessageIdHeader::from_local(&l4),
            content: content.clone(),
        })
        .await
        .expect("451");
    assert!(matches!(res4, Outcome::Send(SendOutcome::NotDispatched(_))));

    // 5. Post-DATA drop -> Unknown (never Unsent, never Refused).
    server.state.lock().unwrap().smtp_fault = Some(SmtpFault::DropAfterData);
    let l5 = LocalId::test("gmail-send-drop");
    let res5 = adapter
        .execute(Command::Send {
            local: l5.clone(),
            message_id: MessageIdHeader::from_local(&l5),
            content,
        })
        .await
        .expect("post-data drop");
    assert_eq!(res5, Outcome::Send(SendOutcome::Unknown));
}

#[tokio::test]
async fn mailbox_commands_honour_ensure_semantics() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();

    // Fresh create.
    let created = adapter
        .execute(Command::CreateMailbox {
            request: MailboxRequestId(1),
            parent: None,
            name: "Finance".to_string(),
        })
        .await
        .expect("create");
    let id = match created {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, value, version })) => {
            assert_eq!(value.name, "Finance");
            assert!(version >= Version(1));
            id
        }
        other => panic!("unexpected create: {other:?}"),
    };

    // Ensure repeat: no second CREATE on the wire.
    let create_count = server
        .state
        .lock()
        .unwrap()
        .imap_commands
        .iter()
        .filter(|c| c.starts_with("CREATE "))
        .count();
    let created_again = adapter
        .execute(Command::CreateMailbox {
            request: MailboxRequestId(2),
            parent: None,
            name: "Finance".to_string(),
        })
        .await
        .expect("create ensure");
    assert!(matches!(
        created_again,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { .. }))
    ));
    assert_eq!(
        server
            .state
            .lock()
            .unwrap()
            .imap_commands
            .iter()
            .filter(|c| c.starts_with("CREATE "))
            .count(),
        create_count
    );

    // Rename.
    let renamed = adapter
        .execute(Command::RenameMailbox {
            request: MailboxRequestId(3),
            id,
            name: "Taxes".to_string(),
        })
        .await
        .expect("rename");
    let new_id = match renamed {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, value, .. })) => {
            assert_eq!(value.name, "Taxes");
            id
        }
        other => panic!("unexpected rename: {other:?}"),
    };

    // Delete + ensure delete.
    let deleted = adapter
        .execute(Command::DeleteMailbox {
            request: MailboxRequestId(4),
            id: new_id.clone(),
        })
        .await
        .expect("delete");
    assert!(matches!(
        deleted,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone { .. }))
    ));
    let deleted_again = adapter
        .execute(Command::DeleteMailbox {
            request: MailboxRequestId(5),
            id: new_id,
        })
        .await
        .expect("delete ensure");
    assert!(matches!(
        deleted_again,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone { .. }))
    ));
}

#[tokio::test]
async fn drop_during_mutation_is_unknown_and_reconnects_and_offline_is_unsent() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();

    // Drop TCP connection mid-UID STORE -> Unknown (never Unsent).
    server.state.lock().unwrap().drop_next_store = true;
    let delta = Delta::adding(MessageState {
        mailboxes: BTreeSet::new(),
        keywords: BTreeSet::from([Keyword::FLAGGED]),
    });
    let res = adapter
        .execute(Command::Change {
            messages: vec![ProviderId::test("100001")],
            delta: delta.clone(),
        })
        .await
        .expect("post-send drop is Unknown");
    assert_eq!(
        res,
        Outcome::Items(vec![(ProviderId::test("100001"), ItemOutcome::Unknown)])
    );

    // Next command reconnects cleanly and succeeds.
    let res2 = adapter
        .execute(Command::Change {
            messages: vec![ProviderId::test("100001")],
            delta,
        })
        .await
        .expect("reconnects cleanly");
    assert!(matches!(
        res2,
        Outcome::Items(ref items) if matches!(items[0].1, ItemOutcome::Applied { version: Some(_) })
    ));

    // Closed port -> Err(Unsent) on execute, Err(PullError::Unreachable) on pull.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let mut cfg = server.config();
    cfg.imap_port = dead_port;
    let mut offline = GmailAdapter::disconnected(cfg);
    assert_eq!(
        offline
            .execute(Command::Destroy {
                messages: vec![ProviderId::test("100001")]
            })
            .await,
        Err(Unsent)
    );
    assert_eq!(offline.pull(None).await, Err(PullError::Unreachable));
}

#[tokio::test]
async fn connect_rejects_server_without_condstore() {
    let mut initial = MockGmailState::seeded();
    initial.caps = "IMAP4rev1 X-GM-EXT-1 UIDPLUS MOVE".to_string();
    let server = MockGmailServer::start_with_state(initial).await;
    let err = GmailAdapter::connect(server.config()).await;
    assert!(matches!(
        err,
        Err(GmailError::MissingCapability("CONDSTORE"))
    ));
}

#[tokio::test]
async fn response_exceeding_max_response_bytes_is_rejected() {
    let server = MockGmailServer::start().await;
    let mut cfg = server.config();
    cfg.max_response_bytes = 64;
    let mut adapter = GmailAdapter::disconnected(cfg);
    assert_eq!(adapter.pull(None).await, Err(PullError::Unreachable));
}

fn newsletter_message() -> MockMessage {
    MockMessage {
        uid: 50,
        gm_msgid: 100050,
        gm_thrid: 900050,
        modseq: 11,
        folder: ALL_MAIL.to_string(),
        labels: BTreeSet::from(["\\Inbox".to_string()]),
        flags: BTreeSet::new(),
        header: concat!(
            "From: News <news@example.test>\r\n",
            "To: alice@gmail.test\r\n",
            "Subject: Newsletter\r\n",
            "Message-ID: <news-1@example.test>\r\n",
            "List-Unsubscribe: <mailto:unsub@example.test>,\r\n <https://example.test/unsub>\r\n",
            "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n",
        )
        .to_string(),
        body: concat!(
            "--mix\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n",
            "--alt\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPlain news\r\n",
            "--alt\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>HTML news</p>\r\n",
            "--alt--\r\n",
            "--mix\r\n",
            "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"report.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nSGVsbG8gUERG\r\n",
            "--mix\r\n",
            "Content-Type: image/png\r\n",
            "Content-Disposition: inline\r\n",
            "Content-ID: <logo@example.test>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\niVBORw==\r\n",
            "--mix--\r\n",
        )
        .to_string(),
    }
}

#[tokio::test]
async fn reader_fetch_body_parses_raw_mime_read_only() {
    let mut initial = MockGmailState::seeded();
    initial.messages.push(newsletter_message());
    let server = MockGmailServer::start_with_state(initial).await;
    let mut reader = GmailReader::new(server.config());

    let body = reader
        .fetch_body(&ProviderId::test("100050"))
        .await
        .expect("fetch newsletter");
    assert_eq!(body.body_text.as_deref().map(str::trim), Some("Plain news"));
    assert_eq!(
        body.body_html.as_deref().map(str::trim),
        Some("<p>HTML news</p>")
    );
    assert_eq!(
        body.list_unsubscribe.as_deref(),
        Some("<mailto:unsub@example.test>, <https://example.test/unsub>")
    );
    assert_eq!(
        body.list_unsubscribe_post.as_deref(),
        Some("List-Unsubscribe=One-Click")
    );
    let raw = String::from_utf8(body.raw_mime.clone().expect("raw mime")).unwrap();
    assert!(raw.starts_with("From: News <news@example.test>"));
    assert!(raw.contains("--mix--"));

    let pdf = body
        .attachments
        .iter()
        .find(|a| a.name.as_deref() == Some("report.pdf"))
        .expect("pdf attachment");
    assert_eq!(pdf.blob_id.as_str(), format!("100050:part:{}", 0));
    assert_eq!(pdf.mime_type, "application/pdf");
    assert_eq!(pdf.bytes.as_deref(), Some(&b"Hello PDF"[..]));
    assert_eq!(pdf.size, 9);
    assert!(!pdf.is_inline);
    let logo = body
        .attachments
        .iter()
        .find(|a| a.mime_type == "image/png")
        .expect("inline image");
    assert!(logo.is_inline);
    assert_eq!(logo.cid.as_deref(), Some("logo@example.test"));
    assert_eq!(logo.bytes.as_deref(), Some(&[0x89, b'P', b'N', b'G'][..]));

    // Trash is searched after All Mail; text-only bodies have no HTML.
    let trashed = reader
        .fetch_body(&ProviderId::test("100002"))
        .await
        .expect("fetch trashed");
    assert_eq!(
        trashed.body_text.as_deref().map(str::trim),
        Some("Trashed body text")
    );
    assert_eq!(trashed.body_html, None);
    assert!(trashed.attachments.is_empty());

    let missing = reader.fetch_body(&ProviderId::test("999999")).await;
    assert!(matches!(missing, Err(GmailError::NotFound(id)) if id == "999999"));

    let commands = server.state.lock().unwrap().imap_commands.clone();
    assert!(commands.iter().any(|c| c.ends_with("(BODY.PEEK[])")));
    assert!(
        !commands.iter().any(|c| {
            let upper = c.to_ascii_uppercase();
            upper.starts_with("SELECT ") || upper.contains("STORE") || upper.contains("EXPUNGE")
        }),
        "reader must stay read-only: {commands:?}"
    );
}

#[tokio::test]
async fn reader_fetch_body_enforces_max_blob_bytes() {
    let mut initial = MockGmailState::seeded();
    initial.messages.push(newsletter_message());
    let server = MockGmailServer::start_with_state(initial).await;
    let mut cfg = server.config();
    cfg.max_blob_bytes = 256;
    let mut reader = GmailReader::new(cfg);
    let res = reader.fetch_body(&ProviderId::test("100050")).await;
    assert!(matches!(res, Err(GmailError::Protocol(_))), "{res:?}");
}

#[tokio::test]
async fn reader_idle_once_reports_changed_and_timed_out() {
    let server = MockGmailServer::start().await;
    let mut reader = GmailReader::new(server.config());

    server.state.lock().unwrap().idle_push = true;
    let changed = reader
        .idle_once(Duration::from_secs(5))
        .await
        .expect("idle changed");
    assert_eq!(changed, GmailIdleSignal::Changed);

    server.state.lock().unwrap().idle_push = false;
    let timed_out = reader
        .idle_once(Duration::from_millis(200))
        .await
        .expect("idle timeout");
    assert_eq!(timed_out, GmailIdleSignal::TimedOut);

    let commands = server.state.lock().unwrap().imap_commands.clone();
    assert_eq!(commands.iter().filter(|c| c.as_str() == "IDLE").count(), 2);
    assert_eq!(commands.iter().filter(|c| c.as_str() == "DONE").count(), 2);
    assert!(commands
        .iter()
        .any(|c| c == &format!("EXAMINE \"{ALL_MAIL}\"")));
    assert!(!commands.iter().any(|c| c.starts_with("SELECT ")));
}

#[tokio::test]
async fn send_emits_from_override_and_reply_headers() {
    let server = MockGmailServer::start().await;
    let mut adapter = GmailAdapter::connect(server.config()).await.unwrap();
    let local = LocalId::test("gmail-reply-1");
    let content = Content {
        to: vec!["Bob <bob@example.test>".to_string()],
        subject: "Re: Hello".to_string(),
        body: "Reply body".to_string(),
        headers: Box::new(posthaste_port::ContentHeaders {
            from: Some("Alias <alias@example.test>".to_string()),
            in_reply_to: Some("<parent@example.test>".to_string()),
            references: Some("<root@example.test> <parent@example.test>".to_string()),
        }),
        ..Content::default()
    };
    let res = adapter
        .execute(Command::Send {
            local: local.clone(),
            message_id: MessageIdHeader::from_local(&local),
            content,
        })
        .await
        .expect("send reply");
    assert_eq!(res, Outcome::Send(SendOutcome::Accepted));

    let sent = server.state.lock().unwrap().smtp_messages[0].clone();
    let header = |name: &str| {
        sent.lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("missing {name} in {sent}"))
            .to_string()
    };
    assert!(header("From:").contains("alias@example.test"));
    assert!(!header("From:").contains("alice@gmail.test"));
    assert!(header("In-Reply-To:").contains("<parent@example.test>"));
    let references = header("References:");
    assert!(references.contains("<root@example.test>"));
    assert!(references.contains("<parent@example.test>"));
}
