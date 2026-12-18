//! Read-only loaders for the five kernel transactions, matching the contracts
//! documented on `posthaste_kernel`'s input structs.

use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{Delta, Entry, Fact, MessageState, Origin, Patch, Version};
use posthaste_kernel::{
    ClaimInput, IngestInput, RestartInput, SettleInput, UserEvent, UserInput, Writes,
};
use posthaste_planner::mailbox::{MailboxOp, MailboxRequest, MailboxWrite};
use posthaste_planner::{PatchRow, PatchWrite, UserChange};
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, MailboxMeta, MailboxRequestId, Opaque, Reason,
};
use posthaste_send::{Authored, Entity, FailReason, Hold, Rev, SendState, Write as SendWrite};
use posthaste_vocab::{
    AccountId, BlobId, Instant, Keyword, LocalId, MailboxId, MailboxRole, MessageRef, ProviderId,
    Timestamp,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::i64_to_u64;
use crate::writers::patches::target_key;
use crate::StoreError;

pub(crate) fn load_counters(
    conn: &Connection,
    account: &AccountId,
) -> Result<(u64, u64), StoreError> {
    let row: Option<(i64, i64)> = conn
        .prepare_cached(
            "SELECT next_patch_order, next_mailbox_request
             FROM account_counters
             WHERE account_id = ?1",
        )?
        .query_row(params![account.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    match row {
        Some((order, req)) => Ok((
            i64_to_u64(order, "next_patch_order")?,
            i64_to_u64(req, "next_mailbox_request")?,
        )),
        None => Ok((1, 1)),
    }
}

pub(crate) fn load_checkpoint(
    conn: &Connection,
    account: &AccountId,
) -> Result<Option<Checkpoint>, StoreError> {
    let row: Option<(String, i64)> = conn
        .prepare_cached("SELECT provider_opaque, seq FROM base_checkpoints WHERE account_id = ?1")?
        .query_row(params![account.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    row.map(|(provider, seq)| {
        Ok(Checkpoint {
            provider: Opaque(provider),
            seq: i64_to_u64(seq, "checkpoint.seq")?,
        })
    })
    .transpose()
}

pub(crate) fn load_journal(
    conn: &Connection,
    account: &AccountId,
) -> Result<Option<Command>, StoreError> {
    let json: Option<String> = conn
        .prepare_cached("SELECT command_json FROM journal WHERE account_id = ?1")?
        .query_row(params![account.as_str()], |row| row.get(0))
        .optional()?;
    json.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}

pub(crate) fn load_user_input(
    conn: &Connection,
    account: &AccountId,
    event: &UserEvent,
) -> Result<UserInput, StoreError> {
    let (next_order, next_request) = load_counters(conn, account)?;
    let mut input = UserInput {
        messages: BTreeMap::new(),
        delivered: BTreeSet::new(),
        mailboxes: BTreeSet::new(),
        requests: BTreeMap::new(),
        rows: BTreeMap::new(),
        authored: None,
        next_order,
        next_request: MailboxRequestId(next_request),
    };
    match event {
        UserEvent::Change(change) => {
            input.mailboxes = load_present_mailbox_ids(conn, account)?;
            input.requests = load_all_mailbox_requests(conn, account)?;
            load_change_targets(conn, account, change, &mut input)?;
        }
        UserEvent::Mailbox(_) => {
            input.mailboxes = load_present_mailbox_ids(conn, account)?;
            input.requests = load_all_mailbox_requests(conn, account)?;
        }
        UserEvent::Compose { local, .. } | UserEvent::Send { local, .. } => {
            input.authored = load_authored_one(conn, account, local)?;
        }
    }
    Ok(input)
}

fn load_change_targets(
    conn: &Connection,
    account: &AccountId,
    change: &UserChange,
    input: &mut UserInput,
) -> Result<(), StoreError> {
    let targets = match change {
        UserChange::Change { targets, .. } | UserChange::Destroy { targets } => targets,
    };
    for target in targets {
        match target {
            MessageRef::Remote(id) => {
                if let Some(Entry::Present { value, .. }) = load_base_message(conn, account, id)? {
                    input.messages.insert(id.clone(), value);
                }
            }
            MessageRef::Authored(local) => {
                let delivered = load_authored_one(conn, account, local)?
                    .is_some_and(|a| a.send == SendState::Delivered);
                if delivered && load_sent_copy(conn, account, local)?.is_none() {
                    input.delivered.insert(local.clone());
                }
            }
        }
        if let Some(row) = load_patch_row(conn, account, target)? {
            input.rows.insert(target.clone(), row);
        }
    }
    Ok(())
}

pub(crate) fn load_ingest_input(
    conn: &Connection,
    account: &AccountId,
    chunk: &Chunk,
) -> Result<IngestInput, StoreError> {
    let messages = if chunk.listing.is_some() {
        load_all_base_messages(conn, account)?
    } else {
        let mut map = BTreeMap::new();
        for fact in &chunk.messages {
            let id = match fact {
                Fact::Present { id, .. } | Fact::Gone { id, .. } => id,
            };
            if let Some(entry) = load_base_message(conn, account, id)? {
                map.insert(id.clone(), entry);
            }
        }
        map
    };
    let mailboxes = if chunk.listing.is_some() {
        load_all_base_mailboxes(conn, account)?
    } else {
        let mut map = BTreeMap::new();
        for fact in &chunk.mailboxes {
            let id = match fact {
                Fact::Present { id, .. } | Fact::Gone { id, .. } => id,
            };
            if let Some(entry) = load_base_mailbox(conn, account, id)? {
                map.insert(id.clone(), entry);
            }
        }
        map
    };
    let stored_metas = load_stored_meta_ids(conn, account, &chunk.metas)?;
    let checkpoint = load_checkpoint(conn, account)?;
    Ok(IngestInput {
        messages,
        mailboxes,
        stored_metas,
        checkpoint,
    })
}

pub(crate) fn load_claim_input(
    conn: &Connection,
    account: &AccountId,
) -> Result<ClaimInput, StoreError> {
    let journal = load_journal(conn, account)?;
    let authored = load_all_authored(conn, account)?;
    let mut entities = Vec::with_capacity(authored.len());
    let mut wanted = BTreeSet::new();
    for item in authored {
        let sent_copy = load_sent_copy(conn, account, &item.local)?;
        if let Some(copy) = &sent_copy {
            wanted.insert(copy.clone());
        }
        entities.push(Entity {
            authored: item,
            sent_copy,
        });
    }
    let requests = load_all_mailbox_requests(conn, account)?;
    let rows = load_all_patch_rows(conn, account)?;
    for target in rows.keys() {
        if let MessageRef::Remote(id) = target {
            wanted.insert(id.clone());
        }
    }
    let mut messages = BTreeMap::new();
    for id in wanted {
        if let Some(Entry::Present { value, .. }) = load_base_message(conn, account, &id)? {
            messages.insert(id, value);
        }
    }
    Ok(ClaimInput {
        journal,
        entities,
        requests,
        rows,
        messages,
    })
}

pub(crate) fn load_settle_input(
    conn: &Connection,
    account: &AccountId,
    command: &Command,
) -> Result<SettleInput, StoreError> {
    let mut input = SettleInput {
        checkpoint: load_checkpoint(conn, account)?,
        ..SettleInput::default()
    };
    match command {
        Command::Change { messages, .. } | Command::Destroy { messages } => {
            for id in messages {
                if let Some(entry) = load_base_message(conn, account, id)? {
                    input.messages.insert(id.clone(), entry);
                }
                let target = MessageRef::Remote(id.clone());
                if let Some(row) = load_patch_row(conn, account, &target)? {
                    input.rows.insert(target, row);
                }
            }
        }
        Command::Send { local, .. } => {
            input.authored = load_authored_one(conn, account, local)?;
        }
        Command::CreateMailbox { request, .. }
        | Command::RenameMailbox { request, .. }
        | Command::DeleteMailbox { request, .. } => {
            if let Some(req) = load_mailbox_request(conn, account, *request)? {
                input.requests.insert(*request, req);
            }
            input.mailboxes = load_all_base_mailboxes(conn, account)?;
        }
    }
    Ok(input)
}

pub(crate) fn load_restart_input(
    conn: &Connection,
    account: &AccountId,
) -> Result<RestartInput, StoreError> {
    let journal = load_journal(conn, account)?;
    let mut messages = BTreeMap::new();
    if let Some(Command::Change { messages: ids, .. } | Command::Destroy { messages: ids }) =
        &journal
    {
        for id in ids {
            if let Some(entry) = load_base_message(conn, account, id)? {
                messages.insert(id.clone(), entry);
            }
        }
    }
    Ok(RestartInput {
        journal,
        authored: load_all_authored(conn, account)?,
        requests: load_all_mailbox_requests(conn, account)?,
        rows: load_all_patch_rows(conn, account)?,
        messages,
        checkpoint: load_checkpoint(conn, account)?,
    })
}

// ---- row decoders ---------------------------------------------------------

pub(crate) fn load_sent_copy(
    conn: &Connection,
    account: &AccountId,
    local: &LocalId,
) -> Result<Option<ProviderId>, StoreError> {
    let raw: Option<String> = conn
        .prepare_cached(
            "SELECT MIN(provider_id) FROM view_sent_copies
             WHERE account_id = ?1 AND local_id = ?2",
        )?
        .query_row(params![account.as_str(), local.as_str()], |row| row.get(0))?;
    raw.map(|s| parse_provider_id(&s)).transpose()
}

fn load_stored_meta_ids(
    conn: &Connection,
    account: &AccountId,
    metas: &[(ProviderId, posthaste_port::MessageMeta)],
) -> Result<BTreeSet<ProviderId>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT 1 FROM base_message_metas WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut out = BTreeSet::new();
    for (id, _) in metas {
        if stmt
            .query_row(params![account.as_str(), id.as_str()], |_| Ok(()))
            .optional()?
            .is_some()
        {
            out.insert(id.clone());
        }
    }
    Ok(out)
}

fn load_base_message(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Option<Entry<MessageState>>, StoreError> {
    let meta: Option<(i64, i64, String)> = conn
        .prepare_cached(
            "SELECT gone, version, origin FROM base_messages
             WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .query_row(params![account.as_str(), id.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let Some((gone, version, origin)) = meta else {
        return Ok(None);
    };
    let version = Version(i64_to_u64(version, "base_messages.version")?);
    if gone != 0 {
        return Ok(Some(Entry::Gone { version }));
    }
    let origin = parse_origin(&origin)?;
    let mailboxes = load_base_message_mailboxes(conn, account, id)?;
    let keywords = load_base_message_keywords(conn, account, id)?;
    Ok(Some(Entry::Present {
        value: MessageState {
            mailboxes,
            keywords,
        },
        version,
        origin,
    }))
}

fn load_all_base_messages(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<ProviderId, Entry<MessageState>>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT provider_id, gone, version, origin FROM base_messages WHERE account_id = ?1",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        let gone: i64 = row.get(1)?;
        let version = Version(i64_to_u64(row.get(2)?, "base_messages.version")?);
        let origin = parse_origin(&row.get::<_, String>(3)?)?;
        let entry = if gone != 0 {
            Entry::Gone { version }
        } else {
            Entry::Present {
                value: MessageState::default(),
                version,
                origin,
            }
        };
        out.insert(id, entry);
    }
    populate_all_base_message_sets(conn, account, &mut out)?;
    Ok(out)
}

fn populate_all_base_message_sets(
    conn: &Connection,
    account: &AccountId,
    entries: &mut BTreeMap<ProviderId, Entry<MessageState>>,
) -> Result<(), StoreError> {
    let mut mb_stmt = conn.prepare_cached(
        "SELECT provider_id, mailbox_id FROM base_message_mailboxes WHERE account_id = ?1",
    )?;
    let mut mb_rows = mb_stmt.query(params![account.as_str()])?;
    while let Some(row) = mb_rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        let mb = parse_mailbox_id(&row.get::<_, String>(1)?)?;
        if let Some(Entry::Present { value, .. }) = entries.get_mut(&id) {
            value.mailboxes.insert(mb);
        }
    }
    let mut kw_stmt = conn.prepare_cached(
        "SELECT provider_id, keyword FROM base_message_keywords WHERE account_id = ?1",
    )?;
    let mut kw_rows = kw_stmt.query(params![account.as_str()])?;
    while let Some(row) = kw_rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        let kw = parse_keyword(&row.get::<_, String>(1)?)?;
        if let Some(Entry::Present { value, .. }) = entries.get_mut(&id) {
            value.keywords.insert(kw);
        }
    }
    Ok(())
}

fn load_base_message_mailboxes(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<BTreeSet<MailboxId>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT mailbox_id FROM base_message_mailboxes
         WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut rows = stmt.query(params![account.as_str(), id.as_str()])?;
    let mut out = BTreeSet::new();
    while let Some(row) = rows.next()? {
        out.insert(parse_mailbox_id(&row.get::<_, String>(0)?)?);
    }
    Ok(out)
}

fn load_base_message_keywords(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<BTreeSet<Keyword>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT keyword FROM base_message_keywords
         WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut rows = stmt.query(params![account.as_str(), id.as_str()])?;
    let mut out = BTreeSet::new();
    while let Some(row) = rows.next()? {
        out.insert(parse_keyword(&row.get::<_, String>(0)?)?);
    }
    Ok(out)
}

fn load_present_mailbox_ids(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeSet<MailboxId>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT mailbox_id FROM base_mailboxes WHERE account_id = ?1 AND gone = 0",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeSet::new();
    while let Some(row) = rows.next()? {
        out.insert(parse_mailbox_id(&row.get::<_, String>(0)?)?);
    }
    Ok(out)
}

fn load_base_mailbox(
    conn: &Connection,
    account: &AccountId,
    id: &MailboxId,
) -> Result<Option<Entry<MailboxMeta>>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT gone, version, origin, name, parent_id, role
         FROM base_mailboxes WHERE account_id = ?1 AND mailbox_id = ?2",
    )?;
    stmt.query_row(params![account.as_str(), id.as_str()], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })
    .optional()?
    .map(decode_mailbox_entry)
    .transpose()
}

fn load_all_base_mailboxes(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<MailboxId, Entry<MailboxMeta>>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT mailbox_id, gone, version, origin, name, parent_id, role
         FROM base_mailboxes WHERE account_id = ?1",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let id = parse_mailbox_id(&row.get::<_, String>(0)?)?;
        let entry = decode_mailbox_entry((
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
        ))?;
        out.insert(id, entry);
    }
    Ok(out)
}

fn decode_mailbox_entry(
    raw: (
        i64,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
) -> Result<Entry<MailboxMeta>, StoreError> {
    let (gone, version, origin, name, parent, role) = raw;
    let version = Version(i64_to_u64(version, "base_mailboxes.version")?);
    if gone != 0 {
        return Ok(Entry::Gone { version });
    }
    let origin = parse_origin(&origin)?;
    let name = name.ok_or_else(|| StoreError::Corrupt("present mailbox missing name".into()))?;
    let parent = parent.map(|p| parse_mailbox_id(&p)).transpose()?;
    let role = role.map(|r| parse_role(&r)).transpose()?;
    Ok(Entry::Present {
        value: MailboxMeta { name, parent, role },
        version,
        origin,
    })
}

fn load_patch_row(
    conn: &Connection,
    account: &AccountId,
    target: &MessageRef,
) -> Result<Option<PatchRow>, StoreError> {
    let (kind, id) = target_key(target);
    let raw: Option<(String, i64, Option<i64>, i64, i64)> = conn
        .prepare_cached(
            "SELECT patch_kind, attempts, not_before_ns, seq_order, unconfirmed
             FROM patch_rows
             WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
        )?
        .query_row(params![account.as_str(), kind, id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .optional()?;
    let Some((patch_kind, attempts, not_before_ns, order, unconfirmed)) = raw else {
        return Ok(None);
    };
    let patch = load_patch_body(conn, account, kind, id, &patch_kind)?;
    Ok(Some(PatchRow {
        target: target.clone(),
        patch,
        attempts: u32::try_from(attempts)
            .map_err(|_| StoreError::Corrupt(format!("invalid patch attempts {attempts}")))?,
        not_before: not_before_ns
            .map(|n| i64_to_u64(n, "patch.not_before_ns").map(Instant::from_nanos))
            .transpose()?,
        order: i64_to_u64(order, "patch.seq_order")?,
        unconfirmed: unconfirmed != 0,
    }))
}

pub(crate) fn load_all_patch_rows(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<MessageRef, PatchRow>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT target_kind, target_id, patch_kind, attempts, not_before_ns, seq_order, unconfirmed
         FROM patch_rows WHERE account_id = ?1",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let id: String = row.get(1)?;
        let target = decode_target(&kind, &id)?;
        let patch_kind: String = row.get(2)?;
        let attempts: i64 = row.get(3)?;
        let not_before_ns: Option<i64> = row.get(4)?;
        let order: i64 = row.get(5)?;
        let unconfirmed: i64 = row.get(6)?;
        let patch = load_patch_body(conn, account, &kind, &id, &patch_kind)?;
        out.insert(
            target.clone(),
            PatchRow {
                target,
                patch,
                attempts: u32::try_from(attempts).map_err(|_| {
                    StoreError::Corrupt(format!("invalid patch attempts {attempts}"))
                })?,
                not_before: not_before_ns
                    .map(|n| i64_to_u64(n, "patch.not_before_ns").map(Instant::from_nanos))
                    .transpose()?,
                order: i64_to_u64(order, "patch.seq_order")?,
                unconfirmed: unconfirmed != 0,
            },
        );
    }
    Ok(out)
}

fn load_patch_body(
    conn: &Connection,
    account: &AccountId,
    kind: &str,
    id: &str,
    patch_kind: &str,
) -> Result<Patch, StoreError> {
    if patch_kind == "destroy" {
        return Ok(Patch::Destroy);
    }
    if patch_kind != "change" {
        return Err(StoreError::Corrupt(format!(
            "unknown patch_kind {patch_kind:?}"
        )));
    }
    let mut add = MessageState::default();
    let mut remove = MessageState::default();
    let mut mb_stmt = conn.prepare_cached(
        "SELECT mailbox_id, op FROM patch_mailboxes
         WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
    )?;
    let mut mb_rows = mb_stmt.query(params![account.as_str(), kind, id])?;
    while let Some(row) = mb_rows.next()? {
        let mb = parse_mailbox_id(&row.get::<_, String>(0)?)?;
        match row.get::<_, String>(1)?.as_str() {
            "add" => add.mailboxes.insert(mb),
            "remove" => remove.mailboxes.insert(mb),
            other => return Err(StoreError::Corrupt(format!("unknown patch op {other:?}"))),
        };
    }
    let mut kw_stmt = conn.prepare_cached(
        "SELECT keyword, op FROM patch_keywords
         WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
    )?;
    let mut kw_rows = kw_stmt.query(params![account.as_str(), kind, id])?;
    while let Some(row) = kw_rows.next()? {
        let kw = parse_keyword(&row.get::<_, String>(0)?)?;
        match row.get::<_, String>(1)?.as_str() {
            "add" => add.keywords.insert(kw),
            "remove" => remove.keywords.insert(kw),
            other => return Err(StoreError::Corrupt(format!("unknown patch op {other:?}"))),
        };
    }
    let delta = Delta::new(add, remove)
        .map_err(|_| StoreError::Corrupt("overlapping add/remove in stored patch".into()))?;
    Ok(Patch::Change(delta))
}

pub(crate) fn load_all_authored(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<Authored>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT local_id, content_json, rev, send_kind, hold_kind, hold_mono_ns,
                hold_wall, attempt, fail_kind, fail_reason
         FROM authored_messages WHERE account_id = ?1 ORDER BY local_id ASC",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(decode_authored(row)?);
    }
    Ok(out)
}

fn load_authored_one(
    conn: &Connection,
    account: &AccountId,
    local: &LocalId,
) -> Result<Option<Authored>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT local_id, content_json, rev, send_kind, hold_kind, hold_mono_ns,
                hold_wall, attempt, fail_kind, fail_reason
         FROM authored_messages WHERE account_id = ?1 AND local_id = ?2",
    )?;
    let mut rows = stmt.query(params![account.as_str(), local.as_str()])?;
    rows.next()?.map(decode_authored).transpose()
}

