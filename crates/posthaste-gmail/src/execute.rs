use std::collections::BTreeMap;

use imap_codec::imap_types::fetch::MessageDataItem;
use imap_codec::imap_types::response::{Data, StatusBody};
use mail_parser::MessageParser;
use posthaste_algebra::{Delta, Fact, Version};
use posthaste_port::{
    Command, Content, ItemOutcome, MailboxMeta, MailboxOutcome, Outcome, Reason, SendOutcome,
    Unsent,
};
use posthaste_vocab::{MailboxId, MessageIdHeader, ProviderId};

use crate::config::GmailConfig;
use crate::imap::{
    ensure_connected, gmail_label_token, imap_quote, parse_selected, CommandReply, ImapConn,
    SelectedFolder, WireError,
};
use crate::model::{imap_flags_to_keywords, keyword_to_imap_flag, FolderLayout};
use crate::pull::join_uids;
use crate::smtp;

pub(crate) async fn execute(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    command: Command,
) -> Result<Outcome, Unsent> {
    match command {
        Command::Change { messages, delta } => {
            execute_change(config, conn_slot, messages, &delta).await
        }
        Command::Destroy { messages } => execute_destroy(config, conn_slot, messages).await,
        Command::Send {
            message_id,
            content,
            ..
        } => execute_send(config, conn_slot, &message_id, &content).await,
        Command::CreateMailbox { parent, name, .. } => {
            execute_create_mailbox(config, conn_slot, parent, name).await
        }
        Command::RenameMailbox { id, name, .. } => {
            execute_rename_mailbox(config, conn_slot, id, name).await
        }
        Command::DeleteMailbox { id, .. } => execute_delete_mailbox(config, conn_slot, id).await,
    }
}

#[derive(Clone, Debug)]
struct Located {
    folder: String,
    uid: u32,
}

pub(crate) async fn discover_layout(conn: &mut ImapConn) -> Result<FolderLayout, WireError> {
    let reply = conn.command("LIST \"\" \"*\"").await?;
    Ok(FolderLayout::from_list_reply(&reply))
}

async fn select_condstore(conn: &mut ImapConn, folder: &str) -> Result<SelectedFolder, WireError> {
    let cmd = format!("SELECT {} (CONDSTORE)", imap_quote(folder));
    let reply = conn.command(&cmd).await?;
    Ok(parse_selected(&reply))
}

/// Locates each requested `X-GM-MSGID` across All Mail, Trash, and Spam.
async fn locate_messages(
    conn: &mut ImapConn,
    layout: &FolderLayout,
    messages: &[ProviderId],
) -> Result<(BTreeMap<ProviderId, Located>, u64), WireError> {
    let mut found: BTreeMap<ProviderId, Located> = BTreeMap::new();
    let mut remaining: Vec<ProviderId> = messages.to_vec();
    let mut max_modseq: u64 = 1;

    for folder in [&layout.all_mail, &layout.trash, &layout.spam] {
        if remaining.is_empty() {
            break;
        }
        let selected = select_condstore(conn, folder).await?;
        max_modseq = max_modseq.max(selected.highest_modseq);
        if selected.exists == 0 {
            continue;
        }
        let hits = search_gmail_msgids(conn, &remaining).await?;
        for (pid, uid) in hits {
            found.insert(
                pid,
                Located {
                    folder: folder.clone(),
                    uid,
                },
            );
        }
        remaining.retain(|pid| !found.contains_key(pid));
    }

    Ok((found, max_modseq))
}

pub(crate) async fn search_gmail_msgids(
    conn: &mut ImapConn,
    ids: &[ProviderId],
) -> Result<Vec<(ProviderId, u32)>, WireError> {
    let numeric: Vec<u64> = ids
        .iter()
        .filter_map(|id| id.as_str().parse::<u64>().ok())
        .collect();
    if numeric.is_empty() {
        return Ok(Vec::new());
    }
    let query = build_msgid_or_query(&numeric);
    let reply = conn.command(&format!("UID SEARCH {query}")).await?;
    let mut uids = Vec::new();
    for data in &reply.data {
        if let Data::Search(list, _) = data {
            uids.extend(list.iter().map(|u| u.get()));
        }
    }
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    uids.sort_unstable();
    uids.dedup();
    let fetch = conn
        .command(&format!("UID FETCH {} (UID X-GM-MSGID)", join_uids(&uids)))
        .await?;
    let mut pairs = Vec::new();
    for data in &fetch.data {
        if let Data::Fetch { items, .. } = data {
            let mut uid = None;
            let mut msgid = None;
            for item in items.as_ref() {
                match item {
                    MessageDataItem::Uid(u) => uid = Some(u.get()),
                    MessageDataItem::GmailMessageId(m) => msgid = Some(*m),
                    _ => {}
                }
            }
            if let (Some(u), Some(m)) = (uid, msgid) {
                if let Ok(pid) = ProviderId::new(m.to_string()) {
                    pairs.push((pid, u));
                }
            }
        }
    }
    Ok(pairs)
}

