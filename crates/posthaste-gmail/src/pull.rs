use std::collections::{BTreeMap, BTreeSet};

use imap_codec::imap_types::fetch::MessageDataItem;
use imap_codec::imap_types::response::Data;
use posthaste_algebra::{CompleteIdSet, Fact, MessageState, RemoveAbsent, Version};
use posthaste_port::{Checkpoint, Chunk, Listing, MessageMeta, Opaque, PullError};
use posthaste_vocab::{MailboxId, ProviderId};
use serde::{Deserialize, Serialize};

use crate::config::GmailConfig;
use crate::imap::{
    ensure_connected, imap_quote, parse_selected, ImapConn, SelectedFolder, WireError,
};
use crate::model::{
    imap_flags_to_keywords, merge_pulled_message, parse_fetched_message, FolderLayout,
};

const FULL_FETCH_ITEMS: &str =
    "(UID FLAGS MODSEQ RFC822.SIZE BODYSTRUCTURE RFC822.HEADER X-GM-MSGID X-GM-THRID X-GM-LABELS)";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct FolderCursor {
    uid_validity: u32,
    highest_modseq: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct GmailCursor {
    all_mail: FolderCursor,
    trash: FolderCursor,
    spam: FolderCursor,
    #[serde(default)]
    pulls_since_listing: u32,
}

/// Runs one stateless Gmail pull (full listing when `from` is `None`, or
/// CONDSTORE `CHANGEDSINCE` delta + periodic listing when `from` is `Some`).
pub(crate) async fn pull(
    config: &GmailConfig,
    conn_slot: &mut Option<ImapConn>,
    from: Option<Checkpoint>,
) -> Result<Chunk, PullError> {
    let prev: Option<GmailCursor> = match &from {
        None => None,
        Some(cp) => {
            let parsed: GmailCursor =
                serde_json::from_str(&cp.provider.0).map_err(|_| PullError::Reset)?;
            Some(parsed)
        }
    };

    let conn = ensure_connected(config, conn_slot)
        .await
        .map_err(|_| PullError::Unreachable)?;
    let result = pull_with_conn(config, conn, prev).await;
    if matches!(result, Err(PullError::Unreachable)) {
        *conn_slot = None;
    }
    result
}

async fn pull_with_conn(
    config: &GmailConfig,
    conn: &mut ImapConn,
    prev: Option<GmailCursor>,
) -> Result<Chunk, PullError> {
    let list_reply = conn
        .command("LIST \"\" \"*\"")
        .await
        .map_err(map_pull_wire_error)?;
    let layout = FolderLayout::from_list_reply(&list_reply);

    let trash_id = layout.trash_id();
    let spam_id = layout.spam_id();

    let mut collected: BTreeMap<
        ProviderId,
        (Fact<ProviderId, MessageState>, MessageMeta, Version),
    > = BTreeMap::new();
    let mut keep_messages: BTreeSet<ProviderId> = BTreeSet::new();

    let want_listing = match &prev {
        None => true,
        Some(cursor) => {
            config.listing_interval > 0
                && cursor.pulls_since_listing.saturating_add(1) >= config.listing_interval
        }
    };

    let all_cur = scan_folder(
        conn,
        &layout.all_mail,
        None,
        prev.as_ref().map(|c| c.all_mail),
        want_listing,
        config.pull_page_size.max(1),
        &layout,
        &mut collected,
        &mut keep_messages,
    )
    .await?;
    let trash_cur = scan_folder(
        conn,
        &layout.trash,
        trash_id.as_ref(),
        prev.as_ref().map(|c| c.trash),
        want_listing,
        config.pull_page_size.max(1),
        &layout,
        &mut collected,
        &mut keep_messages,
    )
    .await?;
    let spam_cur = scan_folder(
        conn,
        &layout.spam,
        spam_id.as_ref(),
        prev.as_ref().map(|c| c.spam),
        want_listing,
        config.pull_page_size.max(1),
        &layout,
        &mut collected,
        &mut keep_messages,
    )
    .await?;

    let max_modseq = all_cur
        .highest_modseq
        .max(trash_cur.highest_modseq)
        .max(spam_cur.highest_modseq)
        .max(1);
    let as_of = Version(max_modseq);

    let mut mailboxes = Vec::with_capacity(layout.mailboxes.len());
    let mut keep_mailboxes = BTreeSet::new();
    for (id, meta) in layout.mailboxes {
        keep_mailboxes.insert(id.clone());
        mailboxes.push(Fact::Present {
            id,
            value: meta,
            version: as_of,
        });
    }

    let mut messages = Vec::with_capacity(collected.len());
    let mut metas = Vec::with_capacity(collected.len());
    for (id, (fact, meta, _)) in collected {
        messages.push(fact);
        metas.push((id, meta));
    }

    let listing = want_listing.then(|| Listing {
        messages: RemoveAbsent {
            keep: CompleteIdSet::new(keep_messages),
            as_of,
        },
        mailboxes: RemoveAbsent {
            keep: CompleteIdSet::new(keep_mailboxes),
            as_of,
        },
    });

    let next_cursor = GmailCursor {
        all_mail: all_cur,
        trash: trash_cur,
        spam: spam_cur,
        pulls_since_listing: if want_listing {
            0
        } else {
            prev.map_or(0, |c| c.pulls_since_listing.saturating_add(1))
        },
    };
    let encoded = serde_json::to_string(&next_cursor).map_err(|_| PullError::Unreachable)?;

    Ok(Chunk {
        messages,
        mailboxes,
        metas,
        listing,
        checkpoint: Checkpoint {
            provider: Opaque(encoded),
            seq: max_modseq,
        },
        more: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn scan_folder(
    conn: &mut ImapConn,
    folder_name: &str,
    folder_mailbox: Option<&MailboxId>,
    prev: Option<FolderCursor>,
    collect_listing: bool,
    page_size: usize,
    layout: &FolderLayout,
    collected: &mut BTreeMap<ProviderId, (Fact<ProviderId, MessageState>, MessageMeta, Version)>,
    keep_messages: &mut BTreeSet<ProviderId>,
) -> Result<FolderCursor, PullError> {
    let selected = examine_condstore(conn, folder_name).await?;

    if let Some(prev_cur) = prev {
        if selected.uid_validity != prev_cur.uid_validity {
            return Err(PullError::Reset);
        }
        if selected.exists > 0
            && (selected.highest_modseq > prev_cur.highest_modseq || prev_cur.highest_modseq == 0)
        {
            fetch_changed_since(
                conn,
                prev_cur.highest_modseq,
                folder_mailbox,
                selected.highest_modseq,
                layout,
                collected,
            )
            .await?;
        }
        if collect_listing && selected.exists > 0 {
            collect_folder_ids(conn, keep_messages).await?;
        }
    } else if selected.exists > 0 {
        let uids = search_undeleted_uids(conn).await?;
        for slice in uids.chunks(page_size) {
            fetch_uid_slice(
                conn,
                slice,
                folder_mailbox,
                selected.highest_modseq,
                layout,
                collected,
                keep_messages,
            )
            .await?;
        }
    }

    Ok(FolderCursor {
        uid_validity: selected.uid_validity,
        highest_modseq: selected.highest_modseq,
    })
}

async fn examine_condstore(conn: &mut ImapConn, folder: &str) -> Result<SelectedFolder, PullError> {
    let cmd = format!("EXAMINE {} (CONDSTORE)", imap_quote(folder));
    let reply = conn.command(&cmd).await.map_err(map_pull_wire_error)?;
    Ok(parse_selected(&reply))
}

async fn search_undeleted_uids(conn: &mut ImapConn) -> Result<Vec<u32>, PullError> {
    let reply = conn
        .command("UID SEARCH UNDELETED")
        .await
        .map_err(map_pull_wire_error)?;
    let mut uids = Vec::new();
    for data in &reply.data {
        if let Data::Search(found, _) = data {
            uids.extend(found.iter().map(|u| u.get()));
        }
    }
    uids.sort_unstable();
    uids.dedup();
    Ok(uids)
}

async fn fetch_uid_slice(
    conn: &mut ImapConn,
    uids: &[u32],
    folder_mailbox: Option<&MailboxId>,
    fallback_modseq: u64,
    layout: &FolderLayout,
    collected: &mut BTreeMap<ProviderId, (Fact<ProviderId, MessageState>, MessageMeta, Version)>,
    keep_messages: &mut BTreeSet<ProviderId>,
) -> Result<(), PullError> {
    if uids.is_empty() {
        return Ok(());
    }
    let set = join_uids(uids);
    let cmd = format!("UID FETCH {set} {FULL_FETCH_ITEMS}");
    let reply = conn.command(&cmd).await.map_err(map_pull_wire_error)?;
    for data in &reply.data {
        if let Data::Fetch { items, .. } = data {
            if let Some(parsed) =
                parse_fetched_message(items.as_ref(), folder_mailbox, fallback_modseq, layout)
            {
                keep_messages.insert(parsed.id.clone());
                merge_pulled_message(collected, parsed);
            }
        }
    }
    Ok(())
}

async fn fetch_changed_since(
    conn: &mut ImapConn,
    since_modseq: u64,
    folder_mailbox: Option<&MailboxId>,
    fallback_modseq: u64,
    layout: &FolderLayout,
    collected: &mut BTreeMap<ProviderId, (Fact<ProviderId, MessageState>, MessageMeta, Version)>,
) -> Result<(), PullError> {
    let cmd = format!("UID FETCH 1:* {FULL_FETCH_ITEMS} (CHANGEDSINCE {since_modseq})");
    let reply = conn.command(&cmd).await.map_err(map_pull_wire_error)?;
    for data in &reply.data {
        if let Data::Fetch { items, .. } = data {
            if let Some(parsed) =
                parse_fetched_message(items.as_ref(), folder_mailbox, fallback_modseq, layout)
            {
                merge_pulled_message(collected, parsed);
            }
        }
    }
    Ok(())
}

async fn collect_folder_ids(
    conn: &mut ImapConn,
    keep_messages: &mut BTreeSet<ProviderId>,
) -> Result<(), PullError> {
    let reply = conn
        .command("UID FETCH 1:* (UID FLAGS X-GM-MSGID)")
        .await
        .map_err(map_pull_wire_error)?;
    for data in &reply.data {
        if let Data::Fetch { items, .. } = data {
            let mut deleted = false;
            let mut msgid = None;
            for item in items.as_ref() {
                match item {
                    MessageDataItem::Flags(flags) => {
                        deleted = imap_flags_to_keywords(flags).1;
                    }
                    MessageDataItem::GmailMessageId(id) => msgid = Some(*id),
                    _ => {}
                }
            }
            if !deleted {
                if let Some(id) = msgid.and_then(|m| ProviderId::new(m.to_string()).ok()) {
                    keep_messages.insert(id);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn join_uids(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn map_pull_wire_error(_err: WireError) -> PullError {
    PullError::Unreachable
}