fn decode_authored(row: &rusqlite::Row<'_>) -> Result<Authored, StoreError> {
    let local = parse_local_id(&row.get::<_, String>(0)?)?;
    let content: Content = serde_json::from_str(&row.get::<_, String>(1)?)?;
    let rev = Rev(i64_to_u64(row.get(2)?, "authored.rev")?);
    let send = decode_send_state(
        &row.get::<_, String>(3)?,
        row.get::<_, Option<String>>(4)?,
        row.get::<_, Option<i64>>(5)?,
        row.get::<_, Option<String>>(6)?,
        row.get::<_, Option<i64>>(7)?,
        row.get::<_, Option<String>>(8)?,
        row.get::<_, Option<String>>(9)?,
    )?;
    Ok(Authored {
        local,
        content,
        rev,
        send,
    })
}

fn decode_send_state(
    kind: &str,
    hold_kind: Option<String>,
    hold_mono_ns: Option<i64>,
    hold_wall: Option<String>,
    attempt: Option<i64>,
    fail_kind: Option<String>,
    fail_reason: Option<String>,
) -> Result<SendState, StoreError> {
    match kind {
        "composing" => Ok(SendState::Composing),
        "uncertain" => Ok(SendState::Uncertain),
        "delivered" => Ok(SendState::Delivered),
        "sending" => {
            let attempt = decode_u32(attempt, "authored.attempt")?;
            Ok(SendState::Sending { attempt })
        }
        "held" => {
            let due = decode_hold(hold_kind.as_deref(), hold_mono_ns, hold_wall.as_deref())?;
            let attempt = decode_u32(attempt, "authored.attempt")?;
            Ok(SendState::Held { due, attempt })
        }
        "failed" => {
            let reason = match fail_kind.as_deref() {
                Some("rejected") => FailReason::Rejected(Reason(fail_reason.unwrap_or_default())),
                Some("attempts_exhausted") => FailReason::AttemptsExhausted,
                other => return Err(StoreError::Corrupt(format!("invalid fail_kind {other:?}"))),
            };
            Ok(SendState::Failed { reason })
        }
        other => Err(StoreError::Corrupt(format!("unknown send_kind {other:?}"))),
    }
}