fn build_msgid_or_query(ids: &[u64]) -> String {
    let mut iter = ids.iter().rev();
    let Some(&last) = iter.next() else {
        return String::new();
    };
    let mut expr = format!("X-GM-MSGID {last}");
    for &id in iter {
        expr = format!("OR X-GM-MSGID {id} {expr}");
    }
    expr
}

struct ChangePlan {
    move_target: Option<String>,
    add_labels: Vec<String>,
    remove_labels: Vec<String>,
    add_flags: Vec<String>,
    remove_flags: Vec<String>,
}

fn build_change_plan(layout: &FolderLayout, delta: &Delta) -> ChangePlan {
    let trash_id = layout.trash_id();
    let spam_id = layout.spam_id();

    let move_target = if trash_id
        .as_ref()
        .is_some_and(|id| delta.add().mailboxes.contains(id))
    {
        Some(layout.trash.clone())
    } else if spam_id
        .as_ref()
        .is_some_and(|id| delta.add().mailboxes.contains(id))
    {
        Some(layout.spam.clone())
    } else if trash_id
        .as_ref()
        .is_some_and(|id| delta.remove().mailboxes.contains(id))
        || spam_id
            .as_ref()
            .is_some_and(|id| delta.remove().mailboxes.contains(id))
    {
        Some(layout.all_mail.clone())
    } else {
        None
    };

    let add_labels = delta
        .add()
        .mailboxes
        .iter()
        .filter_map(|id| layout.mailbox_to_label(id))
        .collect();
    let remove_labels = delta
        .remove()
        .mailboxes
        .iter()
        .filter_map(|id| layout.mailbox_to_label(id))
        .collect();
    let add_flags = delta
        .add()
        .keywords
        .iter()
        .map(|kw| keyword_to_imap_flag(kw).to_string())
        .collect();
    let remove_flags = delta
        .remove()
        .keywords
        .iter()
        .map(|kw| keyword_to_imap_flag(kw).to_string())
        .collect();

    ChangePlan {
        move_target,
        add_labels,
        remove_labels,
        add_flags,
        remove_flags,
    }
}

