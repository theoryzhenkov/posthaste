use super::*;

/// Maps an `event_log` row to a `DomainEvent`.
pub(crate) fn row_to_event(row: &rusqlite::Row<'_>) -> Result<DomainEvent, rusqlite::Error> {
    let payload: String = row.get(6)?;
    Ok(DomainEvent {
        seq: row.get(0)?,
        account_id: id_column::<AccountId>(row, 1)?,
        topic: row.get(2)?,
        occurred_at: timestamp_column(row, 3)?,
        mailbox_id: optional_id_column::<MailboxId>(row, 4)?,
        message_id: optional_id_column::<MessageId>(row, 5)?,
        payload: serde_json::from_str(&payload).unwrap_or_else(|_| json!({})),
    })
}