fn decode_hold(
    kind: Option<&str>,
    mono: Option<i64>,
    wall: Option<&str>,
) -> Result<Hold, StoreError> {
    match kind {
        Some("monotonic") => {
            let ns = mono.ok_or_else(|| StoreError::Corrupt("missing hold_mono_ns".into()))?;
            Ok(Hold::Monotonic(Instant::from_nanos(i64_to_u64(
                ns,
                "hold_mono_ns",
            )?)))
        }
        Some("wall") => {
            let s = wall.ok_or_else(|| StoreError::Corrupt("missing hold_wall".into()))?;
            let ts: Timestamp = s
                .parse()
                .map_err(|e| StoreError::Corrupt(format!("invalid hold_wall {s:?}: {e}")))?;
            Ok(Hold::Wall(ts))
        }
        other => Err(StoreError::Corrupt(format!("invalid hold_kind {other:?}"))),
    }
}

fn decode_u32(value: Option<i64>, field: &str) -> Result<u32, StoreError> {
    let raw = value.ok_or_else(|| StoreError::Corrupt(format!("missing {field}")))?;
    u32::try_from(raw).map_err(|_| StoreError::Corrupt(format!("invalid {field} {raw}")))
}

fn load_mailbox_request(
    conn: &Connection,
    account: &AccountId,
    request: MailboxRequestId,
) -> Result<Option<MailboxRequest>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT request_id, op_kind, parent_id, target_id, name, attempts, not_before_ns
         FROM mailbox_requests WHERE account_id = ?1 AND request_id = ?2",
    )?;
    let mut rows = stmt.query(params![
        account.as_str(),
        crate::error::u64_to_i64(request.0)?
    ])?;
    rows.next()?.map(decode_mailbox_request).transpose()
}