async fn execute_change(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    messages: Vec<ProviderId>,
    delta: &Delta,
) -> Result<Outcome, Unsent> {
    if messages.is_empty() {
        return Ok(Outcome::Items(Vec::new()));
    }
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    let (layout, located, base_modseq) = match prepare_locate(conn, &messages).await {
        Ok(res) => res,
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(_)) => {
            *conn_slot = None;
            return Ok(all_items(
                messages,
                ItemOutcome::NotApplied(Reason("IMAP connection dropped before mutation".into())),
            ));
        }
        Err(WireError::Refused(status)) => {
            return Ok(all_items(messages, item_outcome_for_status(&status)));
        }
    };

    let plan = build_change_plan(&layout, delta);
    let mut outcomes: BTreeMap<ProviderId, ItemOutcome> = BTreeMap::new();
    let mut by_folder: BTreeMap<String, Vec<(ProviderId, u32)>> = BTreeMap::new();
    for id in &messages {
        if let Some(loc) = located.get(id) {
            by_folder
                .entry(loc.folder.clone())
                .or_default()
                .push((id.clone(), loc.uid));
        } else {
            outcomes.insert(
                id.clone(),
                ItemOutcome::Rejected(Reason("message not found on Gmail".to_string())),
            );
        }
    }

    let mut dropped = false;
    for (folder, group) in by_folder {
        let res = apply_change_group(conn, &folder, &group, &plan, base_modseq).await;
        match res {
            Ok(versions) => {
                for (pid, ver) in versions {
                    outcomes.insert(pid, ItemOutcome::Applied { version: Some(ver) });
                }
            }
            Err(GroupError::BeforeMutation(WireError::PreSend)) => {
                *conn_slot = None;
                return Err(Unsent);
            }
            Err(GroupError::BeforeMutation(WireError::PostSend(_))) => {
                dropped = true;
                for (pid, _) in group {
                    outcomes.insert(
                        pid,
                        ItemOutcome::NotApplied(Reason("IMAP dropped before write".into())),
                    );
                }
                break;
            }
            Err(GroupError::BeforeMutation(WireError::Refused(status)))
            | Err(GroupError::Refused(status)) => {
                let outcome = item_outcome_for_status(&status);
                for (pid, _) in group {
                    outcomes.insert(pid, outcome.clone());
                }
            }
            Err(GroupError::Uncertain) => {
                dropped = true;
                for (pid, _) in group {
                    outcomes.insert(pid, ItemOutcome::Unknown);
                }
                break;
            }
        }
    }
    if dropped {
        *conn_slot = None;
    }

    let ordered = messages
        .into_iter()
        .map(|id| {
            let item = outcomes.remove(&id).unwrap_or(ItemOutcome::Unknown);
            (id, item)
        })
        .collect();
    Ok(Outcome::Items(ordered))
}

enum GroupError {
    BeforeMutation(WireError),
    Refused(StatusBody<'static>),
    Uncertain,
}

async fn prepare_locate(
    conn: &mut ImapConn,
    messages: &[ProviderId],
) -> Result<(FolderLayout, BTreeMap<ProviderId, Located>, u64), WireError> {
    let layout = discover_layout(conn).await?;
    let (located, modseq) = locate_messages(conn, &layout, messages).await?;
    Ok((layout, located, modseq))
}

async fn apply_change_group(
    conn: &mut ImapConn,
    folder: &str,
    group: &[(ProviderId, u32)],
    plan: &ChangePlan,
    fallback_modseq: u64,
) -> Result<Vec<(ProviderId, Version)>, GroupError> {
    let selected = select_condstore(conn, folder)
        .await
        .map_err(GroupError::BeforeMutation)?;
    let mut active_uids: Vec<(ProviderId, u32)> = group.to_vec();
    let mut versions: BTreeMap<u32, u64> = BTreeMap::new();
    let mut highest = selected.highest_modseq.max(fallback_modseq).max(1);
    let mut mutated = false;

    if let Some(target) = &plan.move_target {
        if target != folder {
            let uid_set = join_uids(&active_uids.iter().map(|(_, u)| *u).collect::<Vec<_>>());
            let cmd = format!("UID MOVE {uid_set} {}", imap_quote(target));
            run_mutating(conn, &cmd, &mut mutated).await?;
            let dest_selected = select_condstore(conn, target)
                .await
                .map_err(|_| GroupError::Uncertain)?;
            highest = highest.max(dest_selected.highest_modseq);
            let ids: Vec<ProviderId> = active_uids.iter().map(|(id, _)| id.clone()).collect();
            let relocated = search_gmail_msgids(conn, &ids)
                .await
                .map_err(|_| GroupError::Uncertain)?;
            active_uids = relocated;
        }
    }

    if !active_uids.is_empty() {
        let uid_list: Vec<u32> = active_uids.iter().map(|(_, u)| *u).collect();
        let uid_set = join_uids(&uid_list);
        apply_store_steps(
            conn,
            &uid_set,
            plan,
            &mut mutated,
            &mut versions,
            &mut highest,
        )
        .await?;
    }

    backfill_missing_modseqs(conn, &active_uids, &mut versions, &mut highest).await;

    let uid_by_pid: BTreeMap<&ProviderId, u32> =
        active_uids.iter().map(|(pid, u)| (pid, *u)).collect();
    let out = group
        .iter()
        .map(|(pid, orig_uid)| {
            let ver = uid_by_pid
                .get(pid)
                .and_then(|u| versions.get(u))
                .or_else(|| versions.get(orig_uid))
                .copied()
                .unwrap_or(highest)
                .max(1);
            (pid.clone(), Version(ver))
        })
        .collect();
    Ok(out)
}

async fn apply_store_steps(
    conn: &mut ImapConn,
    uid_set: &str,
    plan: &ChangePlan,
    mutated: &mut bool,
    versions: &mut BTreeMap<u32, u64>,
    highest: &mut u64,
) -> Result<(), GroupError> {
    let steps = [
        (!plan.add_labels.is_empty()).then(|| {
            format!(
                "UID STORE {uid_set} +X-GM-LABELS ({})",
                format_label_list(&plan.add_labels)
            )
        }),
        (!plan.remove_labels.is_empty()).then(|| {
            format!(
                "UID STORE {uid_set} -X-GM-LABELS ({})",
                format_label_list(&plan.remove_labels)
            )
        }),
        (!plan.add_flags.is_empty())
            .then(|| format!("UID STORE {uid_set} +FLAGS ({})", plan.add_flags.join(" "))),
        (!plan.remove_flags.is_empty()).then(|| {
            format!(
                "UID STORE {uid_set} -FLAGS ({})",
                plan.remove_flags.join(" ")
            )
        }),
    ];
    for cmd in steps.into_iter().flatten() {
        let reply = run_mutating(conn, &cmd, mutated).await?;
        record_fetch_modseqs(&reply, versions, highest);
    }
    Ok(())
}

async fn backfill_missing_modseqs(
    conn: &mut ImapConn,
    active_uids: &[(ProviderId, u32)],
    versions: &mut BTreeMap<u32, u64>,
    highest: &mut u64,
) {
    let missing_uids: Vec<u32> = active_uids
        .iter()
        .filter(|(_, u)| !versions.contains_key(u))
        .map(|(_, u)| *u)
        .collect();
    if !missing_uids.is_empty() {
        let cmd = format!("UID FETCH {} (UID MODSEQ)", join_uids(&missing_uids));
        if let Ok(reply) = conn.command(&cmd).await {
            record_fetch_modseqs(&reply, versions, highest);
        }
    }
}

async fn run_mutating(
    conn: &mut ImapConn,
    cmd: &str,
    mutated: &mut bool,
) -> Result<CommandReply, GroupError> {
    let was_mutated = *mutated;
    *mutated = true;
    match conn.command(cmd).await {
        Ok(reply) => Ok(reply),
        Err(WireError::PreSend) if !was_mutated => {
            Err(GroupError::BeforeMutation(WireError::PreSend))
        }
        Err(WireError::Refused(status)) if !was_mutated => Err(GroupError::Refused(status)),
        Err(_) => Err(GroupError::Uncertain),
    }
}

fn format_label_list(labels: &[String]) -> String {
    labels
        .iter()
        .map(|l| gmail_label_token(l))
        .collect::<Vec<_>>()
        .join(" ")
}

fn record_fetch_modseqs(
    reply: &CommandReply,
    versions: &mut BTreeMap<u32, u64>,
    highest: &mut u64,
) {
    for data in &reply.data {
        if let Data::Fetch { items, .. } = data {
            let mut uid = None;
            let mut modseq = None;
            for item in items.as_ref() {
                match item {
                    MessageDataItem::Uid(u) => uid = Some(u.get()),
                    MessageDataItem::ModSeq(m) => modseq = Some(m.get()),
                    _ => {}
                }
            }
            if let (Some(u), Some(m)) = (uid, modseq) {
                *highest = (*highest).max(m);
                versions
                    .entry(u)
                    .and_modify(|cur| *cur = (*cur).max(m))
                    .or_insert(m);
            }
        }
    }
}

async fn execute_destroy(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    messages: Vec<ProviderId>,
) -> Result<Outcome, Unsent> {
    if messages.is_empty() {
        return Ok(Outcome::Items(Vec::new()));
    }
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    let (_layout, located, base_modseq) = match prepare_locate(conn, &messages).await {
        Ok(res) => res,
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(_)) => {
            *conn_slot = None;
            return Ok(all_items(
                messages,
                ItemOutcome::NotApplied(Reason("IMAP connection dropped before destroy".into())),
            ));
        }
        Err(WireError::Refused(status)) => {
            return Ok(all_items(messages, item_outcome_for_status(&status)));
        }
    };