pub(crate) fn load_all_mailbox_requests(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<MailboxRequestId, MailboxRequest>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT request_id, op_kind, parent_id, target_id, name, attempts, not_before_ns
         FROM mailbox_requests WHERE account_id = ?1 ORDER BY request_id ASC",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let req = decode_mailbox_request(row)?;
        out.insert(req.request, req);
    }
    Ok(out)
}

fn decode_mailbox_request(row: &rusqlite::Row<'_>) -> Result<MailboxRequest, StoreError> {
    let request = MailboxRequestId(i64_to_u64(row.get(0)?, "mailbox_requests.request_id")?);
    let op_kind: String = row.get(1)?;
    let parent: Option<String> = row.get(2)?;
    let target: Option<String> = row.get(3)?;
    let name: Option<String> = row.get(4)?;
    let attempts = decode_u32(Some(row.get(5)?), "mailbox_requests.attempts")?;
    let not_before: Option<i64> = row.get(6)?;
    let op = match op_kind.as_str() {
        "create" => MailboxOp::Create {
            parent: parent.map(|p| parse_mailbox_id(&p)).transpose()?,
            name: name.ok_or_else(|| StoreError::Corrupt("create missing name".into()))?,
        },
        "rename" => MailboxOp::Rename {
            id: parse_mailbox_id(
                &target.ok_or_else(|| StoreError::Corrupt("rename missing target_id".into()))?,
            )?,
            name: name.ok_or_else(|| StoreError::Corrupt("rename missing name".into()))?,
        },
        "delete" => MailboxOp::Delete {
            id: parse_mailbox_id(
                &target.ok_or_else(|| StoreError::Corrupt("delete missing target_id".into()))?,
            )?,
        },
        other => return Err(StoreError::Corrupt(format!("unknown op_kind {other:?}"))),
    };
    Ok(MailboxRequest {
        request,
        op,
        attempts,
        not_before: not_before
            .map(|n| i64_to_u64(n, "mailbox_requests.not_before_ns").map(Instant::from_nanos))
            .transpose()?,
    })
}

fn decode_target(kind: &str, id: &str) -> Result<MessageRef, StoreError> {
    match kind {
        "remote" => Ok(MessageRef::Remote(parse_provider_id(id)?)),
        "authored" => Ok(MessageRef::Authored(parse_local_id(id)?)),
        other => Err(StoreError::Corrupt(format!(
            "unknown target_kind {other:?}"
        ))),
    }
}

fn parse_origin(raw: &str) -> Result<Origin, StoreError> {
    match raw {
        "fact" => Ok(Origin::Fact),
        "write_through" => Ok(Origin::WriteThrough),
        other => Err(StoreError::Corrupt(format!("unknown origin {other:?}"))),
    }
}

pub(crate) fn parse_provider_id(s: &str) -> Result<ProviderId, StoreError> {
    ProviderId::new(s).map_err(|_| StoreError::Corrupt(format!("empty provider_id {s:?}")))
}

pub(crate) fn parse_local_id(s: &str) -> Result<LocalId, StoreError> {
    LocalId::new(s).map_err(|_| StoreError::Corrupt(format!("empty local_id {s:?}")))
}

pub(crate) fn parse_mailbox_id(s: &str) -> Result<MailboxId, StoreError> {
    MailboxId::new(s).map_err(|_| StoreError::Corrupt(format!("empty mailbox_id {s:?}")))
}