    let mut outcomes: BTreeMap<ProviderId, ItemOutcome> = BTreeMap::new();
    let mut by_folder: BTreeMap<String, Vec<(ProviderId, u32)>> = BTreeMap::new();
    for id in &messages {
        if let Some(loc) = located.get(id) {
            by_folder
                .entry(loc.folder.clone())
                .or_default()
                .push((id.clone(), loc.uid));
        } else {
            // Destroy is idempotent: already absent across All Mail, Trash, Spam.
            outcomes.insert(
                id.clone(),
                ItemOutcome::Applied {
                    version: Some(Version(base_modseq.max(1))),
                },
            );
        }
    }

    let mut dropped = false;
    for (folder, group) in by_folder {
        match expunge_group(conn, &folder, &group, base_modseq).await {
            Ok(ver) => {
                for (pid, _) in group {
                    outcomes.insert(pid, ItemOutcome::Applied { version: Some(ver) });
                }
            }
            Err(GroupError::BeforeMutation(WireError::PreSend)) => {
                *conn_slot = None;
                return Err(Unsent);
            }
            Err(GroupError::BeforeMutation(WireError::PostSend(_))) => {
                dropped = true;
                for (pid, _) in group {
                    outcomes.insert(
                        pid,
                        ItemOutcome::NotApplied(Reason("IMAP dropped before expunge".into())),
                    );
                }
                break;
            }
            Err(GroupError::BeforeMutation(WireError::Refused(status)))
            | Err(GroupError::Refused(status)) => {
                let outcome = item_outcome_for_status(&status);
                for (pid, _) in group {
                    outcomes.insert(pid, outcome.clone());
                }
            }
            Err(GroupError::Uncertain) => {
                dropped = true;
                for (pid, _) in group {
                    outcomes.insert(pid, ItemOutcome::Unknown);
                }
                break;
            }
        }
    }
    if dropped {
        *conn_slot = None;
    }

    let ordered = messages
        .into_iter()
        .map(|id| {
            let item = outcomes.remove(&id).unwrap_or(ItemOutcome::Unknown);
            (id, item)
        })
        .collect();
    Ok(Outcome::Items(ordered))
}

async fn expunge_group(
    conn: &mut ImapConn,
    folder: &str,
    group: &[(ProviderId, u32)],
    fallback_modseq: u64,
) -> Result<Version, GroupError> {
    let selected = select_condstore(conn, folder)
        .await
        .map_err(GroupError::BeforeMutation)?;
    let uids: Vec<u32> = group.iter().map(|(_, u)| *u).collect();
    let uid_set = join_uids(&uids);
    let mut mutated = false;

    run_mutating(
        conn,
        &format!("UID STORE {uid_set} +FLAGS.SILENT (\\Deleted)"),
        &mut mutated,
    )
    .await?;
    // UID EXPUNGE only — NEVER plain EXPUNGE (RFC 4315).
    run_mutating(conn, &format!("UID EXPUNGE {uid_set}"), &mut mutated).await?;

    let updated = select_condstore(conn, folder)
        .await
        .map(|s| s.highest_modseq)
        .unwrap_or(selected.highest_modseq);
    Ok(Version(updated.max(fallback_modseq).max(1)))
}

async fn execute_send(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    message_id: &MessageIdHeader,
    content: &Content,
) -> Result<Outcome, Unsent> {
    // Ensure check on server (promise A8): search All Mail via X-GM-RAW for
    // rfc822msgid:<normalized>, then verify exact Message-ID + \Sent + not \Draft.
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    match ensure_sent_on_gmail(conn, message_id).await {
        Ok(true) => return Ok(Outcome::Send(SendOutcome::Accepted)),
        Ok(false) => {}
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(msg)) => {
            *conn_slot = None;
            return Ok(Outcome::Send(SendOutcome::NotDispatched(Reason(msg))));
        }
        Err(WireError::Refused(status)) => {
            return Ok(Outcome::Send(SendOutcome::NotDispatched(Reason(
                status.text.as_ref().to_string(),
            ))));
        }
    }

    let send_outcome = smtp::send_message(config, message_id, content).await?;
    Ok(Outcome::Send(send_outcome))
}

async fn ensure_sent_on_gmail(
    conn: &mut ImapConn,
    message_id: &MessageIdHeader,
) -> Result<bool, WireError> {
    let layout = discover_layout(conn).await?;
    let cmd = format!("EXAMINE {} (CONDSTORE)", imap_quote(&layout.all_mail));
    let selected = parse_selected(&conn.command(&cmd).await?);
    if selected.exists == 0 {
        return Ok(false);
    }

    let raw_query = format!("rfc822msgid:{}", message_id.normalized());
    let search_cmd = format!("UID SEARCH X-GM-RAW {}", imap_quote(&raw_query));
    let search_reply = conn.command(&search_cmd).await?;
    let mut uids = Vec::new();
    for data in &search_reply.data {
        if let Data::Search(list, _) = data {
            uids.extend(list.iter().map(|u| u.get()));
        }
    }
    if uids.is_empty() {
        return Ok(false);
    }

    let fetch_cmd = format!(
        "UID FETCH {} (UID FLAGS RFC822.HEADER X-GM-LABELS)",
        join_uids(&uids)
    );
    let fetch_reply = conn.command(&fetch_cmd).await?;
    for data in &fetch_reply.data {
        if let Data::Fetch { items, .. } = data {
            if fetch_proves_sent(items.as_ref(), message_id) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn fetch_proves_sent(items: &[MessageDataItem<'_>], expected: &MessageIdHeader) -> bool {
    let mut is_sent = false;
    let mut is_draft = false;
    let mut header_matches = false;
    for item in items {
        match item {
            MessageDataItem::GmailLabels(labels) => {
                for l in labels {
                    if l.as_ref().eq_ignore_ascii_case("\\Sent") {
                        is_sent = true;
                    }
                    if l.as_ref().eq_ignore_ascii_case("\\Draft") {
                        is_draft = true;
                    }
                }
            }
            MessageDataItem::Flags(flags) => {
                let (kws, deleted) = imap_flags_to_keywords(flags);
                if kws.contains(&posthaste_vocab::Keyword::DRAFT) || deleted {
                    is_draft = true;
                }
            }
            MessageDataItem::Rfc822Header(nstr) => {
                if let Some(raw) = nstr.0.as_ref() {
                    if let Some(parsed) = MessageParser::default().parse(raw.as_ref()) {
                        if let Some(mid) = parsed.message_id() {
                            header_matches = expected.matches(mid);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    is_sent && !is_draft && header_matches
}

async fn execute_create_mailbox(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    parent: Option<MailboxId>,
    name: String,
) -> Result<Outcome, Unsent> {
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    let layout = match discover_layout(conn).await {
        Ok(l) => l,
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(msg)) => {
            *conn_slot = None;
            return Ok(Outcome::Mailbox(MailboxOutcome::NotApplied(Reason(msg))));
        }
        Err(WireError::Refused(status)) => {
            return Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)));
        }
    };

    let full_path = match &parent {
        Some(p) => format!("{}{}{name}", p.as_str(), layout.delimiter),
        None => name.clone(),
    };
    let Ok(target_id) = MailboxId::new(full_path.clone()) else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(
            "empty mailbox name".to_string(),
        ))));
    };

    // Ensure check (promise A8): return existing mailbox if present.
    if let Some((existing_id, meta)) = layout.mailboxes.iter().find(|(id, _)| id == &target_id) {
        let ver = current_account_modseq(conn, &layout).await;
        return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
            id: existing_id.clone(),
            value: meta.clone(),
            version: ver,
        })));
    }

    match conn
        .command(&format!("CREATE {}", imap_quote(&full_path)))
        .await
    {
        Ok(_) => {
            let ver = current_account_modseq(conn, &layout).await;
            Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                id: target_id,
                value: MailboxMeta {
                    name,
                    parent,
                    role: None,
                },
                version: ver,
            })))
        }
        Err(WireError::PreSend) => {
            *conn_slot = None;
            Err(Unsent)
        }
        Err(WireError::PostSend(_)) => {
            *conn_slot = None;
            Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
        }
        Err(WireError::Refused(status)) => {
            Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)))
        }
    }
}