pub(crate) fn parse_keyword(s: &str) -> Result<Keyword, StoreError> {
    Keyword::new(s).map_err(|e| StoreError::Corrupt(format!("invalid keyword {s:?}: {e}")))
}

pub(crate) fn parse_role(s: &str) -> Result<MailboxRole, StoreError> {
    MailboxRole::parse(s).ok_or_else(|| StoreError::Corrupt(format!("unknown mailbox role {s:?}")))
}

pub(crate) fn load_message_blob_id(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Option<BlobId>, StoreError> {
    let raw: Option<String> = conn
        .prepare_cached(
            "SELECT blob_id FROM base_message_metas WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .query_row(params![account.as_str(), id.as_str()], |row| row.get(0))
        .optional()?;
    raw.map(|s| BlobId::new(s).map_err(|e| StoreError::Corrupt(format!("invalid blob_id: {e}"))))
        .transpose()
}

pub(crate) fn load_present_message_ids(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<ProviderId>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT provider_id FROM base_messages WHERE account_id = ?1 AND gone = 0",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        out.push(parse_provider_id(&raw)?);
    }
    Ok(out)
}

pub(crate) fn salvage_local_planes(
    conn: &Connection,
) -> Result<Vec<(AccountId, Writes)>, StoreError> {
    let accounts = salvage_account_ids(conn);
    let mut salvaged = Vec::new();
    for account in accounts {
        let writes = salvage_account_writes(conn, &account);
        if !writes.authored.is_empty() || !writes.patches.is_empty() || !writes.requests.is_empty()
        {
            salvaged.push((account, writes));
        }
    }
    Ok(salvaged)
}

fn salvage_account_ids(conn: &Connection) -> BTreeSet<AccountId> {
    let mut accounts = BTreeSet::new();
    for table in ["authored_messages", "patch_rows", "mailbox_requests"] {
        let sql = format!("SELECT DISTINCT account_id FROM {table}");
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let Ok(mut rows) = stmt.query([]) else {
            continue;
        };
        while let Ok(Some(row)) = rows.next() {
            if let Some(account) = row
                .get::<_, String>(0)
                .ok()
                .and_then(|raw| AccountId::new(raw).ok())
            {
                accounts.insert(account);
            }
        }
    }
    accounts
}

fn salvage_account_writes(conn: &Connection, account: &AccountId) -> Writes {
    let mut writes = Writes::default();
    if let Ok(authored) = load_all_authored(conn, account) {
        writes.authored = authored.into_iter().map(SendWrite::Upsert).collect();
    }
    if let Ok(patches) = load_all_patch_rows(conn, account) {
        writes.patches = patches.into_values().map(PatchWrite::Upsert).collect();
    }
    if let Ok(requests) = load_all_mailbox_requests(conn, account) {
        writes.requests = requests.into_values().map(MailboxWrite::Upsert).collect();
    }
    writes
}