async fn execute_rename_mailbox(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    id: MailboxId,
    name: String,
) -> Result<Outcome, Unsent> {
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    let layout = match discover_layout(conn).await {
        Ok(l) => l,
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(msg)) => {
            *conn_slot = None;
            return Ok(Outcome::Mailbox(MailboxOutcome::NotApplied(Reason(msg))));
        }
        Err(WireError::Refused(status)) => {
            return Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)));
        }
    };

    let (parent, new_full) = match id.as_str().rsplit_once(&layout.delimiter) {
        Some((prefix, _)) if !layout.delimiter.is_empty() => (
            MailboxId::new(prefix).ok(),
            format!("{prefix}{}{name}", layout.delimiter),
        ),
        _ => (None, name.clone()),
    };
    let Ok(new_id) = MailboxId::new(new_full.clone()) else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(
            "empty mailbox name".to_string(),
        ))));
    };

    let cmd = format!(
        "RENAME {} {}",
        imap_quote(id.as_str()),
        imap_quote(&new_full)
    );
    match conn.command(&cmd).await {
        Ok(_) => {
            let ver = current_account_modseq(conn, &layout).await;
            Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                id: new_id,
                value: MailboxMeta {
                    name,
                    parent,
                    role: None,
                },
                version: ver,
            })))
        }
        Err(WireError::PreSend) => {
            *conn_slot = None;
            Err(Unsent)
        }
        Err(WireError::PostSend(_)) => {
            *conn_slot = None;
            Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
        }
        Err(WireError::Refused(status)) => {
            Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)))
        }
    }
}

async fn execute_delete_mailbox(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    id: MailboxId,
) -> Result<Outcome, Unsent> {
    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| Unsent)?;
    let layout = match discover_layout(conn).await {
        Ok(l) => l,
        Err(WireError::PreSend) => {
            *conn_slot = None;
            return Err(Unsent);
        }
        Err(WireError::PostSend(msg)) => {
            *conn_slot = None;
            return Ok(Outcome::Mailbox(MailboxOutcome::NotApplied(Reason(msg))));
        }
        Err(WireError::Refused(status)) => {
            return Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)));
        }
    };

    // Ensure check (promise A8): already gone -> Applied(Gone).
    if !layout.mailboxes.iter().any(|(mb, _)| mb == &id) {
        let ver = current_account_modseq(conn, &layout).await;
        return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
            id,
            version: ver,
        })));
    }

    match conn
        .command(&format!("DELETE {}", imap_quote(id.as_str())))
        .await
    {
        Ok(_) => {
            let ver = current_account_modseq(conn, &layout).await;
            Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
                id,
                version: ver,
            })))
        }
        Err(WireError::PreSend) => {
            *conn_slot = None;
            Err(Unsent)
        }
        Err(WireError::PostSend(_)) => {
            *conn_slot = None;
            Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
        }
        Err(WireError::Refused(status)) => {
            Ok(Outcome::Mailbox(mailbox_outcome_for_status(&status)))
        }
    }
}

async fn current_account_modseq(conn: &mut ImapConn, layout: &FolderLayout) -> Version {
    let cmd = format!("EXAMINE {} (CONDSTORE)", imap_quote(&layout.all_mail));
    let modseq = conn
        .command(&cmd)
        .await
        .map(|reply| parse_selected(&reply).highest_modseq)
        .unwrap_or(1);
    Version(modseq.max(1))
}

fn all_items(messages: Vec<ProviderId>, outcome: ItemOutcome) -> Outcome {
    Outcome::Items(
        messages
            .into_iter()
            .map(|id| (id, outcome.clone()))
            .collect(),
    )
}

fn is_transient_imap_status(status: &StatusBody<'_>) -> bool {
    let text = status.text.as_ref().to_ascii_uppercase();
    text.contains("UNAVAILABLE")
        || text.contains("OVERQUOTA")
        || text.contains("TRYAGAIN")
        || text.contains("THROTTLE")
        || text.contains("INUSE")
}

fn item_outcome_for_status(status: &StatusBody<'_>) -> ItemOutcome {
    let reason = Reason(status.text.as_ref().to_string());
    if is_transient_imap_status(status) {
        ItemOutcome::NotApplied(reason)
    } else {
        ItemOutcome::Rejected(reason)
    }
}

fn mailbox_outcome_for_status(status: &StatusBody<'_>) -> MailboxOutcome {
    let reason = Reason(status.text.as_ref().to_string());
    if is_transient_imap_status(status) {
        MailboxOutcome::NotApplied(reason)
    } else {
        MailboxOutcome::Rejected(reason)
    }
}
